use super::config::{preset_params, RemoteConfig};
use super::input;
use super::protocol::*;
use super::viewer::{ViewerSession, ViewerState};
use eframe::egui::{
    self, Align, Color32, EventFilter, FontData, FontDefinitions, FontFamily, Frame, Key, Layout,
    MouseWheelUnit, PointerButton, Pos2, RichText, Rounding, Sense, Shape, Stroke,
    TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Vec2, ViewportCommand,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::time::{Duration, Instant};

pub(crate) fn enable_per_monitor_dpi_awareness() {
    // Load SetProcessDpiAwarenessContext dynamically so older Windows 10 (< 1703) / Win 8.1 never fail to launch.
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    unsafe {
        if let Ok(hmod) = GetModuleHandleA(PCSTR(b"user32.dll\0".as_ptr())) {
            if let Some(proc_fn) = GetProcAddress(hmod, PCSTR(b"SetProcessDpiAwarenessContext\0".as_ptr())) {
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

const BG_WINDOW: Color32 = Color32::from_rgb(10, 14, 24);
const BG_CARD: Color32 = Color32::from_rgb(17, 23, 38);
const BG_ELEVATED: Color32 = Color32::from_rgb(24, 33, 54);
const BG_INPUT: Color32 = Color32::from_rgb(11, 16, 29);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 50, 76);

const ACCENT_BLUE: Color32 = Color32::from_rgb(0, 113, 227);
const ACCENT_CYAN: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_GREEN: Color32 = Color32::from_rgb(31, 157, 85);
const ACCENT_RED: Color32 = Color32::from_rgb(215, 0, 21);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);

const TEXT_MAIN: Color32 = Color32::from_rgb(243, 246, 252);
const TEXT_SUB: Color32 = Color32::from_rgb(148, 163, 184);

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
enum QualityPreset {
    Sharp1080p30,
    Fast720p30,
    Smooth1080p60,
    Sharp2K30,
    Native4K30,
}

impl QualityPreset {
    fn from_index(idx: u8) -> Self {
        match idx {
            1 => QualityPreset::Fast720p30,
            2 => QualityPreset::Smooth1080p60,
            3 => QualityPreset::Sharp2K30,
            4 => QualityPreset::Native4K30,
            _ => QualityPreset::Sharp1080p30,
        }
    }

    fn to_index(self) -> u8 {
        match self {
            QualityPreset::Sharp1080p30 => 0,
            QualityPreset::Fast720p30 => 1,
            QualityPreset::Smooth1080p60 => 2,
            QualityPreset::Sharp2K30 => 3,
            QualityPreset::Native4K30 => 4,
        }
    }

    fn label(&self, en: bool) -> &'static str {
        if en {
            match self {
                QualityPreset::Sharp1080p30 => "1080p • 30 FPS (Sharp)",
                QualityPreset::Fast720p30 => "720p • 30 FPS (Fast / 4G)",
                QualityPreset::Smooth1080p60 => "1080p • 60 FPS (Smooth)",
                QualityPreset::Sharp2K30 => "2K • 30 FPS (Large screen)",
                QualityPreset::Native4K30 => "4K Native • 30 FPS",
            }
        } else {
            match self {
                QualityPreset::Sharp1080p30 => "1080p • 30 FPS (Siêu nét)",
                QualityPreset::Fast720p30 => "720p • 30 FPS (Tốc độ cao)",
                QualityPreset::Smooth1080p60 => "1080p • 60 FPS (Siêu mượt)",
                QualityPreset::Sharp2K30 => "2K • 30 FPS (Màn lớn)",
                QualityPreset::Native4K30 => "4K Gốc • 30 FPS (Nguyên bản)",
            }
        }
    }

    fn params(&self) -> (u16, u8, u16) {
        preset_params(self.to_index())
    }
}

pub fn run_viewer_from_stdin() {
    enable_per_monitor_dpi_awareness();

    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        return;
    }
    let payload: ViewerLaunchPayload = match serde_json::from_str(raw.trim()) {
        Ok(p) => p,
        Err(_) => return,
    };

    let title = format!("QR Share Remote — {}", format_id9(&payload.id9));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size([1240.0, 740.0])
            .with_min_inner_size([760.0, 480.0])
            .with_icon(build_viewer_icon()),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "QR Share Remote",
        options,
        Box::new(move |cc| Ok(Box::new(RemoteViewerApp::new(cc, payload)))),
    );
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
    viewer: Option<ViewerSession>,
    remote_texture: Option<TextureHandle>,
    remote_size: (usize, usize),
    quality_preset: QualityPreset,
    sharpen_text: bool,
    selected_monitor: i32,
    is_fullscreen: bool,
    fullscreen_bar_open: bool,
    recorded_peer: bool,
    title_updated: bool,
    last_mouse_send: Instant,
    last_mouse_norm: (u16, u16),
    prev_mods: (bool, bool, bool, bool),
    pressed_vks: HashSet<u16>,
    last_local_clip: String,
}

impl RemoteViewerApp {
    fn new(cc: &eframe::CreationContext<'_>, payload: ViewerLaunchPayload) -> Self {
        setup_vietnamese_fonts(&cc.egui_ctx);
        apply_viewer_theme(&cc.egui_ctx);

        let en = payload.lang == "en";
        let quality_preset = QualityPreset::from_index(payload.preset);
        let (mw, fps, kbps) = quality_preset.params();

        let viewer = ViewerSession::connect(
            payload.id9.clone(),
            payload.password.clone(),
            payload.custom_server_url.clone(),
            Some((0, mw, fps, kbps)),
            payload.sharpen_text,
            en,
            cc.egui_ctx.clone(),
        );

        Self {
            en,
            sharpen_text: payload.sharpen_text,
            payload,
            viewer: Some(viewer),
            remote_texture: None,
            remote_size: (1920, 1080),
            quality_preset,
            selected_monitor: 0,
            is_fullscreen: false,
            fullscreen_bar_open: true,
            recorded_peer: false,
            title_updated: false,
            last_mouse_send: Instant::now(),
            last_mouse_norm: (0, 0),
            prev_mods: (false, false, false, false),
            pressed_vks: HashSet::new(),
            last_local_clip: input::get_clipboard_text().unwrap_or_default(),
        }
    }

    fn tr(&self, vi: &'static str, en: &'static str) -> &'static str {
        if self.en { en } else { vi }
    }

    fn reconnect(&mut self, ctx: &egui::Context) {
        if let Some(v) = self.viewer.take() {
            v.disconnect();
        }
        self.remote_texture = None;
        self.recorded_peer = false;
        self.title_updated = false;
        let (mw, fps, kbps) = self.quality_preset.params();
        self.viewer = Some(ViewerSession::connect(
            self.payload.id9.clone(),
            self.payload.password.clone(),
            self.payload.custom_server_url.clone(),
            Some((self.selected_monitor as i8, mw, fps, kbps)),
            self.sharpen_text,
            self.en,
            ctx.clone(),
        ));
    }

    fn close_window(&mut self, ctx: &egui::Context) {
        if let Some(v) = self.viewer.take() {
            v.disconnect();
        }
        if self.is_fullscreen {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn persist_quality(&self) {
        let mut cfg = RemoteConfig::load_or_create();
        cfg.default_preset = self.quality_preset.to_index();
        cfg.sharpen_text = self.sharpen_text;
        cfg.save();
    }

    fn forward_viewport_input(&mut self, ctx: &egui::Context, draw_rect: egui::Rect, resp: &egui::Response) {
        let Some(ref viewer) = self.viewer else { return };

        if !ctx.input(|i| i.focused) {
            if self.prev_mods.0 {
                viewer.send_key_event(0x11, 0, true, false);
            }
            if self.prev_mods.1 {
                viewer.send_key_event(0x10, 0, true, false);
            }
            if self.prev_mods.2 {
                viewer.send_key_event(0x12, 0, true, false);
            }
            self.prev_mods = (false, false, false, false);
            for vk in self.pressed_vks.drain() {
                viewer.send_key_event(vk, 0, true, false);
            }
            return;
        }

        if ctx.memory(|m| m.any_popup_open()) {
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::F11)) {
            self.is_fullscreen = !self.is_fullscreen;
            self.fullscreen_bar_open = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
            return;
        }

        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            if draw_rect.contains(pos) || resp.dragged() {
                let nx = (((pos.x - draw_rect.left()) / draw_rect.width().max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16;
                let ny = (((pos.y - draw_rect.top()) / draw_rect.height().max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16;
                if (nx, ny) != self.last_mouse_norm && self.last_mouse_send.elapsed() >= Duration::from_millis(8) {
                    self.last_mouse_norm = (nx, ny);
                    self.last_mouse_send = Instant::now();
                    viewer.send_mouse_move(nx, ny);
                }
            }
        }

        let events = ctx.input(|i| i.events.clone());
        let mods = ctx.input(|i| i.modifiers);

        let cur_mods = (mods.ctrl, mods.shift, mods.alt, mods.mac_cmd);
        if cur_mods.0 != self.prev_mods.0 {
            viewer.send_key_event(0x11, 0, !cur_mods.0, false);
        }
        if cur_mods.1 != self.prev_mods.1 {
            viewer.send_key_event(0x10, 0, !cur_mods.1, false);
        }
        if cur_mods.2 != self.prev_mods.2 {
            viewer.send_key_event(0x12, 0, !cur_mods.2, false);
        }
        self.prev_mods = cur_mods;

        for ev in events {
            match ev {
                egui::Event::PointerButton { pos, button, pressed, .. } => {
                    if !draw_rect.contains(pos) && pressed {
                        continue;
                    }
                    let nx = (((pos.x - draw_rect.left()) / draw_rect.width().max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16;
                    let ny = (((pos.y - draw_rect.top()) / draw_rect.height().max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16;
                    self.last_mouse_norm = (nx, ny);
                    let proto_btn = match button {
                        PointerButton::Primary => MOUSE_LEFT,
                        PointerButton::Secondary => MOUSE_RIGHT,
                        PointerButton::Middle => MOUSE_MIDDLE,
                        PointerButton::Extra1 => MOUSE_X1,
                        PointerButton::Extra2 => MOUSE_X2,
                    };
                    viewer.send_mouse_button(proto_btn, pressed, nx, ny);
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    let scale = match unit {
                        MouseWheelUnit::Line => 120.0,
                        MouseWheelUnit::Page => 360.0,
                        MouseWheelUnit::Point => 3.0,
                    };
                    let dx = (delta.x * scale).clamp(-1200.0, 1200.0) as i16;
                    let dy = (delta.y * scale).clamp(-1200.0, 1200.0) as i16;
                    if dx != 0 || dy != 0 {
                        viewer.send_mouse_wheel(dx, dy);
                    }
                }
                egui::Event::Copy => {
                    let need_ctrl = !self.prev_mods.0;
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, false, false);
                    }
                    viewer.send_key_event(0x43, 0, false, false);
                    viewer.send_key_event(0x43, 0, true, false);
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, true, false);
                    }
                }
                egui::Event::Cut => {
                    let need_ctrl = !self.prev_mods.0;
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, false, false);
                    }
                    viewer.send_key_event(0x58, 0, false, false);
                    viewer.send_key_event(0x58, 0, true, false);
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, true, false);
                    }
                }
                egui::Event::Paste(_) => {
                    if let Some(cur_clip) = input::get_clipboard_text() {
                        if !cur_clip.is_empty() && cur_clip != self.last_local_clip {
                            self.last_local_clip = cur_clip;
                            viewer.push_clipboard_to_host();
                        }
                    }
                    let need_ctrl = !self.prev_mods.0;
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, false, false);
                    }
                    viewer.send_key_event(0x56, 0, false, false);
                    viewer.send_key_event(0x56, 0, true, false);
                    if need_ctrl {
                        viewer.send_key_event(0x11, 0, true, false);
                    }
                }
                egui::Event::Key { key, pressed, repeat, .. } => {
                    if repeat && !pressed {
                        continue;
                    }
                    if let Some((vk, ext)) = egui_key_to_vk(key) {
                        if pressed {
                            self.pressed_vks.insert(vk);
                        } else {
                            self.pressed_vks.remove(&vk);
                        }
                        viewer.send_key_event(vk, 0, !pressed, ext);
                    }
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for RemoteViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut should_close = false;
        let mut should_retry = false;

        let tel = match self.viewer.as_ref() {
            Some(v) => v.telemetry(),
            None => return,
        };

        if tel.state == ViewerState::Connected {
            if !self.recorded_peer {
                self.recorded_peer = true;
                let mut cfg = RemoteConfig::load_or_create();
                cfg.record_peer(&self.payload.id9, &tel.host_name);
            }
            if !self.title_updated && !tel.host_name.is_empty() {
                self.title_updated = true;
                ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                    "QR Share Remote — {}",
                    tel.host_name
                )));
            }
        }

        if let Some(ref v) = self.viewer {
            if let Some(frame) = v.take_latest_frame() {
                self.remote_size = (frame.width, frame.height);
                match self.remote_texture.as_mut() {
                    Some(tex) => tex.set(frame.image, VIDEO_TEX_OPTIONS),
                    None => {
                        self.remote_texture = Some(ctx.load_texture("remote_screen", frame.image, VIDEO_TEX_OPTIONS));
                    }
                }
            }
        }

        let hover_y = ctx.input(|i| i.pointer.hover_pos().map(|p| p.y));
        let any_popup = ctx.memory(|m| m.any_popup_open());
        if self.is_fullscreen {
            if any_popup || hover_y.map(|y| y <= 12.0).unwrap_or(false) {
                self.fullscreen_bar_open = true;
            } else if hover_y.map(|y| y > 48.0).unwrap_or(false) {
                self.fullscreen_bar_open = false;
            }
        } else {
            self.fullscreen_bar_open = true;
        }

        if !self.is_fullscreen || self.fullscreen_bar_open || tel.state != ViewerState::Connected {
            let connecting_lbl = self.tr("Đang kết nối...", "Connecting...");
            let en = self.en;
            egui::TopBottomPanel::top("remote_toolbar")
                .frame(
                    Frame::none()
                        .fill(Color32::from_rgb(13, 19, 32))
                        .inner_margin(egui::Margin::symmetric(12.0, 5.0))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        draw_brand_badge(ui, 20.0);
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(if tel.host_name.is_empty() { connecting_lbl } else { &tel.host_name })
                                .strong()
                                .size(12.5)
                                .color(TEXT_MAIN),
                        );

                        ui.add_space(6.0);

                        if tel.state == ViewerState::Connected {
                            let ping_color = if tel.ping_ms <= 30 {
                                ACCENT_GREEN
                            } else if tel.ping_ms <= 80 {
                                ACCENT_CYAN
                            } else {
                                ACCENT_AMBER
                            };
                            let badge = Frame::none()
                                .fill(BG_INPUT)
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                .rounding(Rounding::same(7.0))
                                .inner_margin(egui::Margin::symmetric(9.0, 3.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "● {} • {}×{} • {} ms • {} FPS • {:.1} Mbps",
                                            tel.link_label,
                                            self.remote_size.0,
                                            self.remote_size.1,
                                            tel.ping_ms,
                                            tel.fps,
                                            tel.kbps as f32 / 1000.0
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(ping_color),
                                    );
                                });
                            if !tel.encoder_name.is_empty() {
                                badge.response.on_hover_text(format!("GPU Encoder: {}", tel.encoder_name));
                            }

                            ui.add_space(4.0);

                            if tel.monitors.len() > 1 {
                                let mon_lbl = if en {
                                    format!("Display {}", self.selected_monitor + 1)
                                } else {
                                    format!("Màn {}", self.selected_monitor + 1)
                                };
                                egui::ComboBox::from_id_salt("mon_combo")
                                    .selected_text(RichText::new(mon_lbl).size(11.5).color(TEXT_MAIN))
                                    .width(82.0)
                                    .show_ui(ui, |ui| {
                                        for m in &tel.monitors {
                                            if ui.selectable_value(&mut self.selected_monitor, m.index, &m.name).clicked() {
                                                if let Some(ref v) = self.viewer {
                                                    let (mw, fps, kbps) = self.quality_preset.params();
                                                    v.send_config(self.selected_monitor as i8, mw, fps, kbps);
                                                }
                                            }
                                        }
                                    });
                            }

                            let old_preset = self.quality_preset;
                            egui::ComboBox::from_id_salt("quality_combo")
                                .selected_text(RichText::new(self.quality_preset.label(en)).size(11.5).color(TEXT_MAIN))
                                .width(190.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.quality_preset, QualityPreset::Sharp1080p30, QualityPreset::Sharp1080p30.label(en));
                                    ui.selectable_value(&mut self.quality_preset, QualityPreset::Fast720p30, QualityPreset::Fast720p30.label(en));
                                    ui.selectable_value(&mut self.quality_preset, QualityPreset::Smooth1080p60, QualityPreset::Smooth1080p60.label(en));
                                    ui.selectable_value(&mut self.quality_preset, QualityPreset::Sharp2K30, QualityPreset::Sharp2K30.label(en));
                                    ui.selectable_value(&mut self.quality_preset, QualityPreset::Native4K30, QualityPreset::Native4K30.label(en));
                                });
                            if self.quality_preset != old_preset {
                                self.persist_quality();
                                if let Some(ref v) = self.viewer {
                                    let (mw, fps, kbps) = self.quality_preset.params();
                                    v.send_config(self.selected_monitor as i8, mw, fps, kbps);
                                }
                            }

                            let cas_txt = if en {
                                if self.sharpen_text { "Sharp: On" } else { "Sharp: Off" }
                            } else if self.sharpen_text {
                                "Nét chữ: Bật"
                            } else {
                                "Nét chữ: Tắt"
                            };
                            let cas_btn = egui::Button::new(
                                RichText::new(cas_txt)
                                    .size(11.5)
                                    .color(if self.sharpen_text { ACCENT_CYAN } else { TEXT_SUB }),
                            )
                            .fill(if self.sharpen_text { Color32::from_rgb(20, 44, 74) } else { BG_ELEVATED })
                            .stroke(Stroke::new(1.0_f32, if self.sharpen_text { ACCENT_CYAN } else { BORDER_SUBTLE }))
                            .rounding(Rounding::same(7.0));
                            if ui.add_sized([88.0, 24.0], cas_btn).clicked() {
                                self.sharpen_text = !self.sharpen_text;
                                self.persist_quality();
                                if let Some(ref v) = self.viewer {
                                    v.set_sharpen(self.sharpen_text);
                                }
                            }

                            let menu_lbl = if en { "Keys & Clipboard ▾" } else { "Phím tắt & Clipboard ▾" };
                            ui.menu_button(RichText::new(menu_lbl).size(11.5).color(TEXT_MAIN), |ui| {
                                if let Some(ref v) = self.viewer {
                                    if ui.button(if en { "Send Windows key (Start)" } else { "Gửi phím Windows (Start)" }).clicked() {
                                        v.send_special_action(ACTION_WIN_KEY);
                                        ui.close_menu();
                                    }
                                    if ui.button(if en { "Send Alt + Tab" } else { "Gửi Alt + Tab" }).clicked() {
                                        v.send_special_action(ACTION_ALT_TAB);
                                        ui.close_menu();
                                    }
                                    if ui.button("Task Manager (Ctrl+Shift+Esc)").clicked() {
                                        v.send_special_action(ACTION_TASK_MANAGER);
                                        ui.close_menu();
                                    }
                                    if ui.button(if en { "Show Desktop (Win + D)" } else { "Hiện Desktop (Win + D)" }).clicked() {
                                        v.send_special_action(ACTION_SHOW_DESKTOP);
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    if ui.button(if en { "Send Clipboard → Host PC" } else { "Gửi Clipboard máy này → Máy chính" }).clicked() {
                                        v.push_clipboard_to_host();
                                        ui.close_menu();
                                    }
                                    if ui.button(if en { "Get Clipboard ← Host PC" } else { "Lấy Clipboard Máy chính → Máy này" }).clicked() {
                                        v.pull_clipboard_from_host();
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    if ui.button(if en { "Refresh Frame (Keyframe)" } else { "Làm mới khung hình (Keyframe)" }).clicked() {
                                        v.request_keyframe();
                                        ui.close_menu();
                                    }
                                    if ui.button(if en { "Lock Host & Close" } else { "Khóa máy chính & Thoát" }).clicked() {
                                        v.send_special_action(ACTION_LOCK_HOST);
                                        should_close = true;
                                        ui.close_menu();
                                    }
                                }
                            });

                            let fs_txt = if en {
                                if self.is_fullscreen { "Exit Full (F11)" } else { "Fullscreen (F11)" }
                            } else if self.is_fullscreen {
                                "Thu nhỏ (F11)"
                            } else {
                                "Toàn màn hình (1:1)"
                            };
                            let fs_btn = egui::Button::new(RichText::new(fs_txt).size(11.5).color(TEXT_MAIN))
                                .fill(BG_ELEVATED)
                                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                .rounding(Rounding::same(7.0));
                            if ui.add_sized([124.0, 24.0], fs_btn).clicked() {
                                self.is_fullscreen = !self.is_fullscreen;
                                self.fullscreen_bar_open = false;
                                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let disc_txt = if en { "Disconnect" } else { "Ngắt kết nối" };
                            let disc = egui::Button::new(RichText::new(disc_txt).strong().size(11.5).color(Color32::WHITE))
                                .fill(ACCENT_RED)
                                .rounding(Rounding::same(7.0));
                            if ui.add_sized([94.0, 24.0], disc).clicked() {
                                should_close = true;
                            }
                        });
                    });
                });
        }

        let retry_lbl = self.tr("Thử kết nối lại", "Reconnect");
        let close_lbl = self.tr("Đóng cửa sổ", "Close window");

        egui::CentralPanel::default()
            .frame(Frame::none().fill(Color32::from_rgb(6, 9, 16)))
            .show(ctx, |ui| {
                if tel.state != ViewerState::Connected || self.remote_texture.is_none() {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(180.0);
                            if tel.state == ViewerState::Connecting {
                                ui.spinner();
                                ui.add_space(14.0);
                            }
                            let col = match tel.state {
                                ViewerState::Error | ViewerState::Disconnected => ACCENT_RED,
                                _ => TEXT_MAIN,
                            };
                            ui.label(RichText::new(&tel.status_message).size(15.5).strong().color(col));
                            if tel.state == ViewerState::Error || tel.state == ViewerState::Disconnected {
                                ui.add_space(18.0);
                                ui.horizontal(|ui| {
                                    ui.add_space((ui.available_width() - 320.0).max(0.0) * 0.5);
                                    let retry = egui::Button::new(RichText::new(retry_lbl).strong().color(Color32::WHITE))
                                        .fill(ACCENT_BLUE)
                                        .rounding(Rounding::same(9.0));
                                    if ui.add_sized([150.0, 36.0], retry).clicked() {
                                        should_retry = true;
                                    }
                                    ui.add_space(10.0);
                                    let close = egui::Button::new(RichText::new(close_lbl).color(TEXT_MAIN))
                                        .fill(BG_ELEVATED)
                                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                        .rounding(Rounding::same(9.0));
                                    if ui.add_sized([150.0, 36.0], close).clicked() {
                                        should_close = true;
                                    }
                                });
                            }
                        });
                    });
                    return;
                }

                let avail = ui.available_rect_before_wrap();
                let (fw, fh) = self.remote_size;
                let aspect = (fw as f32) / (fh.max(1) as f32);
                let avail_aspect = avail.width() / avail.height().max(1.0);
                let (dw, dh) = if avail_aspect > aspect {
                    (avail.height() * aspect, avail.height())
                } else {
                    (avail.width(), avail.width() / aspect)
                };
                let draw_rect = egui::Rect::from_center_size(avail.center(), Vec2::new(dw, dh));

                if let Some(ref tex) = self.remote_texture {
                    ui.painter().image(
                        tex.id(),
                        draw_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }

                let resp = ui.allocate_rect(draw_rect, Sense::click_and_drag());
                if resp.clicked() || resp.dragged() || (!ctx.memory(|m| m.any_popup_open()) && !resp.has_focus()) {
                    if !ctx.memory(|m| m.any_popup_open()) {
                        resp.request_focus();
                    }
                }
                if resp.has_focus() {
                    ctx.memory_mut(|m| {
                        m.set_focus_lock_filter(
                            resp.id,
                            EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                            },
                        );
                    });
                }
                self.forward_viewport_input(ctx, draw_rect, &resp);
            });

        if should_retry {
            self.reconnect(ctx);
        }
        if should_close {
            self.close_window(ctx);
        }

        if tel.state == ViewerState::Connecting {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(v) = self.viewer.take() {
            v.disconnect();
        }
    }
}

fn draw_brand_badge(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(size * 0.26), ACCENT_BLUE);
    p.rect_stroke(rect, Rounding::same(size * 0.26), Stroke::new(1.0_f32, ACCENT_CYAN));
    let s = size;
    let x0 = rect.left();
    let y0 = rect.top();
    let top_tri = vec![
        Pos2::new(x0 + s * 0.57, y0 + s * 0.16),
        Pos2::new(x0 + s * 0.28, y0 + s * 0.54),
        Pos2::new(x0 + s * 0.53, y0 + s * 0.54),
    ];
    let bot_tri = vec![
        Pos2::new(x0 + s * 0.43, y0 + s * 0.84),
        Pos2::new(x0 + s * 0.72, y0 + s * 0.46),
        Pos2::new(x0 + s * 0.47, y0 + s * 0.46),
    ];
    p.add(Shape::convex_polygon(top_tri, Color32::WHITE, Stroke::NONE));
    p.add(Shape::convex_polygon(bot_tri, Color32::WHITE, Stroke::NONE));
}

pub(crate) fn build_viewer_icon() -> egui::IconData {
    let w = 32usize;
    let h = 32usize;
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            let dx = (x as f32 - 15.5).abs();
            let dy = (y as f32 - 15.5).abs();
            let inside = dx <= 14.0 && dy <= 14.0 && !(dx > 11.0 && dy > 11.0 && (dx - 11.0).hypot(dy - 11.0) > 3.0);
            if !inside {
                continue;
            }
            let bolt = (y >= 5 && y <= 17 && x as i32 >= (18 - (y as i32 - 5) / 2) && x as i32 <= (22 - (y as i32 - 5) / 2))
                || (y >= 14 && y <= 17 && x >= 11 && x <= 21)
                || (y >= 15 && y <= 27 && x as i32 >= (16 - (y as i32 - 15) / 2) && x as i32 <= (20 - (y as i32 - 15) / 2));

            if bolt {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                let t = (x + y) as f32 / 62.0;
                rgba[idx] = (0.0 + t * 38.0) as u8;
                rgba[idx + 1] = (113.0 + t * 68.0) as u8;
                rgba[idx + 2] = (227.0 + t * 20.0) as u8;
                rgba[idx + 3] = 255;
            }
        }
    }
    egui::IconData {
        rgba,
        width: w as u32,
        height: h as u32,
    }
}

pub(crate) fn setup_vietnamese_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Ok(segoe) = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf") {
        fonts.font_data.insert("segoe_ui".to_owned(), FontData::from_owned(segoe));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_owned());
    }
    if let Ok(consola) = std::fs::read("C:\\Windows\\Fonts\\consola.ttf") {
        fonts.font_data.insert("consolas".to_owned(), FontData::from_owned(consola));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn apply_viewer_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_WINDOW;
    visuals.panel_fill = BG_WINDOW;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_CARD;
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 4.0),
        blur: 14.0,
        spread: 0.0,
        color: Color32::from_black_alpha(120),
    };
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.rounding = Rounding::same(8.0);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(33, 45, 74);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(33, 45, 74);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    visuals.widgets.hovered.rounding = Rounding::same(8.0);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.widgets.active.weak_bg_fill = ACCENT_BLUE;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.rounding = Rounding::same(8.0);
    visuals.widgets.open.bg_fill = Color32::from_rgb(30, 42, 68);
    visuals.widgets.open.weak_bg_fill = Color32::from_rgb(30, 42, 68);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    visuals.widgets.open.rounding = Rounding::same(8.0);
    visuals.selection.bg_fill = Color32::from_rgb(0, 74, 153);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}

fn egui_key_to_vk(key: Key) -> Option<(u16, bool)> {
    let v = match key {
        Key::ArrowDown => (0x28, true),
        Key::ArrowLeft => (0x25, true),
        Key::ArrowRight => (0x27, true),
        Key::ArrowUp => (0x26, true),
        Key::Escape => (0x1B, false),
        Key::Tab => (0x09, false),
        Key::Backspace => (0x08, false),
        Key::Enter => (0x0D, false),
        Key::Space => (0x20, false),
        Key::Insert => (0x2D, true),
        Key::Delete => (0x2E, true),
        Key::Home => (0x24, true),
        Key::End => (0x23, true),
        Key::PageUp => (0x21, true),
        Key::PageDown => (0x22, true),
        Key::Minus => (0xBD, false),
        Key::Plus | Key::Equals => (0xBB, false),
        Key::Comma => (0xBC, false),
        Key::Period => (0xBE, false),
        Key::Slash => (0xBF, false),
        Key::Backslash => (0xDC, false),
        Key::Semicolon => (0xBA, false),
        Key::Quote => (0xDE, false),
        Key::OpenBracket => (0xDB, false),
        Key::CloseBracket => (0xDD, false),
        Key::Backtick => (0xC0, false),
        Key::Num0 => (0x30, false),
        Key::Num1 => (0x31, false),
        Key::Num2 => (0x32, false),
        Key::Num3 => (0x33, false),
        Key::Num4 => (0x34, false),
        Key::Num5 => (0x35, false),
        Key::Num6 => (0x36, false),
        Key::Num7 => (0x37, false),
        Key::Num8 => (0x38, false),
        Key::Num9 => (0x39, false),
        Key::A => (0x41, false),
        Key::B => (0x42, false),
        Key::C => (0x43, false),
        Key::D => (0x44, false),
        Key::E => (0x45, false),
        Key::F => (0x46, false),
        Key::G => (0x47, false),
        Key::H => (0x48, false),
        Key::I => (0x49, false),
        Key::J => (0x4A, false),
        Key::K => (0x4B, false),
        Key::L => (0x4C, false),
        Key::M => (0x4D, false),
        Key::N => (0x4E, false),
        Key::O => (0x4F, false),
        Key::P => (0x50, false),
        Key::Q => (0x51, false),
        Key::R => (0x52, false),
        Key::S => (0x53, false),
        Key::T => (0x54, false),
        Key::U => (0x55, false),
        Key::V => (0x56, false),
        Key::W => (0x57, false),
        Key::X => (0x58, false),
        Key::Y => (0x59, false),
        Key::Z => (0x5A, false),
        Key::F1 => (0x70, false),
        Key::F2 => (0x71, false),
        Key::F3 => (0x72, false),
        Key::F4 => (0x73, false),
        Key::F5 => (0x74, false),
        Key::F6 => (0x75, false),
        Key::F7 => (0x76, false),
        Key::F8 => (0x77, false),
        Key::F9 => (0x78, false),
        Key::F10 => (0x79, false),
        Key::F12 => (0x7B, false),
        _ => return None,
    };
    Some(v)
}
