#![cfg_attr(test, allow(unused_imports, dead_code))] // tests swap the clipboard for a pretend one

use super::capture::MonitorRect;
use super::protocol::*;
use super::keyhook::OWN_INPUT;
use std::mem::size_of;
use std::sync::atomic::{AtomicI64, Ordering};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

const CF_UNICODETEXT: u32 = 13;

fn inject(inputs: &[INPUT]) {
    #[cfg(any(test, feature = "devtest"))]
    if test_sink::swallow(inputs) {
        return;
    }
    unsafe {
        SendInput(inputs, size_of::<INPUT>() as i32);
    }
}

/// Test builds never touch the real mouse/keyboard: events are recorded (`cargo test`) or written
/// to the file named in `QRS_INPUT_LOG` (devtest build).
#[cfg(any(test, feature = "devtest"))]
pub mod test_sink {
    use super::*;
    pub static LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    pub fn swallow(inputs: &[INPUT]) -> bool {
        let file = std::env::var_os("QRS_INPUT_LOG");
        if !cfg!(test) && file.is_none() {
            return false;
        }
        for i in inputs {
            let line = unsafe {
                if i.r#type == INPUT_KEYBOARD {
                    let k = i.Anonymous.ki;
                    format!("key vk={:02X} sc={:02X} fl={:X}", k.wVk.0, k.wScan, k.dwFlags.0)
                } else {
                    let m = i.Anonymous.mi;
                    format!("mouse x={} y={} data={} fl={:X}", m.dx, m.dy, m.mouseData as i32, m.dwFlags.0)
                }
            };
            if let Some(f) = &file {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                    let _ = writeln!(f, "{}", line);
                }
            }
            if let Ok(mut l) = LOG.lock() {
                l.push(line);
            }
        }
        true
    }
}

/// Pixel where the viewer last put the pointer (x << 32 | y), -1 = never.
static LAST_SPOT: AtomicI64 = AtomicI64::new(-1);

pub fn forget_spot() {
    LAST_SPOT.store(-1, Ordering::Relaxed);
}

/// True if the pointer still sits where the viewer put it, i.e. nobody at the host moved it.
pub fn pointer_is_remote() -> bool {
    let v = LAST_SPOT.load(Ordering::Relaxed);
    if v == -1 {
        return false;
    }
    if cfg!(any(test, feature = "devtest")) && (cfg!(test) || std::env::var_os("QRS_INPUT_LOG").is_some()) {
        return true;
    }
    let mut p = windows::Win32::Foundation::POINT::default();
    if unsafe { GetCursorPos(&mut p) }.is_err() {
        return true;
    }
    let (x, y) = ((v >> 32) as i32, v as i32);
    (p.x - x).abs() <= 3 && (p.y - y).abs() <= 3
}

fn map_norm_to_virtual_desktop(x_norm: u16, y_norm: u16, mon: MonitorRect) -> (i32, i32) {
    let real_x = mon.left + ((x_norm as f64 / 65535.0) * (mon.width - 1).max(1) as f64).round() as i32;
    let real_y = mon.top + ((y_norm as f64 / 65535.0) * (mon.height - 1).max(1) as f64).round() as i32;
    LAST_SPOT.store(((real_x as i64) << 32) | (real_y as u32 as i64), Ordering::Relaxed);

    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let dx = (((real_x - vx) as f64 * 65535.0) / (vw - 1).max(1) as f64).round() as i32;
        let dy = (((real_y - vy) as f64 * 65535.0) / (vh - 1).max(1) as f64).round() as i32;
        (dx.clamp(0, 65535), dy.clamp(0, 65535))
    }
}

pub fn move_mouse(x_norm: u16, y_norm: u16, mon: MonitorRect) {
    let (dx, dy) = map_norm_to_virtual_desktop(x_norm, y_norm, mon);
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    };
    inject(&[inp]);
}

pub fn mouse_button(button: u8, is_down: bool, x_norm: u16, y_norm: u16, mon: MonitorRect) {
    let (dx, dy) = map_norm_to_virtual_desktop(x_norm, y_norm, mon);
    let mut flags: MOUSE_EVENT_FLAGS = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let mut mouse_data = 0u32;

    match button {
        MOUSE_LEFT => flags |= if is_down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP },
        MOUSE_RIGHT => flags |= if is_down { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP },
        MOUSE_MIDDLE => flags |= if is_down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP },
        MOUSE_X1 => {
            flags |= if is_down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP };
            mouse_data = 1;
        }
        MOUSE_X2 => {
            flags |= if is_down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP };
            mouse_data = 2;
        }
        _ => return,
    }

    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    };
    inject(&[inp]);
}

/// Releases a button wherever the pointer is now (session ended mid-drag).
pub fn release_button(button: u8, mon: MonitorRect) {
    let mut p = windows::Win32::Foundation::POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    let norm = |v: i32, len: i32| ((v as f64 / (len - 1).max(1) as f64).clamp(0.0, 1.0) * 65535.0).round() as u16;
    mouse_button(button, false, norm(p.x - mon.left, mon.width), norm(p.y - mon.top, mon.height), mon);
}

pub fn mouse_wheel(dx: i16, dy: i16) {
    if dy != 0 {
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: (dy as i32) as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: OWN_INPUT,
                },
            },
        };
        inject(&[inp]);
    }
    if dx != 0 {
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: (dx as i32) as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: OWN_INPUT,
                },
            },
        };
        inject(&[inp]);
    }
}

pub fn key_event(vk: u16, scan: u16, is_up: bool, is_extended: bool) {
    let sc = if scan != 0 {
        scan
    } else {
        unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 }
    };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_up {
        flags |= KEYEVENTF_KEYUP;
    }
    // A real scan code comes with a trustworthy flag (numpad arrows are not extended).
    if is_extended || (scan == 0 && is_extended_vk(vk)) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }

    let inp = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: sc,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    };
    inject(&[inp]);
}

/// Types arbitrary Unicode text (Vietnamese, emoji...) independent of the host keyboard layout.
pub fn type_unicode_text(text: &str) {
    let mut inputs: Vec<INPUT> = Vec::with_capacity(text.len() * 4);
    for unit in text.encode_utf16() {
        if unit == b'\n' as u16 || unit == b'\r' as u16 {
            if unit == b'\n' as u16 {
                key_event(0x0D, 0, false, false);
                key_event(0x0D, 0, true, false);
            }
            continue;
        }
        for up in [false, true] {
            let mut flags = KEYEVENTF_UNICODE;
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: OWN_INPUT,
                    },
                },
            });
        }
        if inputs.len() >= 64 {
            inject(&inputs);
            inputs.clear();
        }
    }
    if !inputs.is_empty() {
        inject(&inputs);
    }
}

pub fn send_key_combo(vks: &[u16]) {
    for &vk in vks {
        key_event(vk, 0, false, is_extended_vk(vk));
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    for &vk in vks.iter().rev() {
        key_event(vk, 0, true, is_extended_vk(vk));
    }
}

/// Another program may hold the clipboard for a moment; try for ~150 ms before giving up.
#[cfg(not(test))]
fn open_clipboard() -> bool {
    for _ in 0..15 {
        if unsafe { OpenClipboard(HWND(std::ptr::null_mut())) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

#[cfg(not(test))]
pub fn set_clipboard_text(text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    if !open_clipboard() {
        return false;
    }
    let mut ok = false;
    unsafe {
        let _ = EmptyClipboard();
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, utf16.len() * 2) {
            let ptr = GlobalLock(hmem) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
                let _ = GlobalUnlock(hmem);
                ok = SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)).is_ok();
            }
        }
        let _ = CloseClipboard();
    }
    ok
}

#[cfg(not(test))]
pub fn get_clipboard_text() -> Option<String> {
    if !open_clipboard() {
        return None;
    }
    unsafe {
        let result = (|| -> Option<String> {
            let h = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
            let units = GlobalSize(h) / 2;
            let ptr = GlobalLock(h) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let all = std::slice::from_raw_parts(ptr, units);
            let len = all.iter().position(|c| *c == 0).unwrap_or(units);
            let text = String::from_utf16_lossy(&all[..len]);
            let _ = GlobalUnlock(h);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(test))]
fn clipboard_seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Tests use two pretend clipboards (threads named "...host..." are the other PC).
#[cfg(test)]
pub mod fake_clip {
    use std::sync::Mutex;
    pub static BOARDS: Mutex<[(u32, String); 2]> = Mutex::new([(1, String::new()), (1, String::new())]);
    pub fn side() -> usize {
        std::thread::current().name().is_some_and(|n| n.contains("host")) as usize
    }
    pub fn put(side: usize, t: &str) {
        let mut b = BOARDS.lock().unwrap();
        b[side].0 += 1;
        b[side].1 = t.to_string();
    }
}
#[cfg(test)]
pub fn set_clipboard_text(text: &str) -> bool {
    fake_clip::put(fake_clip::side(), text);
    true
}
#[cfg(test)]
pub fn get_clipboard_text() -> Option<String> {
    Some(fake_clip::BOARDS.lock().unwrap()[fake_clip::side()].1.clone())
}
#[cfg(test)]
fn clipboard_seq() -> u32 {
    fake_clip::BOARDS.lock().unwrap()[fake_clip::side()].0
}

/// Notices new clipboard text, ignoring what we put there ourselves and the split-second
/// changes made by Vietnamese input methods.
pub struct ClipWatch {
    seen: u32,
    settling: u32,
    last: String,
}

impl ClipWatch {
    /// `send_current`: also report what is on the clipboard right now.
    pub fn new(send_current: bool) -> Self {
        let now = clipboard_seq();
        Self { seen: if send_current { now.wrapping_sub(1) } else { now }, settling: 0, last: String::new() }
    }

    pub fn poll(&mut self) -> Option<String> {
        let now = clipboard_seq();
        if now == self.seen {
            return None;
        }
        if self.settling != now {
            self.settling = now;
            return None;
        }
        self.seen = now;
        let text = get_clipboard_text().filter(|t| !t.is_empty())?;
        if text == self.last {
            return None;
        }
        self.last = text.clone();
        Some(text)
    }

    pub fn put(&mut self, text: &str) {
        self.last = text.to_string();
        set_clipboard_text(text);
        self.seen = clipboard_seq();
    }
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0xA3 | 0xA5 | 0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90
    )
}
