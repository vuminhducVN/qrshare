use super::config::{preset_label, preset_params, RemoteConfig, PRESETS};
use super::input;
use super::keyhook::{self, KeyMsg};
use super::parse_smart_credentials;
use super::protocol::*;
use super::viewer::{Trouble, ViewerSession, ViewerState, ViewerTelemetry};
use crate::icons;
use crate::theme::{self, pal, Btn, Kind};
use eframe::egui::{
    self, Align, Color32, CursorIcon, FontId, Frame, Key, Layout, Margin, MouseWheelUnit, PointerButton, Pos2, Rect,
    Rounding, Sense, Stroke, TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Vec2, ViewportCommand,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn enable_per_monitor_dpi_awareness() {
    // Load SetProcessDpiAwarenessContext dynamically so older Windows 10 (< 1703) / Win 8.1 never fail to launch.
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    unsafe {
        if let Ok(hmod) = GetModuleHandleA(PCSTR(c"user32.dll".as_ptr() as *const u8)) {
            if let Some(proc_fn) = GetProcAddress(hmod, PCSTR(c"SetProcessDpiAwarenessContext".as_ptr() as *const u8)) {
                let f: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(proc_fn);
                let _ = f(-4isize); // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            }
        }
    }
}

const VIDEO_TEX_OPTIONS: TextureOptions = TextureOptions {
    magnification: TextureFilter::Linear,
    minification: TextureFilter::Linear,
    wrap_mode: TextureWrapMode::ClampToEdge,
    mipmap_mode: Some(TextureFilter::Linear),
};

const MAX_RETRIES: u32 = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewerLaunchPayload {
    pub id9: String,
    pub password: String,
    pub custom_server_url: String,
    pub preset: u8,
    pub sharpen_text: bool,
    pub lang: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scaling {
    Fit,
    Stretch,
    /// One remote pixel = one local pixel; follows the pointer if the picture is larger than the window.
    Actual,
}

pub fn run_viewer_from_stdin() {
    enable_per_monitor_dpi_awareness();
    crate::precise_timers();
    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return;
    }
    let Ok(payload) = serde_json::from_str::<ViewerLaunchPayload>(raw.trim()) else { return };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format_id9(&payload.id9))
            .with_inner_size([1280.0, 768.0])
            .with_decorations(false)
            .with_icon(theme::icon_data()),
        ..Default::default()
    };
    #[cfg(feature = "devtest")]
    let options = eframe::NativeOptions { viewport: crate::ui_script::place(options.viewport.clone()), ..options };
    let res = eframe::run_native("QR Share Remote", options, Box::new(move |cc| Ok(Box::new(RemoteViewerApp::new(cc, payload)))));
    if let Err(e) = res {
        show_error_box("QR Share", &format!("Không mở được cửa sổ điều khiển:\r\n\r\n{}", e));
    }
}

pub fn show_error_box(title: &str, msg: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let m: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = MessageBoxW(HWND(std::ptr::null_mut()), PCWSTR(m.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONERROR);
    }
}

struct RemoteViewerApp {
    payload: ViewerLaunchPayload,
    en: bool,
    viewer: ViewerSession,
    /// Same session, for the keyboard thread.
    key_target: Arc<Mutex<ViewerSession>>,
    texture: Option<TextureHandle>,
    remote_size: (usize, usize),
    preset: u8,
    sharpen: bool,
    monitor: i32,
    scaling: Scaling,
    view_only: bool,
    clip_sync: bool,
    fullscreen: bool,
    /// Full screen: is the floating bar down, and since when is the pointer away from it?
    bar_open: bool,
    bar_leave_at: Option<Instant>,
    /// Position of the little tab along the top edge, 0..1.
    tab_x: f32,
    recorded_peer: bool,
    retries: u32,
    retry_at: Option<Instant>,
    new_pass: String,
    last_mouse_send: Instant,
    last_mouse: (u16, u16),
    buttons: HashSet<u8>,
    wheel_rest: Vec2,
    #[cfg(feature = "devtest")]
    script: crate::ui_script::Script,
}

impl RemoteViewerApp {
    fn new(cc: &eframe::CreationContext<'_>, payload: ViewerLaunchPayload) -> Self {
        theme::install(&cc.egui_ctx);
        let hwnd = theme::window_handle(cc);
        theme::polish_window(hwnd, (680, 420));

        let en = payload.lang == "en";
        let preset = payload.preset;
        let sharpen = payload.sharpen_text;
        let viewer = connect(&payload, 0, preset, sharpen, en, &cc.egui_ctx);
        let key_target = Arc::new(Mutex::new(viewer.clone()));
        let target = Arc::clone(&key_target);
        keyhook::install(hwnd, move |k| {
            if let Ok(v) = target.lock() {
                match k {
                    KeyMsg::Key { vk, scan, up, ext } => v.send_key_event(vk, scan, up, ext),
                    KeyMsg::Unit(u) => v.send_utf16_unit(u),
                }
            }
        });

        Self {
            en,
            viewer,
            key_target,
            payload,
            texture: None,
            remote_size: (1920, 1080),
            preset,
            sharpen,
            monitor: 0,
            scaling: Scaling::Fit,
            view_only: false,
            clip_sync: true,
            fullscreen: false,
            bar_open: false,
            bar_leave_at: None,
            tab_x: 0.5,
            recorded_peer: false,
            retries: 0,
            retry_at: None,
            new_pass: String::new(),
            last_mouse_send: Instant::now(),
            last_mouse: (0, 0),
            buttons: HashSet::new(),
            wheel_rest: Vec2::ZERO,
            #[cfg(feature = "devtest")]
            script: crate::ui_script::Script::load("QRS_VIEW_SCRIPT"),
        }
    }

    fn tr(&self, vi: &'static str, en: &'static str) -> &'static str {
        if self.en { en } else { vi }
    }

    fn reconnect(&mut self, ctx: &egui::Context) {
        self.viewer.disconnect();
        self.retry_at = None;
        self.buttons.clear();
        self.viewer = connect(&self.payload, self.monitor, self.preset, self.sharpen, self.en, ctx);
        self.viewer.set_clip_sync(self.clip_sync);
        *self.key_target.lock().unwrap() = self.viewer.clone();
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        // Show where the bar lives, then get out of the way.
        self.bar_open = on;
        self.bar_leave_at = on.then(|| Instant::now() + Duration::from_millis(1800));
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    fn send_quality(&self) {
        let (mw, fps, kbps) = preset_params(self.preset);
        self.viewer.send_config(self.monitor as i8, mw, fps, kbps);
    }

    fn persist_quality(&self) {
        let mut cfg = RemoteConfig::load_or_create();
        cfg.default_preset = self.preset;
        cfg.sharpen_text = self.sharpen;
        cfg.save();
    }

    // ------------------------------------------------------------ bar contents

    fn menus(&mut self, ui: &mut egui::Ui, tel: &ViewerTelemetry, compact: bool) {
        let ctx = ui.ctx().clone();
        let live = tel.state == ViewerState::Connected;
        let lbl = |s: &'static str| if compact { "" } else { s };
        let en = self.en;
        let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
        if live {
            let btn = Btn::new(lbl(tr("Thao tác", "Actions"))).icon(icons::KEYBOARD).kind(Kind::Ghost).height(32.0);
            theme::drop_down(ui, "menu_actions", btn, 268.0, |ui| {
                let keys = [
                    (tr("Mở Start (phím Windows)", "Open Start (Windows key)"), ACTION_WIN_KEY),
                    (tr("Chuyển cửa sổ (Alt + Tab)", "Switch window (Alt + Tab)"), ACTION_ALT_TAB),
                    (tr("Hiện màn hình Desktop", "Show desktop"), ACTION_SHOW_DESKTOP),
                    (tr("Mở Task Manager", "Open Task Manager"), ACTION_TASK_MANAGER),
                ];
                for (label, action) in keys {
                    if theme::menu_item(ui, "", label, "") {
                        self.viewer.send_special_action(action);
                        theme::close_menus(ui);
                    }
                }
                if theme::menu_item(ui, "", tr("Gửi phím F11", "Send F11"), "") {
                    self.viewer.send_key_event(0x7A, 0x57, false, false);
                    self.viewer.send_key_event(0x7A, 0x57, true, false);
                    theme::close_menus(ui);
                }
                theme::menu_line(ui);
                let tick = |on: bool| if on { icons::CHECK } else { "" };
                if theme::menu_item(ui, tick(self.clip_sync), tr("Copy / dán chung 2 máy", "Share clipboard both ways"), "") {
                    self.clip_sync = !self.clip_sync;
                    self.viewer.set_clip_sync(self.clip_sync);
                }
                if theme::menu_item(ui, tick(self.view_only), tr("Chỉ xem, không điều khiển", "View only"), "") {
                    self.view_only = !self.view_only;
                }
                theme::menu_line(ui);
                if theme::menu_item(ui, icons::LOCK, tr("Khoá máy kia rồi thoát", "Lock the other PC and leave"), "") {
                    self.viewer.send_special_action(ACTION_LOCK_HOST);
                    std::thread::sleep(Duration::from_millis(120));
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            });

            let btn = Btn::new(lbl(tr("Hiển thị", "View"))).icon(icons::MONITOR).kind(Kind::Ghost).height(32.0);
            theme::drop_down(ui, "menu_view", btn, 290.0, |ui| {
                let tick = |on: bool| if on { icons::CHECK } else { "" };
                theme::menu_title(ui, tr("Chất lượng hình", "Picture quality"));
                for idx in PRESETS {
                    let (name, detail) = preset_label(idx, en);
                    if theme::menu_item(ui, tick(self.preset == idx), name, detail) && self.preset != idx {
                        self.preset = idx;
                        self.persist_quality();
                        self.send_quality();
                    }
                }
                theme::menu_title(ui, tr("Kích cỡ", "Size"));
                for (mode, name) in [
                    (Scaling::Fit, tr("Vừa cửa sổ", "Fit to window")),
                    (Scaling::Stretch, tr("Kéo dãn cho kín", "Stretch")),
                    (Scaling::Actual, tr("Đúng kích thước thật", "Actual size")),
                ] {
                    if theme::menu_item(ui, tick(self.scaling == mode), name, "") {
                        self.scaling = mode;
                    }
                }
                if tel.monitors.len() > 1 {
                    theme::menu_title(ui, tr("Màn hình của máy kia", "The other PC's display"));
                    for m in &tel.monitors {
                        let name = format!("{} {}", tr("Màn", "Display"), m.index + 1);
                        if theme::menu_item(ui, tick(self.monitor == m.index), &name, &format!("{}×{}", m.width, m.height)) {
                            self.monitor = m.index;
                            self.send_quality();
                        }
                    }
                }
                theme::menu_line(ui);
                if theme::menu_item(ui, tick(self.sharpen), tr("Làm nét chữ", "Sharpen text"), "") {
                    self.sharpen = !self.sharpen;
                    self.viewer.set_sharpen(self.sharpen);
                    self.persist_quality();
                }
                if theme::menu_item(ui, icons::REFRESH_CW, tr("Tải lại hình", "Refresh picture"), "") {
                    self.viewer.request_keyframe();
                    theme::close_menus(ui);
                }
            });
        }

        let (icon, label) = if self.fullscreen {
            (icons::MINIMIZE, tr("Thu về cửa sổ", "Exit full screen"))
        } else {
            (icons::MAXIMIZE, tr("Toàn màn hình", "Full screen"))
        };
        if Btn::new(lbl(label)).icon(icon).kind(Kind::Ghost).height(32.0).show(ui).on_hover_text(format!("{} (F11)", label)).clicked() {
            let on = !self.fullscreen;
            self.set_fullscreen(&ctx, on);
        }
    }

    fn link_status(&self, ui: &mut egui::Ui, tel: &ViewerTelemetry) {
        if tel.state != ViewerState::Connected {
            return;
        }
        let p = pal();
        let weak = tel.silent_ms > 1500;
        let color = if weak || tel.ping_ms > 150 { p.warn } else { p.acc };
        theme::dot(ui, color);
        let txt = if weak {
            self.tr("mạng yếu", "weak network").to_string()
        } else {
            format!("{} ms", tel.ping_ms.max(1))
        };
        theme::text(ui, txt, theme::regular(12.5), p.muted).on_hover_text(format!(
            "{}\n{}×{} · {} {} · {:.1} Mbps\n{}",
            tel.link_label,
            self.remote_size.0,
            self.remote_size.1,
            tel.fps,
            self.tr("hình/giây", "fps"),
            tel.kbps as f32 / 1000.0,
            tel.encoder_name
        ));
    }

    fn title(&self, tel: &ViewerTelemetry) -> String {
        if tel.host_name.is_empty() { format_id9(&self.payload.id9) } else { tel.host_name.clone() }
    }

    /// Normal window: everything sits in the title bar, so nothing covers the picture.
    fn window_bar(&mut self, ctx: &egui::Context, tel: &ViewerTelemetry) {
        let compact = ctx.screen_rect().width() < 900.0;
        theme::window_bar(ctx, 48.0, |ui| {
            theme::logo(ui, 22.0);
            theme::text(ui, self.title(tel), theme::semi(14.0), pal().text);
            self.link_status(ui, tel);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.scope(|ui| {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        // Measure once, then push everything to the right edge.
                        let id = ui.id().with(("bar_w", compact));
                        let w = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(380.0);
                        ui.add_space((ui.available_width() - w).max(0.0));
                        let x0 = ui.cursor().left();
                        self.menus(ui, tel, compact);
                        let used = ui.min_rect().right() - x0;
                        if (used - w).abs() > 0.5 {
                            ui.data_mut(|d| d.insert_temp(id, used));
                            ui.ctx().request_repaint();
                        }
                    });
                });
            });
        });
    }

    /// Full screen, like UltraViewer: a small tab at the top edge. Only a click opens the bar, and
    /// the bar floats over the picture, which therefore never moves or changes size.
    fn floating_bar(&mut self, ctx: &egui::Context, tel: &ViewerTelemetry) {
        let p = pal();
        let screen = ctx.screen_rect();
        let t = ctx.animate_bool_with_time(egui::Id::new("bar_anim"), self.bar_open, 0.14);
        let now = Instant::now();

        let mut bar_rect = Rect::NOTHING;
        if t > 0.0 {
            let id = egui::Id::new("float_bar");
            let w = ctx.data(|d| d.get_temp::<f32>(id)).unwrap_or(640.0);
            let half = w / 2.0;
            let cx = (screen.left() + screen.width() * self.tab_x).clamp(screen.left() + half + 8.0, (screen.right() - half - 8.0).max(screen.left() + half + 8.0));
            let area = egui::Area::new(id)
                .order(egui::Order::Middle)
                .constrain(false)
                .fixed_pos(Pos2::new(cx - half, screen.top() + 8.0 - (1.0 - t) * 64.0))
                .show(ctx, |ui| {
                    Frame::none()
                        .fill(p.card)
                        .stroke(Stroke::new(1.0_f32, p.line))
                        .rounding(Rounding::same(12.0))
                        .inner_margin(Margin::symmetric(8.0, 6.0))
                        .shadow(ctx.style().visuals.popup_shadow)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.set_height(32.0);
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.add_space(8.0);
                                theme::text(ui, self.title(tel), theme::semi(13.5), p.text);
                                ui.add_space(4.0);
                                self.link_status(ui, tel);
                                ui.add_space(6.0);
                                self.menus(ui, tel, screen.width() < 760.0);
                                if theme::icon_btn(ui, icons::MINUS, self.tr("Ẩn xuống thanh taskbar", "Minimise"), 32.0, Kind::Ghost).clicked() {
                                    ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                                }
                                if Btn::new(self.tr("Ngắt", "Disconnect")).icon(icons::X).kind(Kind::Danger).height(32.0).show(ui).clicked() {
                                    ctx.send_viewport_cmd(ViewportCommand::Close);
                                }
                                if theme::icon_btn(ui, icons::CHEVRON_UP, self.tr("Ẩn thanh này", "Hide this bar"), 32.0, Kind::Ghost).clicked() {
                                    self.bar_open = false;
                                }
                            });
                        });
                });
            bar_rect = area.response.rect;
            if (bar_rect.width() - w).abs() > 0.5 {
                ctx.data_mut(|d| d.insert_temp(id, bar_rect.width()));
                ctx.request_repaint();
            }
        }

        if self.bar_open {
            let near = ctx.input(|i| i.pointer.latest_pos()).is_some_and(|m| bar_rect.expand(18.0).contains(m));
            if near || ctx.memory(|m| m.any_popup_open()) {
                self.bar_leave_at = None;
            } else {
                let at = *self.bar_leave_at.get_or_insert(now + Duration::from_millis(700));
                if now >= at {
                    self.bar_open = false;
                    self.bar_leave_at = None;
                } else {
                    ctx.request_repaint_after(at - now);
                }
            }
        }
        if t < 1.0 && !self.bar_open {
            let size = Vec2::new(64.0, 18.0);
            let x = (screen.left() + screen.width() * self.tab_x - size.x / 2.0).clamp(screen.left(), screen.right() - size.x);
            egui::Area::new(egui::Id::new("float_tab")).order(egui::Order::Middle).fixed_pos(Pos2::new(x, screen.top())).show(ctx, |ui| {
                let (r, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
                let hot = resp.hovered() || resp.dragged();
                let a = if hot { 1.0 } else { 0.55 } * (1.0 - t);
                let round = Rounding { nw: 0.0, ne: 0.0, sw: 9.0, se: 9.0 };
                ui.painter().rect(r, round, p.card.gamma_multiply(a), Stroke::new(1.0_f32, p.line.gamma_multiply(a)));
                theme::icon_at(ui.painter(), r.center(), icons::CHEVRON_DOWN, 14.0, p.text.gamma_multiply(a));
                if resp.dragged() {
                    self.tab_x = (self.tab_x + resp.drag_delta().x / screen.width()).clamp(0.0, 1.0);
                }
                if resp.clicked() {
                    self.bar_open = true;
                    self.bar_leave_at = None;
                }
                resp.on_hover_cursor(CursorIcon::PointingHand);
            });
        }
    }

    // ------------------------------------------------------------ remote screen

    fn draw_rect(&self, view: Rect, ppp: f32, pointer: Option<Pos2>) -> Rect {
        let (fw, fh) = (self.remote_size.0 as f32, self.remote_size.1.max(1) as f32);
        match self.scaling {
            Scaling::Stretch => view,
            Scaling::Fit => {
                let k = (view.width() / fw).min(view.height() / fh);
                Rect::from_center_size(view.center(), Vec2::new(fw * k, fh * k))
            }
            Scaling::Actual => {
                let size = Vec2::new(fw, fh) / ppp;
                let rel = pointer.unwrap_or(view.center()) - view.min;
                let axis = |view_len: f32, pic: f32, at: f32| {
                    if pic <= view_len { (view_len - pic) / 2.0 } else { -(pic - view_len) * (at / view_len).clamp(0.0, 1.0) }
                };
                let off = Vec2::new(axis(view.width(), size.x, rel.x), axis(view.height(), size.y, rel.y));
                Rect::from_min_size(view.min + off, size)
            }
        }
    }

    fn release_buttons(&mut self) {
        for b in self.buttons.drain() {
            self.viewer.send_mouse_button(b, false, self.last_mouse.0, self.last_mouse.1);
        }
    }

    fn forward_mouse(&mut self, ctx: &egui::Context, pic: Rect, cursor: u8) {
        let over_ui = |pos: Pos2| ctx.layer_id_at(pos).is_some_and(|l| l.order != egui::Order::Background);
        let norm = |pos: Pos2| {
            let f = |v: f32, min: f32, len: f32| (((v - min) / len.max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16;
            (f(pos.x, pic.left(), pic.width()), f(pos.y, pic.top(), pic.height()))
        };

        if let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) {
            let inside = pic.contains(pos) && !over_ui(pos);
            if inside && ctx.input(|i| i.pointer.has_pointer()) {
                ctx.set_cursor_icon(egui_cursor(cursor));
            }
            if inside || !self.buttons.is_empty() {
                let at = norm(pos);
                if at != self.last_mouse {
                    let wait = Duration::from_millis(8).saturating_sub(self.last_mouse_send.elapsed());
                    if wait.is_zero() {
                        self.last_mouse = at;
                        self.last_mouse_send = Instant::now();
                        self.viewer.send_mouse_move(at.0, at.1);
                    } else {
                        ctx.request_repaint_after(wait); // the final position must always arrive
                    }
                }
            }
        }

        for ev in ctx.input(|i| i.events.clone()) {
            match ev {
                egui::Event::PointerButton { pos, button, pressed, .. } => {
                    let b = match button {
                        PointerButton::Primary => MOUSE_LEFT,
                        PointerButton::Secondary => MOUSE_RIGHT,
                        PointerButton::Middle => MOUSE_MIDDLE,
                        PointerButton::Extra1 => MOUSE_X1,
                        PointerButton::Extra2 => MOUSE_X2,
                    };
                    // Only clicks that start on the picture belong to the other PC.
                    let ours = if pressed { pic.contains(pos) && !over_ui(pos) && self.buttons.insert(b) } else { self.buttons.remove(&b) };
                    if ours {
                        self.last_mouse = norm(pos);
                        self.viewer.send_mouse_button(b, pressed, self.last_mouse.0, self.last_mouse.1);
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if ctx.input(|i| i.pointer.latest_pos()).is_none_or(over_ui) {
                        continue;
                    }
                    let scale = match unit {
                        MouseWheelUnit::Line => 120.0,
                        MouseWheelUnit::Page => 360.0,
                        MouseWheelUnit::Point => 3.0,
                    };
                    // Touchpads send tiny steps; collect them instead of rounding them away.
                    self.wheel_rest += delta * scale;
                    let whole = Vec2::new(self.wheel_rest.x.trunc().clamp(-1200.0, 1200.0), self.wheel_rest.y.trunc().clamp(-1200.0, 1200.0));
                    if whole != Vec2::ZERO {
                        self.wheel_rest -= whole;
                        self.viewer.send_mouse_wheel(whole.x as i16, whole.y as i16);
                    }
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------ connecting / errors

    fn message_screen(&mut self, ui: &mut egui::Ui, tel: &ViewerTelemetry) {
        let p = pal();
        let ctx = ui.ctx().clone();
        let bad = matches!(tel.state, ViewerState::Error | ViewerState::Disconnected);
        let auto = self.retry_at.is_some();
        let want_pass = tel.trouble == Trouble::WrongPassword;
        let height = if want_pass { 250.0 } else if bad { 170.0 } else { 90.0 };
        let area = Rect::from_center_size(ui.max_rect().center(), Vec2::new(440.0f32.min(ui.available_width() - 32.0), height));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Center)), |ui| {
            if !bad || auto {
                ui.add(egui::Spinner::new().size(26.0).color(p.acc));
            } else {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                theme::icon_at(ui.painter(), r.center(), if want_pass { icons::LOCK } else { icons::UNPLUG }, 28.0, p.err);
            }
            ui.add_space(12.0);
            let msg = if auto {
                format!("{} {} ({}/{})", tel.status_message, self.tr("Đang tự nối lại...", "Reconnecting..."), self.retries, MAX_RETRIES)
            } else {
                tel.status_message.clone()
            };
            let galley = ui.painter().layout(msg, theme::medium(15.0), p.text, ui.available_width());
            let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y), Sense::hover());
            ui.painter().galley(Pos2::new(r.center().x - galley.size().x / 2.0, r.top()), galley, p.text);
            if !bad || auto {
                return;
            }
            ui.add_space(18.0);
            let mut go = false;
            if want_pass {
                let mut paste = false;
                let r = theme::field(
                    ui,
                    &mut self.new_pass,
                    if self.en { "Password" } else { "Mật khẩu" },
                    false,
                    FontId::new(16.0, theme::medium(16.0).family),
                    32.0,
                    |ui| paste = theme::icon_btn(ui, icons::CLIPBOARD_PASTE, if self.en { "Paste" } else { "Dán" }, 32.0, Kind::Ghost).clicked(),
                );
                if paste {
                    let clip = input::get_clipboard_text().unwrap_or_default();
                    self.new_pass = parse_smart_credentials(&clip).1.unwrap_or_else(|| clip.trim().chars().take(64).collect());
                }
                go |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                ui.add_space(12.0);
            }
            ui.horizontal(|ui| {
                let w = 150.0;
                ui.add_space((ui.available_width() - w * 2.0 - 8.0) / 2.0);
                let ready = !want_pass || !self.new_pass.trim().is_empty();
                go |= Btn::new(self.tr("Kết nối lại", "Reconnect")).kind(Kind::Primary).width(w).enabled(ready).show(ui).clicked();
                if Btn::new(self.tr("Đóng", "Close")).width(w).show(ui).clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                if go && ready {
                    if want_pass {
                        self.payload.password = self.new_pass.trim().to_string();
                    }
                    self.retries = 0;
                    self.reconnect(&ctx);
                }
            });
        });
    }

    fn banner(&self, ctx: &egui::Context, text: &str) {
        let p = pal();
        egui::Area::new(egui::Id::new("banner")).order(egui::Order::Middle).interactable(false).anchor(egui::Align2::CENTER_BOTTOM, [0.0, -24.0]).show(ctx, |ui| {
            Frame::none().fill(p.card).stroke(Stroke::new(1.0_f32, p.warn)).rounding(Rounding::same(10.0)).inner_margin(Margin::symmetric(16.0, 10.0)).show(ui, |ui| {
                ui.set_max_width(560.0);
                theme::wrapped(ui, text, theme::medium(13.5), p.text);
            });
        });
    }
}

fn connect(payload: &ViewerLaunchPayload, monitor: i32, preset: u8, sharpen: bool, en: bool, ctx: &egui::Context) -> ViewerSession {
    let (mw, fps, kbps) = preset_params(preset);
    ViewerSession::connect(
        payload.id9.clone(),
        payload.password.clone(),
        payload.custom_server_url.clone(),
        Some((monitor as i8, mw, fps, kbps)),
        sharpen,
        en,
        ctx.clone(),
    )
}

fn egui_cursor(c: u8) -> CursorIcon {
    match c {
        CURSOR_TEXT => CursorIcon::Text,
        CURSOR_HAND => CursorIcon::PointingHand,
        CURSOR_WAIT => CursorIcon::Wait,
        CURSOR_PROGRESS => CursorIcon::Progress,
        CURSOR_CROSS => CursorIcon::Crosshair,
        CURSOR_SIZE_NWSE => CursorIcon::ResizeNwSe,
        CURSOR_SIZE_NESW => CursorIcon::ResizeNeSw,
        CURSOR_SIZE_WE => CursorIcon::ResizeHorizontal,
        CURSOR_SIZE_NS => CursorIcon::ResizeVertical,
        CURSOR_SIZE_ALL => CursorIcon::Move,
        CURSOR_NO => CursorIcon::NotAllowed,
        CURSOR_HELP => CursorIcon::Help,
        CURSOR_IN_VIDEO => CursorIcon::None,
        _ => CursorIcon::Default,
    }
}

impl eframe::App for RemoteViewerApp {
    #[cfg(feature = "devtest")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.script.feed(ctx, raw);
    }

    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let tel = self.viewer.telemetry();
        let live = tel.state == ViewerState::Connected;

        if live && !self.recorded_peer {
            self.recorded_peer = true;
            RemoteConfig::load_or_create().record_peer(&self.payload.id9, &tel.host_name);
            ctx.send_viewport_cmd(ViewportCommand::Title(format!("{} — QR Share", tel.host_name)));
        }
        if let Some(f) = self.viewer.take_latest_frame() {
            self.remote_size = (f.width, f.height);
            self.retries = 0;
            match self.texture.as_mut() {
                Some(tex) => tex.set(f.image, VIDEO_TEX_OPTIONS),
                None => self.texture = Some(ctx.load_texture("remote_screen", f.image, VIDEO_TEX_OPTIONS)),
            }
        }

        // The line dropped: try again a few times before bothering anyone.
        let worth_it = tel.state == ViewerState::Disconnected && tel.trouble == Trouble::Lost
            || tel.state == ViewerState::Error && self.retries > 0 && matches!(tel.trouble, Trouble::NotFound | Trouble::NoInternet | Trouble::Blocked);
        if worth_it && self.retry_at.is_none() && self.retries < MAX_RETRIES {
            self.retries += 1;
            self.retry_at = Some(Instant::now() + Duration::from_secs(if self.retries == 1 { 1 } else { 4 }));
        }
        if let Some(at) = self.retry_at {
            if Instant::now() >= at {
                self.reconnect(ctx);
            } else {
                ctx.request_repaint_after(at - Instant::now());
            }
        }

        if ctx.input(|i| i.key_pressed(Key::F11)) {
            let on = !self.fullscreen;
            self.set_fullscreen(ctx, on);
        }
        if !self.fullscreen {
            self.window_bar(ctx, &tel);
        }

        egui::CentralPanel::default().frame(Frame::none().fill(Color32::BLACK)).show(ctx, |ui| {
            let view = ui.max_rect();
            let pic = self.draw_rect(view, ctx.pixels_per_point(), ctx.input(|i| i.pointer.latest_pos()));
            let showing = live && self.texture.is_some();
            if let Some(tex) = &self.texture {
                let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                ui.painter().with_clip_rect(view).image(tex.id(), pic, uv, if live { Color32::WHITE } else { Color32::from_gray(50) });
            } else {
                ui.painter().rect_filled(view, Rounding::ZERO, pal().bg);
            }

            let focused = ctx.input(|i| i.focused);
            let popup = ctx.memory(|m| m.any_popup_open());
            let control = showing && focused && !self.view_only;
            keyhook::set_capture(control && !popup, self.fullscreen);
            if control && !popup {
                self.forward_mouse(ctx, pic.intersect(view), tel.cursor);
            } else {
                self.release_buttons();
            }
            if !showing {
                if self.texture.is_some() {
                    let r = Rect::from_center_size(view.center(), Vec2::new(500.0, 300.0));
                    ui.painter().rect_filled(r, Rounding::same(14.0), pal().card);
                }
                self.message_screen(ui, &tel);
            }
        });

        if self.fullscreen {
            self.floating_bar(ctx, &tel);
        }
        if live && tel.host_blocked {
            self.banner(ctx, self.tr(
                "Máy kia đang ở màn hình khoá hoặc hộp xin quyền Admin. Windows chỉ cho bấm trực tiếp trên máy đó.",
                "The other PC shows its lock screen or an admin prompt. Windows only accepts clicks made on that PC itself.",
            ));
        } else if live && tel.host_needs_admin {
            self.banner(ctx, self.tr(
                "Cửa sổ đang mở bên máy kia chạy quyền Admin nên chuột và phím bị Windows chặn. Bật quyền Admin trong cài đặt QR Share của máy đó.",
                "The window in front on the other PC runs as administrator, so Windows blocks mouse and keys. Turn on administrator rights in QR Share's settings there.",
            ));
        } else if live && tel.silent_ms > 3000 {
            self.banner(ctx, self.tr("Mạng đang chập chờn, chờ máy kia phản hồi...", "Unstable network, waiting for the other PC..."));
        }
        if tel.state == ViewerState::Connecting {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        keyhook::set_capture(false, false);
        std::thread::sleep(Duration::from_millis(20));
        self.viewer.disconnect();
    }
}
