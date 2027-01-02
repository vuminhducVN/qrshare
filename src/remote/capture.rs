use super::protocol::*;
use anyhow::{anyhow, Result};
use rayon::prelude::*;
use std::mem::{size_of, zeroed};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDC, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFOEXW, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HCURSOR, ICONINFO,
    IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW,
    IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
};

#[derive(Debug, Clone, Copy)]
pub struct MonitorRect {
    pub index: i32,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

pub fn enumerate_monitors() -> Vec<MonitorRect> {
    let mut list: Vec<MonitorRect> = Vec::new();
    unsafe extern "system" fn cb(hmon: HMONITOR, _hdc: HDC, _rect: *mut RECT, lparam: LPARAM) -> BOOL {
        let vec = &mut *(lparam.0 as *mut Vec<MonitorRect>);
        let mut mi: MONITORINFOEXW = zeroed();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
            let r = mi.monitorInfo.rcMonitor;
            let idx = vec.len() as i32;
            vec.push(MonitorRect {
                index: idx,
                left: r.left,
                top: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
                primary: (mi.monitorInfo.dwFlags & 1) != 0,
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(HDC(std::ptr::null_mut()), None, Some(cb), LPARAM(&mut list as *mut _ as isize));
    }
    if list.is_empty() {
        list.push(MonitorRect {
            index: 0,
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
            primary: true,
        });
    }
    list
}

pub fn monitor_infos() -> Vec<MonitorInfo> {
    enumerate_monitors()
        .into_iter()
        .map(|m| MonitorInfo {
            index: m.index,
            name: format!(
                "Display {}{} ({}x{})",
                m.index + 1,
                if m.primary { " [Primary]" } else { "" },
                m.width,
                m.height
            ),
            width: m.width as u32,
            height: m.height as u32,
            primary: m.primary,
        })
        .collect()
}

pub enum CaptureStatus {
    Updated,
    Unchanged,
}

/// High-speed GPU screen capturer using DXGI 1.2 Desktop Duplication with seamless GDI fallback
/// and crisp software cursor compositing onto an internal BGRA32 DIB buffer.
pub struct ScreenCapturer {
    monitor: MonitorRect,
    _device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    dxgi_has_frame: bool,
    clean_bg: Vec<u8>,
    mem_dc: HDC,
    dib_bmp: HBITMAP,
    old_obj: HGDIOBJ,
    dib_bits: *mut u8,
    buf_w: usize,
    buf_h: usize,
    last_cursor_x: i32,
    last_cursor_y: i32,
    last_cursor_h: isize,
    last_cursor_rect: Option<(usize, usize, usize, usize)>,
    paint_cursor: bool,
    repaint: bool,
    next_dxgi_try: Instant,
    next_geometry_check: Instant,
    geometry_changed: bool,
    #[cfg(feature = "devtest")]
    fake_at: usize,
}

/// Which standard pointer the host shows right now; `CURSOR_IN_VIDEO` for custom ones.
pub fn cursor_shape() -> u8 {
    thread_local! {
        static KNOWN: Vec<(isize, u8)> = {
            let load = |id| unsafe { LoadCursorW(None, id) }.unwrap_or(HCURSOR::default()).0 as isize;
            vec![
                (load(IDC_ARROW), CURSOR_ARROW), (load(IDC_IBEAM), CURSOR_TEXT), (load(IDC_HAND), CURSOR_HAND),
                (load(IDC_WAIT), CURSOR_WAIT), (load(IDC_APPSTARTING), CURSOR_PROGRESS), (load(IDC_CROSS), CURSOR_CROSS),
                (load(IDC_SIZENWSE), CURSOR_SIZE_NWSE), (load(IDC_SIZENESW), CURSOR_SIZE_NESW),
                (load(IDC_SIZEWE), CURSOR_SIZE_WE), (load(IDC_SIZENS), CURSOR_SIZE_NS), (load(IDC_SIZEALL), CURSOR_SIZE_ALL),
                (load(IDC_NO), CURSOR_NO), (load(IDC_HELP), CURSOR_HELP),
            ]
        };
    }
    let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    if unsafe { GetCursorInfo(&mut ci) }.is_err() || (ci.flags.0 & CURSOR_SHOWING.0) == 0 {
        return CURSOR_ARROW; // hidden, or no mouse plugged in: the viewer still needs something to aim with
    }
    let h = ci.hCursor.0 as isize;
    KNOWN.with(|k| k.iter().find(|(c, _)| *c == h).map(|(_, s)| *s)).unwrap_or(CURSOR_IN_VIDEO)
}

/// The lock screen and the UAC prompt live on a desktop normal programs cannot see or click.
pub fn secure_desktop_active() -> bool {
    use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS};
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(d) => {
                let _ = CloseDesktop(d);
                false
            }
            Err(_) => true,
        }
    }
}

/// Integrity level of a process (0x2000 = normal, 0x3000 = administrator), `None` if it may not be read.
fn integrity(process: windows::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let mut buf = [0u64; 16];
        let mut len = 0u32;
        let got = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), size_of::<[u64; 16]>() as u32, &mut len);
        let _ = CloseHandle(token);
        got.ok()?;
        let sid = (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = (*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last as u32))
    }
}

fn outranks_us(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let ours = integrity(unsafe { GetCurrentProcess() }).unwrap_or(0x2000);
    let theirs = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok().and_then(|h| {
        let level = integrity(h);
        let _ = unsafe { CloseHandle(h) };
        level
    });
    match theirs {
        Some(level) => level > ours,
        // Normal programs may not even look at the token of an administrator's program.
        None => ours < 0x3000,
    }
}

/// Windows silently ignores injected clicks and keys while such a window is in front.
pub fn foreground_outranks_us() -> bool {
    // Test runs: blocked while the file named in `QRS_BLOCKED` exists.
    #[cfg(feature = "devtest")]
    if let Some(f) = std::env::var_os("QRS_BLOCKED") {
        return std::path::Path::new(&f).exists();
    }
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    pid != 0 && outranks_us(pid)
}

unsafe impl Send for ScreenCapturer {}

impl ScreenCapturer {
    pub fn new(monitor_index: i32) -> Result<Self> {
        let mons = enumerate_monitors();
        let monitor = mons
            .iter()
            .copied()
            .find(|m| m.index == monitor_index)
            .unwrap_or(mons[0]);

        let mut cap = Self {
            monitor,
            _device: None,
            context: None,
            duplication: None,
            staging: None,
            dxgi_has_frame: false,
            clean_bg: Vec::new(),
            mem_dc: HDC(std::ptr::null_mut()),
            dib_bmp: HBITMAP(std::ptr::null_mut()),
            old_obj: HGDIOBJ(std::ptr::null_mut()),
            dib_bits: std::ptr::null_mut(),
            buf_w: 0,
            buf_h: 0,
            last_cursor_x: i32::MIN,
            last_cursor_y: i32::MIN,
            last_cursor_h: 0,
            last_cursor_rect: None,
            paint_cursor: true,
            repaint: false,
            next_dxgi_try: Instant::now() + Duration::from_secs(1),
            next_geometry_check: Instant::now() + Duration::from_secs(1),
            geometry_changed: false,
            #[cfg(feature = "devtest")]
            fake_at: 0,
        };
        cap.ensure_dib(monitor.width as usize, monitor.height as usize)?;
        let _ = cap.try_init_dxgi();
        Ok(cap)
    }

    pub fn monitor(&self) -> MonitorRect {
        self.monitor
    }

    pub fn width(&self) -> usize {
        self.buf_w
    }

    pub fn height(&self) -> usize {
        self.buf_h
    }

    pub fn is_dxgi(&self) -> bool {
        self.duplication.is_some()
    }

    pub fn frame_bgra(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.dib_bits, self.buf_w * self.buf_h * 4) }
    }

    pub fn set_paint_cursor(&mut self, on: bool) {
        if self.paint_cursor != on {
            self.paint_cursor = on;
            self.repaint = true;
        }
    }

    /// True once after the resolution changed or the monitor went away.
    pub fn take_geometry_changed(&mut self) -> bool {
        std::mem::take(&mut self.geometry_changed)
    }

    /// Follows resolution / layout changes while a session is running.
    fn follow_geometry(&mut self) -> Result<()> {
        let mons = enumerate_monitors();
        let now = mons.iter().copied().find(|m| m.index == self.monitor.index).unwrap_or(mons[0]);
        let same = |a: &MonitorRect, b: &MonitorRect| (a.left, a.top, a.width, a.height) == (b.left, b.top, b.width, b.height);
        if !same(&now, &self.monitor) && now.width > 0 && now.height > 0 {
            self.monitor = now;
            self.reset_dxgi();
            self.ensure_dib(now.width as usize, now.height as usize)?;
            self.clean_bg.clear();
            self.last_cursor_rect = None;
            self.geometry_changed = true;
            self.next_dxgi_try = Instant::now();
        }
        Ok(())
    }

    /// Test runs show a picture (raw BGRA, `QRS_FAKE_SCREEN`) instead of the real screen.
    #[cfg(feature = "devtest")]
    fn capture_fake(&mut self) -> Option<CaptureStatus> {
        static PICTURE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let pic = PICTURE.get_or_init(|| std::env::var("QRS_FAKE_SCREEN").ok().and_then(|f| std::fs::read(f).ok()).unwrap_or_default());
        let dib = unsafe { std::slice::from_raw_parts_mut(self.dib_bits, self.buf_w * self.buf_h * 4) };
        if pic.len() != dib.len() {
            return None;
        }
        // `QRS_FAKE_SCROLL`: everything moves 12 lines per frame, the worst case for the encoder.
        static SCROLL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *SCROLL.get_or_init(|| std::env::var_os("QRS_FAKE_SCROLL").is_some()) {
            self.fake_at = (self.fake_at + 12 * self.buf_w * 4) % pic.len();
        }
        let (a, b) = pic.split_at(self.fake_at);
        dib[..b.len()].copy_from_slice(b);
        dib[b.len()..].copy_from_slice(a);
        Some(CaptureStatus::Updated)
    }

    pub fn capture(&mut self, wait_ms: u32, force_capture: bool) -> Result<CaptureStatus> {
        #[cfg(feature = "devtest")]
        if let Some(s) = self.capture_fake() {
            return Ok(s);
        }
        let force = force_capture || std::mem::take(&mut self.repaint);
        if Instant::now() >= self.next_geometry_check {
            self.next_geometry_check = Instant::now() + Duration::from_secs(1);
            self.follow_geometry()?;
        }
        // Lost to a UAC prompt, a mode switch or a full-screen game: go back to the GPU path when possible.
        if self.duplication.is_none() && Instant::now() >= self.next_dxgi_try {
            self.next_dxgi_try = Instant::now() + Duration::from_secs(2);
            let _ = self.try_init_dxgi();
        }
        if self.duplication.is_some() {
            match self.capture_dxgi(wait_ms, force) {
                Ok(status) => return Ok(status),
                Err(_) => {
                    self.reset_dxgi();
                    self.next_dxgi_try = Instant::now() + Duration::from_millis(250);
                    self.follow_geometry()?;
                }
            }
        }
        let changed = self.capture_gdi()?;
        Ok(if changed || force { CaptureStatus::Updated } else { CaptureStatus::Unchanged })
    }

    fn try_init_dxgi(&mut self) -> Result<()> {
        self.reset_dxgi();
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut a_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(a_idx) {
                a_idx += 1;
                let mut o_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(o_idx) {
                    o_idx += 1;
                    let desc = match output.GetDesc() {
                        Ok(d) => d,
                        Err(_) => continue,
                    };
                    let r = desc.DesktopCoordinates;
                    if r.left != self.monitor.left
                        || r.top != self.monitor.top
                        || (r.right - r.left) != self.monitor.width
                        || (r.bottom - r.top) != self.monitor.height
                    {
                        continue;
                    }

                    // Rotated screens are delivered unrotated; leave those to GDI.
                    if desc.Rotation.0 > 1 {
                        return Err(anyhow!("rotated output"));
                    }

                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        None,
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;

                    let dev = device.ok_or_else(|| anyhow!("No D3D11 device"))?;
                    let ctx = context.ok_or_else(|| anyhow!("No D3D11 context"))?;
                    let output1: IDXGIOutput1 = output.cast()?;
                    let dup = output1.DuplicateOutput(&dev)?;

                    self._device = Some(dev);
                    self.context = Some(ctx);
                    self.duplication = Some(dup);
                    self.staging = None;
                    self.dxgi_has_frame = false;
                    return Ok(());
                }
            }
        }
        Err(anyhow!("No matching DXGI output"))
    }

    /// The GPU reports no new picture: only the pointer may have moved.
    fn nothing_new(&mut self, force: bool) -> Result<CaptureStatus> {
        let changed = if !self.dxgi_has_frame {
            self.capture_gdi()?
        } else if force || self.cursor_changed() {
            self.restore_clean_and_draw_cursor();
            true
        } else {
            false
        };
        Ok(if changed || force { CaptureStatus::Updated } else { CaptureStatus::Unchanged })
    }

    fn capture_dxgi(&mut self, wait_ms: u32, force_capture: bool) -> Result<CaptureStatus> {
        let dup = self
            .duplication
            .as_ref()
            .ok_or_else(|| anyhow!("No DXGI"))?
            .clone();
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res = None;

        let hr = unsafe { dup.AcquireNextFrame(wait_ms, &mut frame_info, &mut desktop_res) };
        if let Err(e) = hr {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return self.nothing_new(force_capture);
            }
            if e.code() == DXGI_ERROR_ACCESS_LOST {
                return Err(anyhow!("DXGI access lost"));
            }
            return Err(anyhow!("AcquireNextFrame failed: {:?}", e));
        }

        let res_guard = FrameReleaseGuard(&dup);
        let result = (|| -> Result<CaptureStatus> {
            if frame_info.LastPresentTime == 0 && frame_info.AccumulatedFrames == 0 {
                return self.nothing_new(force_capture);
            }

            let desktop_tex: ID3D11Texture2D = desktop_res
                .ok_or_else(|| anyhow!("Missing DXGI desktop resource"))?
                .cast()?;

            let ctx = self.context.as_ref().ok_or_else(|| anyhow!("No ctx"))?;
            let dev = self._device.as_ref().ok_or_else(|| anyhow!("No dev"))?;

            if self.staging.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { desktop_tex.GetDesc(&mut desc) };
                if (desc.Width as usize) < self.buf_w || (desc.Height as usize) < self.buf_h {
                    return Err(anyhow!("resolution changed"));
                }
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                let mut stg = None;
                unsafe { dev.CreateTexture2D(&desc, None, Some(&mut stg))? };
                self.staging = stg;
            }

            let stg = self.staging.as_ref().unwrap();
            unsafe {
                ctx.CopyResource(stg, &desktop_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

                let row_bytes = self.buf_w * 4;
                let pitch = mapped.RowPitch as usize;
                let src_base_addr = mapped.pData as usize;
                let dib_base_addr = self.dib_bits as usize;

                if self.clean_bg.len() != self.buf_h * row_bytes {
                    self.clean_bg.resize(self.buf_h * row_bytes, 0);
                }
                self.clean_bg
                    .par_chunks_exact_mut(row_bytes)
                    .enumerate()
                    .for_each(|(y, d_bg)| {
                        let s = std::slice::from_raw_parts((src_base_addr + y * pitch) as *const u8, row_bytes);
                        d_bg.copy_from_slice(s);
                        let d_dib = std::slice::from_raw_parts_mut((dib_base_addr + y * row_bytes) as *mut u8, row_bytes);
                        d_dib.copy_from_slice(d_bg);
                    });
                ctx.Unmap(stg, 0);
                self.last_cursor_rect = None;
            }

            self.dxgi_has_frame = true;
            self.draw_cursor_onto_dib();
            Ok(CaptureStatus::Updated)
        })();

        drop(res_guard);
        result
    }

    /// Returns whether anything on screen changed since the last capture.
    fn capture_gdi(&mut self) -> Result<bool> {
        unsafe {
            let screen_dc = GetDC(HWND(std::ptr::null_mut()));
            if screen_dc.is_invalid() {
                return Err(anyhow!("GetDC failed"));
            }
            let _ = BitBlt(
                self.mem_dc,
                0,
                0,
                self.buf_w as i32,
                self.buf_h as i32,
                screen_dc,
                self.monitor.left,
                self.monitor.top,
                SRCCOPY,
            );
            ReleaseDC(HWND(std::ptr::null_mut()), screen_dc);

            let row = self.buf_w * 4;
            let dib = std::slice::from_raw_parts(self.dib_bits, row * self.buf_h);
            let same = self.clean_bg.len() == dib.len()
                && self.clean_bg.par_chunks(row).zip(dib.par_chunks(row)).all(|(a, b)| a == b);
            let changed = !same || self.cursor_changed();
            if !same {
                self.clean_bg.resize(dib.len(), 0);
                self.clean_bg.par_chunks_mut(row).zip(dib.par_chunks(row)).for_each(|(a, b)| a.copy_from_slice(b));
            }
            self.last_cursor_rect = None;
            self.draw_cursor_onto_dib();
            Ok(changed)
        }
    }

    fn restore_clean_and_draw_cursor(&mut self) {
        let total = self.buf_w * self.buf_h * 4;
        if self.clean_bg.len() != total {
            return;
        }
        if let Some((rx, ry, rw, rh)) = self.last_cursor_rect.take() {
            let row_bytes = self.buf_w * 4;
            let copy_bytes = rw * 4;
            unsafe {
                for y in ry..(ry + rh).min(self.buf_h) {
                    let off = y * row_bytes + rx * 4;
                    std::ptr::copy_nonoverlapping(
                        self.clean_bg.as_ptr().add(off),
                        self.dib_bits.add(off),
                        copy_bytes,
                    );
                }
            }
        } else {
            unsafe {
                std::ptr::copy_nonoverlapping(self.clean_bg.as_ptr(), self.dib_bits, total);
            }
        }
        self.draw_cursor_onto_dib();
    }

    fn cursor_changed(&self) -> bool {
        if !self.paint_cursor {
            return false;
        }
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_ok() {
                return ci.ptScreenPos.x != self.last_cursor_x
                    || ci.ptScreenPos.y != self.last_cursor_y
                    || (ci.hCursor.0 as isize) != self.last_cursor_h;
            }
        }
        false
    }

    fn draw_cursor_onto_dib(&mut self) {
        if !self.paint_cursor {
            return;
        }
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_err() {
                return;
            }
            self.last_cursor_x = ci.ptScreenPos.x;
            self.last_cursor_y = ci.ptScreenPos.y;
            self.last_cursor_h = ci.hCursor.0 as isize;

            if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
                return;
            }

            let mut hot_x = 0i32;
            let mut hot_y = 0i32;
            let mut ii = ICONINFO::default();
            if GetIconInfo(ci.hCursor, &mut ii).is_ok() {
                hot_x = ii.xHotspot as i32;
                hot_y = ii.yHotspot as i32;
                if !ii.hbmColor.is_invalid() {
                    let _ = DeleteObject(ii.hbmColor);
                }
                if !ii.hbmMask.is_invalid() {
                    let _ = DeleteObject(ii.hbmMask);
                }
            }

            let dx = ci.ptScreenPos.x - hot_x - self.monitor.left;
            let dy = ci.ptScreenPos.y - hot_y - self.monitor.top;
            if dx >= -64 && dx < self.buf_w as i32 + 64 && dy >= -64 && dy < self.buf_h as i32 + 64 {
                let rx = dx.max(0) as usize;
                let ry = dy.max(0) as usize;
                let rx2 = (dx + 96).clamp(0, self.buf_w as i32) as usize;
                let ry2 = (dy + 96).clamp(0, self.buf_h as i32) as usize;
                if rx2 > rx && ry2 > ry {
                    self.last_cursor_rect = Some((rx, ry, rx2 - rx, ry2 - ry));
                }
                let _ = DrawIconEx(
                    self.mem_dc,
                    dx,
                    dy,
                    ci.hCursor,
                    0,
                    0,
                    0,
                    None,
                    DI_NORMAL,
                );
            } else {
                self.last_cursor_rect = None;
            }
        }
    }

    fn ensure_dib(&mut self, width: usize, height: usize) -> Result<()> {
        if !self.mem_dc.is_invalid() && self.buf_w == width && self.buf_h == height {
            return Ok(());
        }
        self.release_dib();
        unsafe {
            let screen_dc = GetDC(HWND(std::ptr::null_mut()));
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let old = SelectObject(mem_dc, bmp);
            ReleaseDC(HWND(std::ptr::null_mut()), screen_dc);

            if bits.is_null() {
                return Err(anyhow!("CreateDIBSection returned null bits"));
            }
            self.mem_dc = mem_dc;
            self.dib_bmp = bmp;
            self.old_obj = old;
            self.dib_bits = bits as *mut u8;
            self.buf_w = width;
            self.buf_h = height;
        }
        Ok(())
    }

    fn release_dib(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() && !self.old_obj.is_invalid() {
                SelectObject(self.mem_dc, self.old_obj);
                self.old_obj = HGDIOBJ(std::ptr::null_mut());
            }
            if !self.dib_bmp.is_invalid() {
                let _ = DeleteObject(self.dib_bmp);
                self.dib_bmp = HBITMAP(std::ptr::null_mut());
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC(std::ptr::null_mut());
            }
        }
        self.dib_bits = std::ptr::null_mut();
    }

    fn reset_dxgi(&mut self) {
        self.dxgi_has_frame = false;
        self.staging = None;
        self.duplication = None;
        self.context = None;
        self._device = None;
    }
}

impl Drop for ScreenCapturer {
    fn drop(&mut self) {
        self.reset_dxgi();
        self.release_dib();
    }
}

struct FrameReleaseGuard<'a>(&'a IDXGIOutputDuplication);
impl<'a> Drop for FrameReleaseGuard<'a> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

#[cfg(test)]
mod rank_tests {
    /// `QRS_PIDS=1,2,3 cargo test rank -- --nocapture --ignored`
    #[test]
    #[ignore]
    fn rank_of_running_programs() {
        for pid in std::env::var("QRS_PIDS").unwrap_or_default().split(',').filter_map(|p| p.parse().ok()) {
            println!("{} outranks us: {}", pid, super::outranks_us(pid));
        }
    }

    #[test]
    fn our_own_process_never_outranks_us() {
        assert!(!super::outranks_us(std::process::id()));
    }
}
