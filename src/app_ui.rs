use crate::remote::crypto::random_pass6;
use crate::remote::input::{get_clipboard_text, set_clipboard_text};
use crate::remote::parse_smart_credentials;
use crate::remote::protocol::{format_id9, normalize_id9};
use crate::remote::viewer_win::{
    build_viewer_icon, enable_per_monitor_dpi_awareness, setup_vietnamese_fonts,
    ViewerLaunchPayload,
};
use crate::{
    add_paths, clear_done_uploads, data_dir, lan_ip, new_share_link, open_recv_target,
    spawn_remote_viewer, tunnel_stop, tunnel_start, Tun, S,
};
use eframe::egui::{
    self, Align, Color32, ColorImage, Frame, Key, Layout, Pos2, Rect, RichText, Rounding, Sense,
    Stroke, TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Vec2,
};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const BG_WHITE: Color32 = Color32::WHITE;
const BG_SOFT: Color32 = Color32::from_rgb(245, 245, 247);
const BG_SEG: Color32 = Color32::from_rgb(232, 232, 237);
const BG_HOVER: Color32 = Color32::from_rgb(235, 235, 240);
const BORDER_LINE: Color32 = Color32::from_rgb(230, 230, 236);
const BORDER_INPUT: Color32 = Color32::from_rgb(212, 212, 218);

const TEXT_MAIN: Color32 = Color32::from_rgb(29, 29, 31);
const TEXT_MUTED: Color32 = Color32::from_rgb(122, 122, 128);

const ACCENT_BLUE: Color32 = Color32::from_rgb(0, 113, 227);
const ACCENT_BLUE_SOFT: Color32 = Color32::from_rgb(236, 244, 255);
const STATUS_OK: Color32 = Color32::from_rgb(31, 157, 85);
const STATUS_OK_BG: Color32 = Color32::from_rgb(241, 251, 245);
const STATUS_OK_BORDER: Color32 = Color32::from_rgb(183, 228, 199);
const STATUS_BAD: Color32 = Color32::from_rgb(215, 0, 21);

const QR_TEX_OPTS: TextureOptions = TextureOptions {
    magnification: TextureFilter::Nearest,
    minification: TextureFilter::Nearest,
    wrap_mode: TextureWrapMode::ClampToEdge,
    mipmap_mode: None,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Send,
    Receive,
    Remote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShareMode {
    Lan,
    Net,
}

pub fn run_main_window(st: S) {
    enable_per_monitor_dpi_awareness();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("QR Share")
            .with_inner_size([920.0, 600.0])
            .with_min_inner_size([780.0, 520.0])
            .with_icon(build_viewer_icon()),
        ..Default::default()
    };

    let res = eframe::run_native(
        "QR Share",
        options,
        Box::new(move |cc| Ok(Box::new(QrShareApp::new(cc, st)))),
    );

    if let Err(e) = res {
        crate::remote::viewer_win::show_error_box(
            "QR Share — Lỗi đồ họa",
            &format!("Không thể tạo cửa sổ QR Share:\r\n\r\n{}", e),
        );
    }
}

struct QrShareApp {
    st: S,
    tab: Tab,
    mode: ShareMode,
    en: bool,

    // Cached QR bitmap texture
    qr_text_cached: String,
    qr_tex: Option<TextureHandle>,

    // Cached LAN IP (refreshed every 2s so we don't probe sockets every paint frame)
    cached_lan_ip: Option<String>,
    last_lan_probe: Instant,

    // Upload completion toast tracking
    known_done_ups: HashSet<String>,
    toast: Option<(String, Instant)>,

    // Remote Desktop viewer form
    partner_id_input: String,
    partner_pass_input: String,
    show_partner_pass: bool,
    preset_idx: u8,
    last_synced_preset: u8,
    focus_pass_next: bool,

    // Modals
    show_settings: bool,
    s_use_fixed: bool,
    s_fixed_pass: String,
    s_auto_host: bool,
    s_sharpen: bool,
    s_server_url: String,
    s_udp_port: String,
    show_logs: bool,
}

impl QrShareApp {
    fn new(cc: &eframe::CreationContext<'_>, st: S) -> Self {
        setup_vietnamese_fonts(&cc.egui_ctx);
        apply_apple_light_theme(&cc.egui_ctx);

        let saved_lang = fs::read_to_string(data_dir().join("lang.txt"))
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "vi".to_string());
        let en = saved_lang == "en";

        let preset_idx = {
            let mut s = st.lock().unwrap();
            s.lang = if en { "en".into() } else { "vi".into() };
            s.remote.cfg.default_preset
        };

        Self {
            st,
            // `QRShare.exe --tab remote` opens straight on the Remote tab (shortcuts, support, testing).
            tab: if std::env::args().any(|a| a == "remote") { Tab::Remote } else { Tab::Send },
            mode: ShareMode::Lan,
            en,
            qr_text_cached: String::new(),
            qr_tex: None,
            cached_lan_ip: lan_ip(),
            last_lan_probe: Instant::now(),
            known_done_ups: HashSet::new(),
            toast: None,
            partner_id_input: String::new(),
            partner_pass_input: String::new(),
            show_partner_pass: false,
            preset_idx,
            last_synced_preset: preset_idx,
            focus_pass_next: false,
            show_settings: false,
            s_use_fixed: false,
            s_fixed_pass: String::new(),
            s_auto_host: false,
            s_sharpen: true,
            s_server_url: String::new(),
            s_udp_port: "0".to_string(),
            show_logs: false,
        }
    }

    fn tr(&self, vi: &'static str, en: &'static str) -> &'static str {
        if self.en { en } else { vi }
    }

    fn set_lang(&mut self, en: bool) {
        self.en = en;
        let code = if en { "en" } else { "vi" };
        let _ = fs::write(data_dir().join("lang.txt"), code);
        self.st.lock().unwrap().lang = code.to_string();
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn ensure_qr_texture(&mut self, ctx: &egui::Context, text: &str) {
        if self.qr_text_cached == text && self.qr_tex.is_some() {
            return;
        }
        self.qr_text_cached = text.to_string();
        if text.is_empty() {
            self.qr_tex = None;
            return;
        }
        if let Ok(code) = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M) {
            let w = code.width();
            let q = 2usize; // clean quiet zone
            let size = w + q * 2;
            let mut pixels = vec![Color32::WHITE; size * size];
            let colors = code.to_colors();
            for y in 0..w {
                for x in 0..w {
                    if colors[y * w + x] == qrcode::Color::Dark {
                        pixels[(y + q) * size + (x + q)] = TEXT_MAIN;
                    }
                }
            }
            let img = ColorImage {
                size: [size, size],
                pixels,
            };
            self.qr_tex = Some(ctx.load_texture("qr_code", img, QR_TEX_OPTS));
        } else {
            self.qr_tex = None;
        }
    }

    fn spawn_picker(&self, ctx: &egui::Context, kind: &'static str) {
        let st = self.st.clone();
        let en = self.en;
        let ctx_c = ctx.clone();
        std::thread::spawn(move || {
            let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
            match kind {
                "files" => {
                    if let Some(v) = rfd::FileDialog::new()
                        .set_title(tr("Chọn file để gửi", "Choose files to send"))
                        .pick_files()
                    {
                        add_paths(&st, v);
                    }
                }
                "dir" => {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title(tr("Chọn thư mục để gửi", "Choose a folder to send"))
                        .pick_folder()
                    {
                        add_paths(&st, vec![p]);
                    }
                }
                "recv" => {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title(tr("Chọn nơi lưu file nhận", "Choose where to save received files"))
                        .pick_folder()
                    {
                        let _ = fs::write(data_dir().join("recv.txt"), p.to_string_lossy().as_bytes());
                        st.lock().unwrap().recv_dir = p;
                    }
                }
                _ => {}
            }
            ctx_c.request_repaint();
        });
    }

    fn trigger_remote_connect(&mut self) {
        let id9 = normalize_id9(&self.partner_id_input);
        let password = self.partner_pass_input.trim().to_string();
        if id9.len() != 9 || password.is_empty() {
            self.show_toast(self.tr(
                "Nhập đủ ID 9 số và Mật khẩu đối tác",
                "Enter a 9-digit Partner ID and Password",
            ));
            return;
        }
        let payload = {
            let mut s = self.st.lock().unwrap();
            if self.preset_idx != s.remote.cfg.default_preset {
                s.remote.cfg.default_preset = self.preset_idx;
                s.remote.save_cfg();
                self.last_synced_preset = self.preset_idx;
            }
            ViewerLaunchPayload {
                id9,
                password,
                custom_server_url: s.remote.cfg.custom_server_url.clone(),
                preset: self.preset_idx,
                sharpen_text: s.remote.cfg.sharpen_text,
                lang: if self.en { "en".into() } else { "vi".into() },
            }
        };
        match spawn_remote_viewer(payload) {
            Ok(()) => self.show_toast(self.tr("Đang mở cửa sổ điều khiển...", "Opening remote viewer...")),
            Err(e) => self.show_toast(format!("{}: {}", self.tr("Lỗi", "Error"), e)),
        }
    }

    fn apply_smart_paste(&mut self, raw: &str) -> bool {
        let (id_opt, pass_opt) = parse_smart_credentials(raw);
        if id_opt.is_none() && pass_opt.is_none() {
            return false;
        }
        if let Some(id) = id_opt {
            self.partner_id_input = format_id9(&id);
        }
        if let Some(pw) = pass_opt {
            self.partner_pass_input = pw;
        }
        self.show_toast(self.tr("Đã tự điền từ clipboard", "Filled from clipboard"));
        true
    }

    fn open_settings_modal(&mut self) {
        let s = self.st.lock().unwrap();
        let fixed = s.remote.cfg.fixed_password.clone().unwrap_or_default();
        self.s_use_fixed = !fixed.trim().is_empty();
        self.s_fixed_pass = fixed;
        self.s_auto_host = s.remote.cfg.auto_host;
        self.s_sharpen = s.remote.cfg.sharpen_text;
        self.s_server_url = s.remote.cfg.custom_server_url.clone();
        self.s_udp_port = s.remote.cfg.host_udp_port.to_string();
        self.show_settings = true;
    }
}

fn preset_label_lang(idx: u8, en: bool) -> &'static str {
    if en {
        match idx {
            1 => "720p • 30 FPS (Fast / 4G)",
            2 => "1080p • 60 FPS (Smooth)",
            3 => "2K • 30 FPS (Large screen)",
            4 => "4K Native • 30 FPS",
            _ => "1080p • 30 FPS (Sharp)",
        }
    } else {
        match idx {
            1 => "720p • 30 FPS (Tốc độ cao / 4G)",
            2 => "1080p • 60 FPS (Siêu mượt)",
            3 => "2K • 30 FPS (Màn lớn)",
            4 => "4K Gốc • 30 FPS (Nguyên bản)",
            _ => "1080p • 30 FPS (Siêu nét)",
        }
    }
}

struct UiSnapshot {
    token: String,
    port: u16,
    clients: usize,
    items: Vec<(u32, String, u64, bool)>,
    recv_dir: String,
    ups: Vec<(String, String, u64, u64, bool)>,
    tun_state: u8, // 0=off, 1=dl, 2=starting, 3=on, 4=err
    tun_url: String,
    tun_err: String,
    // Remote
    rem_id9_fmt: String,
    rem_pass: String,
    rem_has_fixed: bool,
    rem_host_on: bool,
    rem_connected: bool,
    rem_viewer: String,
    rem_link: String,
    rem_encoder: String,
    rem_fps: u32,
    rem_kbps: u32,
    rem_logs: Vec<String>,
    rem_recent: Vec<(String, String, String)>,
    rem_default_preset: u8,
}

impl QrShareApp {
    fn snapshot(&self) -> UiSnapshot {
        let mut s = self.st.lock().unwrap();
        s.remote.sync_from_disk_if_newer();
        s.clients.retain(|_, t| t.elapsed() < Duration::from_secs(10));
        let (tun_state, tun_url, tun_err) = match &s.tun {
            Tun::Off => (0, String::new(), String::new()),
            Tun::Downloading => (1, String::new(), String::new()),
            Tun::Starting => (2, String::new(), String::new()),
            Tun::On(u) => (3, u.clone(), String::new()),
            Tun::Err(m) => (4, String::new(), m.clone()),
        };
        let items = s
            .items
            .iter()
            .map(|i| (i.id, i.name.clone(), i.size, i.dir))
            .collect();
        let ups = s
            .ups_order
            .iter()
            .rev()
            .filter_map(|k| {
                s.ups.get(k).map(|u| {
                    let nm = u
                        .fin
                        .as_ref()
                        .and_then(|f| f.file_name())
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| u.name.clone());
                    (k.clone(), nm, u.total, u.got, u.done)
                })
            })
            .collect();
        let host_on = s.remote.host.is_some();
        let hsnap = s
            .remote
            .host
            .as_ref()
            .map(|h| h.snapshot())
            .unwrap_or_default();
        let recent = s
            .remote
            .cfg
            .recent_peers
            .iter()
            .map(|p| (p.id9.clone(), format_id9(&p.id9), p.label.clone()))
            .collect();
        let has_fixed = s
            .remote
            .cfg
            .fixed_password
            .as_ref()
            .map(|x| !x.trim().is_empty())
            .unwrap_or(false);

        UiSnapshot {
            token: s.token.clone(),
            port: s.port,
            clients: s.clients.len(),
            items,
            recv_dir: s.recv_dir.display().to_string(),
            ups,
            tun_state,
            tun_url,
            tun_err,
            rem_id9_fmt: format_id9(&s.remote.cfg.my_id9),
            rem_pass: s.remote.password.clone(),
            rem_has_fixed: has_fixed,
            rem_host_on: host_on,
            rem_connected: host_on && hsnap.connected,
            rem_viewer: hsnap.viewer_name,
            rem_link: hsnap.link_label,
            rem_encoder: hsnap.encoder_name,
            rem_fps: hsnap.fps,
            rem_kbps: hsnap.kbps,
            rem_logs: hsnap.logs,
            rem_recent: recent,
            rem_default_preset: s.remote.cfg.default_preset,
        }
    }
}

impl eframe::App for QrShareApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Refresh LAN IP periodically (every 2.5s)
        if self.last_lan_probe.elapsed() >= Duration::from_millis(2500) {
            self.cached_lan_ip = lan_ip();
            self.last_lan_probe = Instant::now();
        }

        // Handle OS drag & drop files/folders anywhere on the window
        let hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            add_paths(&self.st, dropped);
            self.tab = Tab::Send;
        }

        let snap = self.snapshot();

        // Sync preset if changed inside a child viewer window
        if snap.rem_default_preset != self.last_synced_preset {
            self.last_synced_preset = snap.rem_default_preset;
            self.preset_idx = snap.rem_default_preset;
        }

        // Toast notification on newly finished uploads
        for (id, name, _, _, done) in &snap.ups {
            if *done && self.known_done_ups.insert(id.clone()) {
                let prefix = self.tr("Đã nhận: ", "Received: ");
                self.show_toast(format!("{}{}", prefix, name));
            }
        }

        // Expire toast after 2s
        if let Some((_, at)) = &self.toast {
            if at.elapsed() >= Duration::from_secs(2) {
                self.toast = None;
            }
        }

        let active_ups = snap.ups.iter().filter(|u| !u.4).count();

        // ================= TOP BAR =================
        egui::TopBottomPanel::top("top_bar")
            .frame(
                Frame::none()
                    .fill(BG_SOFT)
                    .inner_margin(egui::Margin::symmetric(18.0, 10.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_LINE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    draw_qr_logo_badge(ui, 24.0);
                    ui.add_space(4.0);
                    ui.label(RichText::new("QR Share").size(15.0).strong().color(TEXT_MAIN));
                    Frame::none()
                        .fill(ACCENT_BLUE_SOFT)
                        .rounding(Rounding::same(6.0))
                        .inner_margin(egui::Margin::symmetric(6.0, 1.5))
                        .show(ui, |ui| {
                            ui.label(RichText::new("2.0").size(10.5).strong().color(ACCENT_BLUE));
                        });

                    ui.add_space(10.0);

                    // Segmented navigation tabs
                    Frame::none()
                        .fill(BG_SEG)
                        .rounding(Rounding::same(9.0))
                        .inner_margin(egui::Margin::same(3.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                if seg_tab_btn(ui, self.tr("Gửi đi", "Send"), self.tab == Tab::Send, None) {
                                    self.tab = Tab::Send;
                                }
                                let recv_lbl = if active_ups > 0 {
                                    format!("{} ({})", self.tr("Nhận về", "Receive"), active_ups)
                                } else {
                                    self.tr("Nhận về", "Receive").to_string()
                                };
                                if seg_tab_btn(ui, &recv_lbl, self.tab == Tab::Receive, None) {
                                    self.tab = Tab::Receive;
                                }
                                let rem_dot = if snap.rem_connected {
                                    Some(STATUS_OK)
                                } else if snap.rem_host_on {
                                    Some(ACCENT_BLUE)
                                } else {
                                    None
                                };
                                if seg_tab_btn(ui, self.tr("Điều khiển", "Remote"), self.tab == Tab::Remote, rem_dot) {
                                    self.tab = Tab::Remote;
                                    let mut s = self.st.lock().unwrap();
                                    if !s.remote.manually_stopped {
                                        s.remote.ensure_host_started();
                                    }
                                }
                            });
                        });

                    // Right side: Language switcher + Client count
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Frame::none()
                            .fill(BG_SEG)
                            .rounding(Rounding::same(8.0))
                            .inner_margin(egui::Margin::same(2.5))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    if seg_small_btn(ui, "EN", self.en) {
                                        self.set_lang(true);
                                    }
                                    if seg_small_btn(ui, "VI", !self.en) {
                                        self.set_lang(false);
                                    }
                                });
                            });

                        ui.add_space(10.0);

                        let cli_txt = if self.en {
                            match snap.clients {
                                0 => "No device connected".to_string(),
                                1 => "1 device connected".to_string(),
                                n => format!("{} devices connected", n),
                            }
                        } else if snap.clients == 0 {
                            "Chưa có máy nào kết nối".to_string()
                        } else {
                            format!("{} máy đang kết nối", snap.clients)
                        };
                        ui.label(RichText::new(cli_txt).size(12.0).color(TEXT_MUTED));
                        let (dr, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                        ui.painter().circle_filled(
                            dr.center(),
                            3.5,
                            if snap.clients > 0 { STATUS_OK } else { Color32::from_rgb(199, 199, 204) },
                        );
                    });
                });
            });

        // ================= MAIN CONTENT =================
        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG_WHITE).inner_margin(egui::Margin::symmetric(20.0, 18.0)))
            .show(ctx, |ui| {
                if self.tab == Tab::Remote {
                    self.render_remote_tab(ui, &snap);
                } else {
                    self.render_file_tabs(ui, ctx, &snap, hovering_files);
                }
            });

        // ================= MODALS =================
        if self.show_settings {
            self.render_settings_modal(ctx);
        }
        if self.show_logs {
            self.render_logs_modal(ctx, &snap.rem_logs);
        }

        // ================= TOAST OVERLAY =================
        if let Some((ref msg, _)) = self.toast {
            egui::Area::new(egui::Id::new("toast_overlay"))
                .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -18.0])
                .interactable(false)
                .show(ctx, |ui| {
                    Frame::none()
                        .fill(TEXT_MAIN)
                        .rounding(Rounding::same(99.0))
                        .inner_margin(egui::Margin::symmetric(16.0, 7.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).size(12.5).color(Color32::WHITE));
                        });
                });
        }

        // Gentle background refresh so uploads, client count, tunnel status, and host stats stay live
        ctx.request_repaint_after(Duration::from_millis(450));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        tunnel_stop(&self.st);
        self.st.lock().unwrap().remote.stop_host();
    }
}

impl QrShareApp {
    fn render_file_tabs(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &UiSnapshot,
        hovering_files: bool,
    ) {
        let lan_url = self
            .cached_lan_ip
            .as_ref()
            .map(|ip| format!("http://{}:{}/{}/", ip, snap.port, snap.token));
        let net_url = if snap.tun_state == 3 && !snap.tun_url.is_empty() {
            Some(format!("{}/{}/", snap.tun_url, snap.token))
        } else {
            None
        };
        let cur_url = match self.mode {
            ShareMode::Lan => lan_url.clone().unwrap_or_default(),
            ShareMode::Net => net_url.clone().unwrap_or_default(),
        };
        self.ensure_qr_texture(ctx, &cur_url);

        let avail = ui.available_size();
        let left_w = 248.0;
        let gap = 22.0;
        let right_w = (avail.x - left_w - gap).max(320.0);

        ui.horizontal_top(|ui| {
            // ---------- LEFT QR COLUMN ----------
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, avail.y),
                Layout::top_down(Align::Center),
                |ui| {
                    let qr_size = 240.0;
                    let has_qr = !cur_url.is_empty() && self.qr_tex.is_some();
                    Frame::none()
                        .fill(if has_qr { BG_WHITE } else { BG_SOFT })
                        .stroke(Stroke::new(1.0_f32, if has_qr { BORDER_LINE } else { Color32::TRANSPARENT }))
                        .rounding(Rounding::same(14.0))
                        .inner_margin(egui::Margin::same(10.0))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                Vec2::splat(qr_size - 20.0),
                                Layout::centered_and_justified(egui::Direction::TopDown),
                                |ui| {
                                    if has_qr {
                                        if let Some(ref tex) = self.qr_tex {
                                            ui.image((tex.id(), Vec2::splat(qr_size - 20.0)));
                                        }
                                    } else if self.mode == ShareMode::Lan {
                                        ui.vertical_centered(|ui| {
                                            ui.add_space(64.0);
                                            ui.label(
                                                RichText::new(self.tr(
                                                    "Máy chưa kết nối Wi-Fi / mạng LAN.",
                                                    "This computer is not on Wi-Fi / LAN.",
                                                ))
                                                .size(12.5)
                                                .color(TEXT_MUTED),
                                            );
                                            ui.add_space(10.0);
                                            if pill_btn(ui, self.tr("Chuyển sang Ngoài mạng", "Switch to Anywhere"), true, 180.0, 32.0) {
                                                self.mode = ShareMode::Net;
                                                tunnel_start(&self.st);
                                            }
                                        });
                                    } else {
                                        match snap.tun_state {
                                            1 => {
                                                ui.vertical_centered(|ui| {
                                                    ui.add_space(76.0);
                                                    ui.spinner();
                                                    ui.add_space(10.0);
                                                    ui.label(
                                                        RichText::new(self.tr(
                                                            "Đang tải bộ kết nối\n(chỉ lần đầu, ~30MB)...",
                                                            "Downloading connector\n(first time only, ~30MB)...",
                                                        ))
                                                        .size(12.5)
                                                        .color(TEXT_MUTED),
                                                    );
                                                });
                                            }
                                            2 => {
                                                ui.vertical_centered(|ui| {
                                                    ui.add_space(80.0);
                                                    ui.spinner();
                                                    ui.add_space(10.0);
                                                    ui.label(
                                                        RichText::new(self.tr(
                                                            "Đang tạo link ngoài mạng...",
                                                            "Creating your public link...",
                                                        ))
                                                        .size(12.5)
                                                        .color(TEXT_MUTED),
                                                    );
                                                });
                                            }
                                            4 => {
                                                let err_msg = match snap.tun_err.as_str() {
                                                    "dl_fail" => self.tr(
                                                        "Không tải được bộ kết nối Cloudflare. Kiểm tra mạng rồi thử lại.",
                                                        "Could not download Cloudflare connector. Check internet and retry.",
                                                    ),
                                                    "save_fail" => self.tr("Không lưu được bộ kết nối.", "Could not save connector."),
                                                    "run_fail" => self.tr("Không chạy được bộ kết nối.", "Could not start connector."),
                                                    _ => self.tr(
                                                        "Không giữ được link ngoài mạng. Kiểm tra mạng rồi thử lại.",
                                                        "Public link dropped. Check internet and retry.",
                                                    ),
                                                };
                                                ui.vertical_centered(|ui| {
                                                    ui.add_space(56.0);
                                                    ui.label(RichText::new(err_msg).size(12.5).color(TEXT_MUTED));
                                                    ui.add_space(12.0);
                                                    if pill_btn(ui, self.tr("Thử lại", "Retry"), true, 120.0, 32.0) {
                                                        tunnel_start(&self.st);
                                                    }
                                                });
                                            }
                                            _ => {
                                                ui.vertical_centered(|ui| {
                                                    ui.add_space(86.0);
                                                    if pill_btn(ui, self.tr("Bật link ngoài mạng", "Turn on public link"), true, 170.0, 34.0) {
                                                        tunnel_start(&self.st);
                                                    }
                                                });
                                            }
                                        }
                                    }
                                },
                            );
                        });

                    ui.add_space(10.0);

                    // LAN / Anywhere switcher
                    Frame::none()
                        .fill(BG_SOFT)
                        .rounding(Rounding::same(9.0))
                        .inner_margin(egui::Margin::same(3.0))
                        .show(ui, |ui| {
                            ui.set_width(qr_size - 6.0);
                            ui.columns(2, |cols| {
                                if seg_mode_btn(&mut cols[0], self.tr("Cùng Wi-Fi", "Same Wi-Fi"), self.mode == ShareMode::Lan) {
                                    self.mode = ShareMode::Lan;
                                }
                                if seg_mode_btn(&mut cols[1], self.tr("Ngoài mạng", "Anywhere"), self.mode == ShareMode::Net) {
                                    self.mode = ShareMode::Net;
                                    if snap.tun_state == 0 || snap.tun_state == 4 {
                                        tunnel_start(&self.st);
                                    }
                                }
                            });
                        });

                    ui.add_space(8.0);

                    // URL readout
                    ui.allocate_ui(Vec2::new(qr_size, 32.0), |ui| {
                        ui.centered_and_justified(|ui| {
                            let url_lbl = egui::Label::new(
                                RichText::new(if cur_url.is_empty() { " " } else { &cur_url })
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            )
                            .wrap();
                            ui.add(url_lbl);
                        });
                    });

                    ui.add_space(6.0);

                    // Copy link + New link buttons
                    ui.allocate_ui(Vec2::new(qr_size, 34.0), |ui| {
                        ui.columns(2, |cols| {
                            let can_copy = !cur_url.is_empty();
                            cols[0].add_enabled_ui(can_copy, |ui| {
                                if pill_btn(ui, self.tr("Copy link", "Copy link"), true, ui.available_width() - 3.0, 32.0) {
                                    set_clipboard_text(&cur_url);
                                    self.show_toast(self.tr("Đã copy link", "Link copied"));
                                }
                            });
                            let c1_w = cols[1].available_width();
                            if pill_btn(&mut cols[1], self.tr("Đổi link", "New link"), false, c1_w, 32.0) {
                                new_share_link(&self.st);
                                self.show_toast(self.tr(
                                    "Đã đổi link. Link cũ không dùng được nữa.",
                                    "New link created. Old link revoked.",
                                ));
                            }
                        });
                    });

                    ui.add_space(10.0);

                    let hint = if self.mode == ShareMode::Lan {
                        self.tr(
                            "Quét mã bằng camera điện thoại. Trên điện thoại có thể tải file về và gửi file lên máy này.",
                            "Scan with your phone camera. On the phone you can download files and send files to this computer.",
                        )
                    } else {
                        self.tr(
                            "Điện thoại dùng 4G hoặc ở nơi khác vẫn quét được. Chậm hơn cùng Wi-Fi.",
                            "Works even if the phone is on 4G or somewhere else. Slower than same Wi-Fi.",
                        )
                    };
                    ui.allocate_ui(Vec2::new(qr_size, 60.0), |ui| {
                        ui.add(egui::Label::new(RichText::new(hint).size(11.5).color(TEXT_MUTED)).wrap());
                    });
                },
            );

            ui.add_space(gap);

            // ---------- RIGHT FILE LIST COLUMN ----------
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, avail.y),
                Layout::top_down(Align::Min),
                |ui| {
                    if self.tab == Tab::Send {
                        self.render_send_pane(ui, ctx, snap, hovering_files, right_w);
                    } else {
                        self.render_recv_pane(ui, ctx, snap, right_w);
                    }
                },
            );
        });
    }

    fn render_send_pane(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &UiSnapshot,
        hovering_files: bool,
        width: f32,
    ) {
        // Clickable dropzone with dashed border
        let drop_h = 84.0;
        let (drop_rect, drop_resp) = ui.allocate_exact_size(Vec2::new(width, drop_h), Sense::click());
        let hl = hovering_files || drop_resp.hovered();
        let bg = if hl { ACCENT_BLUE_SOFT } else { BG_WHITE };
        let stroke_col = if hl { ACCENT_BLUE } else { Color32::from_rgb(199, 199, 204) };
        ui.painter().rect_filled(drop_rect, Rounding::same(12.0), bg);
        draw_dashed_rect(ui.painter(), drop_rect, 12.0, Stroke::new(1.5_f32, stroke_col));

        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(drop_rect), |ui| {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(20.0);
                    ui.label(
                        RichText::new(self.tr("Thả file hoặc thư mục vào đây", "Drop files or folders here"))
                            .size(14.5)
                            .strong()
                            .color(if hl { ACCENT_BLUE } else { TEXT_MAIN }),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(self.tr("hoặc bấm để chọn file", "or click to choose files"))
                            .size(12.5)
                            .color(if hl { ACCENT_BLUE } else { TEXT_MUTED }),
                    );
                });
            });
        });
        if drop_resp.clicked() {
            self.spawn_picker(ctx, "files");
        }

        ui.add_space(10.0);

        // Action bar
        ui.horizontal(|ui| {
            if pill_btn(ui, self.tr("+ Chọn thư mục", "+ Choose folder"), false, 130.0, 30.0) {
                self.spawn_picker(ctx, "dir");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pill_btn(ui, self.tr("Xoá hết", "Clear all"), false, 84.0, 30.0) {
                    self.st.lock().unwrap().items.clear();
                }
            });
        });

        ui.add_space(8.0);

        // File list
        egui::ScrollArea::vertical()
            .id_salt("send_items_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if snap.items.is_empty() {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(self.tr(
                                "Chưa có file nào. Thêm file để điện thoại tải về.",
                                "No files yet. Add files for your phone to download.",
                            ))
                            .size(13.0)
                            .color(TEXT_MUTED),
                        );
                    });
                    return;
                }
                let mut remove_id = None;
                for (id, name, size, is_dir) in &snap.items {
                    let sub = if *is_dir {
                        let sz = if *size > 0 {
                            fmt_size(*size, self.en)
                        } else {
                            self.tr("Đang tính...", "Counting...").to_string()
                        };
                        format!("{} · {}", sz, self.tr("thư mục, tải về dạng .zip", "folder, downloads as .zip"))
                    } else {
                        fmt_size(*size, self.en)
                    };
                    Frame::none()
                        .fill(BG_SOFT)
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::symmetric(12.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                draw_ext_badge(ui, &file_ext(name, *is_dir));
                                ui.add_space(4.0);
                                let text_w = (ui.available_width() - 42.0).max(80.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(text_w, 34.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.add(egui::Label::new(RichText::new(name).size(13.5).color(TEXT_MAIN)).truncate());
                                        ui.add(egui::Label::new(RichText::new(sub).size(11.5).color(TEXT_MUTED)).truncate());
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let xbtn = egui::Button::new(RichText::new("×").size(15.0).color(TEXT_MUTED))
                                        .fill(Color32::TRANSPARENT)
                                        .rounding(Rounding::same(6.0));
                                    if ui.add_sized([28.0, 28.0], xbtn).clicked() {
                                        remove_id = Some(*id);
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }
                if let Some(id) = remove_id {
                    self.st.lock().unwrap().items.retain(|i| i.id != id);
                }
            });
    }

    fn render_recv_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, snap: &UiSnapshot, width: f32) {
        // Save folder header
        Frame::none()
            .fill(BG_SOFT)
            .rounding(Rounding::same(10.0))
            .inner_margin(egui::Margin::symmetric(12.0, 9.0))
            .show(ui, |ui| {
                ui.set_width(width - 24.0);
                ui.horizontal(|ui| {
                    let path_w = (ui.available_width() - 210.0).max(100.0);
                    ui.allocate_ui(Vec2::new(path_w, 26.0), |ui| {
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&snap.recv_dir).size(12.0).color(TEXT_MAIN)).truncate())
                                .on_hover_text(&snap.recv_dir);
                        });
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if white_btn(ui, self.tr("Đổi nơi lưu", "Change"), 92.0, 28.0) {
                            self.spawn_picker(ctx, "recv");
                        }
                        if white_btn(ui, self.tr("Mở thư mục", "Open folder"), 96.0, 28.0) {
                            open_recv_target(&self.st, None);
                        }
                    });
                });
            });

        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pill_btn(ui, self.tr("Xoá danh sách", "Clear list"), false, 108.0, 28.0) {
                    clear_done_uploads(&self.st);
                }
            });
        });

        ui.add_space(6.0);

        egui::ScrollArea::vertical()
            .id_salt("recv_ups_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if snap.ups.is_empty() {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(self.tr(
                                "Chưa nhận file nào.\nTrên điện thoại bấm “Gửi file lên máy tính”.",
                                "Nothing received yet.\nOn the phone, tap “Send files to computer”.",
                            ))
                            .size(13.0)
                            .color(TEXT_MUTED),
                        );
                    });
                    return;
                }
                for (id, name, total, got, done) in &snap.ups {
                    let sub = if *done {
                        format!("{} · {}", fmt_size(*total, self.en), self.tr("đã nhận", "received"))
                    } else {
                        format!("{} / {}", fmt_size(*got, self.en), fmt_size(*total, self.en))
                    };
                    Frame::none()
                        .fill(BG_SOFT)
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::symmetric(12.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                draw_ext_badge(ui, &file_ext(name, false));
                                ui.add_space(4.0);
                                let text_w = (ui.available_width() - 68.0).max(80.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(text_w, if *done { 34.0 } else { 42.0 }),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.add(egui::Label::new(RichText::new(name).size(13.5).color(TEXT_MAIN)).truncate());
                                        ui.add(egui::Label::new(RichText::new(sub).size(11.5).color(TEXT_MUTED)).truncate());
                                        if !*done {
                                            ui.add_space(4.0);
                                            let frac = if *total > 0 { (*got as f32 / *total as f32).clamp(0.0, 1.0) } else { 0.0 };
                                            let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(text_w - 8.0, 4.0), Sense::hover());
                                            ui.painter().rect_filled(bar_rect, Rounding::same(2.0), Color32::from_rgb(229, 229, 234));
                                            let fill = Rect::from_min_size(bar_rect.min, Vec2::new(bar_rect.width() * frac, bar_rect.height()));
                                            ui.painter().rect_filled(fill, Rounding::same(2.0), ACCENT_BLUE);
                                        }
                                    },
                                );
                                if *done {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if white_btn(ui, self.tr("Mở", "Open"), 52.0, 28.0) {
                                            open_recv_target(&self.st, Some(id));
                                        }
                                    });
                                }
                            });
                        });
                    ui.add_space(6.0);
                }
            });
    }

    fn render_remote_tab(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let avail = ui.available_size();
        let gap = 16.0;
        let col_w = ((avail.x - gap) * 0.5).max(320.0);

        ui.horizontal_top(|ui| {
            // ================= LEFT CARD: HOST =================
            ui.vertical(|ui| {
            Frame::none()
                .fill(BG_SOFT)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .rounding(Rounding::same(14.0))
                .inner_margin(egui::Margin::same(18.0))
                .show(ui, |ui| {
                    ui.set_min_size(Vec2::new(col_w - 36.0, avail.y - 36.0));
                    ui.set_max_width(col_w - 36.0);

                    // Header + iOS toggle
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(self.tr("Cho phép điều khiển máy này", "Allow remote control")).size(15.0).strong().color(TEXT_MAIN));
                            ui.label(RichText::new(self.tr("Gửi ID & Mật khẩu cho máy cần kết nối tới", "Share this ID & Password to let another PC connect")).size(12.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ios_toggle(ui, snap.rem_host_on) {
                                let turn_on = !snap.rem_host_on;
                                {
                                    let mut s = self.st.lock().unwrap();
                                    if turn_on {
                                        s.remote.manually_stopped = false;
                                        s.remote.ensure_host_started();
                                    } else {
                                        s.remote.manually_stopped = true;
                                        s.remote.stop_host();
                                    }
                                }
                                self.show_toast(if turn_on {
                                    self.tr("Đã bật nhận điều khiển từ xa", "Remote host enabled")
                                } else {
                                    self.tr("Đã tắt nhận điều khiển từ xa", "Remote host disabled")
                                });
                            }
                        });
                    });

                    ui.add_space(12.0);

                    // Host status banner
                    let (st_bg, st_bd, st_col, dot_col, st_txt) = if !snap.rem_host_on {
                        (
                            BG_WHITE,
                            BORDER_LINE,
                            TEXT_MUTED,
                            Color32::from_rgb(199, 199, 204),
                            self.tr("Đang tắt — bật công tắc để sẵn sàng nhận kết nối", "Off — flip the switch to accept connections").to_string(),
                        )
                    } else if snap.rem_connected {
                        let mbps = snap.rem_kbps as f32 / 1000.0;
                        let msg = if self.en {
                            format!("Controlled by {} · {} · {} FPS · {:.1} Mbps", snap.rem_viewer, snap.rem_link, snap.rem_fps, mbps)
                        } else {
                            format!("Đang điều khiển bởi {} · {} · {} FPS · {:.1} Mbps", snap.rem_viewer, snap.rem_link, snap.rem_fps, mbps)
                        };
                        (STATUS_OK_BG, STATUS_OK_BORDER, Color32::from_rgb(20, 108, 56), STATUS_OK, msg)
                    } else {
                        (
                            BG_WHITE,
                            BORDER_LINE,
                            TEXT_MAIN,
                            STATUS_OK,
                            self.tr("Sẵn sàng nhận kết nối · LAN & Internet (E2EE)", "Ready for connections · LAN & Internet (E2EE)").to_string(),
                        )
                    };

                    Frame::none()
                        .fill(st_bg)
                        .stroke(Stroke::new(1.0_f32, st_bd))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::symmetric(11.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let (dr, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                                ui.painter().circle_filled(dr.center(), 3.8, dot_col);
                                let reserve = if snap.rem_connected { 86.0 } else { 4.0 };
                                let tw = (ui.available_width() - reserve).max(80.0);
                                ui.allocate_ui(Vec2::new(tw, 20.0), |ui| {
                                    ui.add(egui::Label::new(RichText::new(st_txt).size(12.0).color(st_col)).truncate());
                                });
                                if snap.rem_connected {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let dbtn = egui::Button::new(RichText::new(self.tr("Ngắt phiên", "Disconnect")).size(11.5).strong().color(Color32::WHITE))
                                            .fill(STATUS_BAD)
                                            .rounding(Rounding::same(7.0));
                                        if ui.add_sized([76.0, 24.0], dbtn).clicked() {
                                            let s = self.st.lock().unwrap();
                                            if let Some(ref h) = s.remote.host {
                                                h.disconnect_active_viewer();
                                            }
                                        }
                                    });
                                }
                            });
                        });

                    ui.add_space(10.0);

                    // My 9-digit ID card
                    Frame::none()
                        .fill(BG_WHITE)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .rounding(Rounding::same(12.0))
                        .inner_margin(egui::Margin::symmetric(14.0, 11.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(self.tr("ID CỦA MÁY NÀY", "THIS PC ID")).size(11.0).strong().color(TEXT_MUTED));
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&snap.rem_id9_fmt).monospace().size(24.0).strong().color(TEXT_MAIN));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if pill_btn(ui, "Copy", false, 60.0, 28.0) {
                                        set_clipboard_text(&snap.rem_id9_fmt);
                                        self.show_toast(self.tr("Đã copy ID", "ID copied"));
                                    }
                                });
                            });
                        });

                    ui.add_space(10.0);

                    // Password card
                    Frame::none()
                        .fill(BG_WHITE)
                        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                        .rounding(Rounding::same(12.0))
                        .inner_margin(egui::Margin::symmetric(14.0, 11.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(self.tr("MẬT KHẨU", "PASSWORD")).size(11.0).strong().color(TEXT_MUTED));
                                if snap.rem_has_fixed {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        Frame::none()
                                            .fill(ACCENT_BLUE_SOFT)
                                            .rounding(Rounding::same(99.0))
                                            .inner_margin(egui::Margin::symmetric(7.0, 1.5))
                                            .show(ui, |ui| {
                                                ui.label(RichText::new(self.tr("Cố định", "Fixed")).size(10.5).strong().color(ACCENT_BLUE));
                                            });
                                    });
                                }
                            });
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&snap.rem_pass).monospace().size(20.0).strong().color(ACCENT_BLUE));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if pill_btn(ui, self.tr("Đổi MK", "New"), false, 68.0, 28.0) {
                                        {
                                            let mut s = self.st.lock().unwrap();
                                            s.remote.password = random_pass6();
                                            s.remote.cfg.fixed_password = None;
                                            s.remote.save_cfg();
                                            let pw = s.remote.password.clone();
                                            let url = s.remote.cfg.custom_server_url.clone();
                                            let udp = s.remote.cfg.host_udp_port;
                                            if let Some(ref h) = s.remote.host {
                                                h.update_credentials(pw, url, udp);
                                            }
                                        }
                                        self.show_toast(self.tr("Đã tạo mật khẩu mới", "New password generated"));
                                    }
                                });
                            });
                        });

                    ui.add_space(12.0);

                    // Action row: Copy both + Settings + Logs
                    ui.horizontal(|ui| {
                        let copy_w = (ui.available_width() - 166.0).max(120.0);
                        if pill_btn(ui, self.tr("Copy ID & Mật khẩu", "Copy ID & Password"), true, copy_w, 34.0) {
                            let s = format!("QR Share Remote ID: {} | Pass: {}", snap.rem_id9_fmt, snap.rem_pass);
                            set_clipboard_text(&s);
                            self.show_toast(self.tr("Đã copy ID & Mật khẩu", "ID & Password copied"));
                        }
                        if white_btn(ui, self.tr("Cài đặt", "Settings"), 78.0, 34.0) {
                            self.open_settings_modal();
                        }
                        if white_btn(ui, self.tr("Nhật ký", "Logs"), 74.0, 34.0) {
                            self.show_logs = true;
                        }
                    });

                    // Footer note pushed to bottom
                    let rem_h = ui.available_height();
                    if rem_h > 22.0 {
                        ui.add_space(rem_h - 20.0);
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(self.tr(
                                "H.264 GPU · P2P UDP · Mã hóa đầu-cuối (E2EE)",
                                "H.264 GPU · P2P UDP · End-to-end encrypted",
                            ))
                            .size(11.0)
                            .color(TEXT_MUTED),
                        );
                        if snap.rem_connected && !snap.rem_encoder.is_empty() {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add(egui::Label::new(RichText::new(&snap.rem_encoder).size(10.5).color(TEXT_MUTED)).truncate());
                            });
                        }
                    });
                });
            });

            ui.add_space(gap);

            // ================= RIGHT CARD: VIEWER =================
            ui.vertical(|ui| {
            Frame::none()
                .fill(BG_SOFT)
                .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                .rounding(Rounding::same(14.0))
                .inner_margin(egui::Margin::same(18.0))
                .show(ui, |ui| {
                    ui.set_min_size(Vec2::new(col_w - 36.0, avail.y - 36.0));
                    ui.set_max_width(col_w - 36.0);

                    // Header + Smart Paste button
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(self.tr("Điều khiển máy tính khác", "Control a remote PC")).size(15.0).strong().color(TEXT_MAIN));
                            ui.label(RichText::new(self.tr("Mở cửa sổ H.264 GPU 60 FPS mượt & sắc nét", "Opens a low-latency H.264 GPU 60 FPS viewer")).size(12.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if white_btn(ui, self.tr("Dán nhanh", "Smart Paste"), 88.0, 28.0) {
                                let clip = get_clipboard_text().unwrap_or_default();
                                if !self.apply_smart_paste(&clip) {
                                    self.show_toast(self.tr(
                                        "Clipboard không có ID hoặc Mật khẩu hợp lệ",
                                        "No valid ID or password in clipboard",
                                    ));
                                }
                            }
                        });
                    });

                    ui.add_space(12.0);

                    // Partner ID field
                    ui.label(RichText::new(self.tr("ID đối tác (9 số)", "Partner ID (9 digits)")).size(12.0).strong().color(TEXT_MUTED));
                    ui.add_space(4.0);
                    let id_resp = ui.add_sized(
                        [ui.available_width(), 34.0],
                        egui::TextEdit::singleline(&mut self.partner_id_input)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("123 456 789")
                            .margin(egui::Margin::symmetric(10.0, 7.0)),
                    );
                    if id_resp.changed() {
                        // Intercept pasted full credentials string (e.g. "QR Share Remote ID: 362 099 574 | Pass: 135249")
                        let raw = self.partner_id_input.clone();
                        if raw.len() > 11 || raw.chars().any(|c| c.is_ascii_alphabetic()) {
                            let (id_opt, pass_opt) = parse_smart_credentials(&raw);
                            if let Some(id) = id_opt {
                                self.partner_id_input = format_id9(&id);
                                if let Some(pw) = pass_opt {
                                    self.partner_pass_input = pw;
                                    self.show_toast(self.tr("Đã tự điền ID & Mật khẩu", "Filled ID & Password"));
                                }
                            } else {
                                self.partner_id_input = format_id9(&raw);
                            }
                        } else {
                            let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).take(9).collect();
                            let formatted = if digits.len() > 6 {
                                format!("{} {} {}", &digits[0..3], &digits[3..6], &digits[6..])
                            } else if digits.len() > 3 {
                                format!("{} {}", &digits[0..3], &digits[3..])
                            } else {
                                digits
                            };
                            if formatted != self.partner_id_input {
                                self.partner_id_input = formatted;
                            }
                        }
                    }
                    if id_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        self.focus_pass_next = true;
                    }

                    ui.add_space(10.0);

                    // Password field
                    ui.label(RichText::new(self.tr("Mật khẩu", "Password")).size(12.0).strong().color(TEXT_MUTED));
                    ui.add_space(4.0);
                    let mut press_enter = false;
                    ui.horizontal(|ui| {
                        let pw_w = (ui.available_width() - 62.0).max(120.0);
                        let pw_resp = ui.add_sized(
                            [pw_w, 34.0],
                            egui::TextEdit::singleline(&mut self.partner_pass_input)
                                .password(!self.show_partner_pass)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("••••••")
                                .margin(egui::Margin::symmetric(10.0, 7.0)),
                        );
                        if self.focus_pass_next {
                            pw_resp.request_focus();
                            self.focus_pass_next = false;
                        }
                        if pw_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            press_enter = true;
                        }
                        let eye_lbl = if self.show_partner_pass {
                            self.tr("Ẩn", "Hide")
                        } else {
                            self.tr("Hiện", "Show")
                        };
                        if white_btn(ui, eye_lbl, 56.0, 34.0) {
                            self.show_partner_pass = !self.show_partner_pass;
                        }
                    });

                    ui.add_space(10.0);

                    // Quality preset selector
                    ui.label(RichText::new(self.tr("Chất lượng hình ảnh", "Stream quality")).size(12.0).strong().color(TEXT_MUTED));
                    ui.add_space(4.0);
                    let old_preset = self.preset_idx;
                    let en = self.en;
                    egui::ComboBox::from_id_salt("main_quality_preset")
                        .width(ui.available_width())
                        .selected_text(preset_label_lang(self.preset_idx, en))
                        .show_ui(ui, |ui| {
                            for idx in 0..=4u8 {
                                ui.selectable_value(&mut self.preset_idx, idx, preset_label_lang(idx, en));
                            }
                        });
                    if self.preset_idx != old_preset {
                        let mut s = self.st.lock().unwrap();
                        s.remote.cfg.default_preset = self.preset_idx;
                        s.remote.save_cfg();
                        self.last_synced_preset = self.preset_idx;
                    }

                    ui.add_space(12.0);

                    // Big Connect CTA
                    if pill_btn(
                        ui,
                        self.tr("Kết nối & Điều khiển", "Connect & Control"),
                        true,
                        ui.available_width(),
                        38.0,
                    ) || press_enter
                    {
                        self.trigger_remote_connect();
                    }

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);

                    ui.label(RichText::new(self.tr("MÁY KẾT NỐI GẦN ĐÂY", "RECENT COMPUTERS")).size(11.0).strong().color(TEXT_MUTED));
                    ui.add_space(6.0);

                    egui::ScrollArea::vertical()
                        .id_salt("recent_peers_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if snap.rem_recent.is_empty() {
                                ui.add_space(12.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new(self.tr(
                                            "Chưa có máy nào. Sau khi kết nối sẽ tự lưu ở đây.",
                                            "No recent computers yet.",
                                        ))
                                        .size(12.0)
                                        .color(TEXT_MUTED),
                                    );
                                });
                                return;
                            }
                            let mut rm_peer: Option<String> = None;
                            for (id9, id9_fmt, label) in &snap.rem_recent {
                                let row_resp = Frame::none()
                                    .fill(BG_WHITE)
                                    .stroke(Stroke::new(1.0_f32, BORDER_LINE))
                                    .rounding(Rounding::same(9.0))
                                    .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            let tw = (ui.available_width() - 34.0).max(80.0);
                                            let click_area = ui.allocate_ui_with_layout(
                                                Vec2::new(tw, 30.0),
                                                Layout::top_down(Align::Min),
                                                |ui| {
                                                    ui.add(egui::Label::new(RichText::new(label).size(12.5).strong().color(TEXT_MAIN)).truncate());
                                                    ui.label(RichText::new(id9_fmt).monospace().size(11.0).color(TEXT_MUTED));
                                                },
                                            );
                                            if click_area.response.interact(Sense::click()).clicked() {
                                                self.partner_id_input = id9_fmt.clone();
                                                self.focus_pass_next = true;
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                let xb = egui::Button::new(RichText::new("×").size(14.0).color(TEXT_MUTED))
                                                    .fill(Color32::TRANSPARENT)
                                                    .rounding(Rounding::same(6.0));
                                                if ui.add_sized([24.0, 24.0], xb).clicked() {
                                                    rm_peer = Some(id9.clone());
                                                }
                                            });
                                        });
                                    });
                                let _ = row_resp;
                                ui.add_space(5.0);
                            }
                            if let Some(pid) = rm_peer {
                                let mut s = self.st.lock().unwrap();
                                s.remote.cfg.remove_peer(&pid);
                                s.remote.cfg_mtime = crate::remote::config::RemoteConfig::mtime();
                            }
                        });
                });
            });
        });
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut should_save = false;
        let mut should_close = false;

        egui::Window::new(self.tr("Cài đặt Điều khiển từ xa", "Remote Desktop Settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([440.0, 340.0])
            .frame(
                Frame::window(&ctx.style())
                    .fill(BG_WHITE)
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(egui::Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                let en = self.en;
                let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
                ui.checkbox(
                    &mut self.s_use_fixed,
                    tr("Dùng mật khẩu cố định (truy cập không cần hỏi lại)", "Use a fixed password (unattended access)"),
                );
                if self.s_use_fixed {
                    ui.add_space(4.0);
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        egui::TextEdit::singleline(&mut self.s_fixed_pass)
                            .font(egui::TextStyle::Monospace)
                            .hint_text(tr("Tối thiểu 4 ký tự...", "At least 4 characters...")),
                    );
                }

                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.s_auto_host,
                    tr("Tự bật nhận điều khiển ngay khi mở QR Share", "Auto-enable remote host when QR Share starts"),
                );
                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.s_sharpen,
                    tr("Tăng độ nét chữ (CAS) khi xem màn hình từ xa", "Contrast-Adaptive Text Sharpening (CAS)"),
                );

                ui.add_space(12.0);
                ui.label(RichText::new(self.tr("Máy chủ Signaling / UDP Relay riêng (tùy chọn)", "Custom Signaling / UDP Relay server (optional)")).size(12.0).strong().color(TEXT_MUTED));
                ui.add_space(3.0);
                ui.add_sized(
                    [ui.available_width(), 32.0],
                    egui::TextEdit::singleline(&mut self.s_server_url)
                        .hint_text("http://1.2.3.4:19500"),
                );
                ui.label(
                    RichText::new(self.tr(
                        "Để trống để dùng tự động (LAN trực tiếp + Internet E2EE).",
                        "Leave blank for automatic zero-config LAN + Internet E2EE.",
                    ))
                    .size(11.0)
                    .color(TEXT_MUTED),
                );

                ui.add_space(10.0);
                ui.label(RichText::new(self.tr("Cổng UDP cố định cho Host (0 = Tự động UPnP + STUN)", "Fixed Host UDP port (0 = Automatic UPnP + STUN)")).size(12.0).strong().color(TEXT_MUTED));
                ui.add_space(3.0);
                ui.add_sized(
                    [140.0, 30.0],
                    egui::TextEdit::singleline(&mut self.s_udp_port).font(egui::TextStyle::Monospace),
                );

                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_btn(ui, self.tr("Lưu cài đặt", "Save"), true, 108.0, 32.0) {
                        should_save = true;
                    }
                    if pill_btn(ui, self.tr("Hủy", "Cancel"), false, 72.0, 32.0) {
                        should_close = true;
                    }
                });
            });

        if should_save {
            if self.s_use_fixed && self.s_fixed_pass.trim().len() < 4 {
                self.show_toast(self.tr(
                    "Mật khẩu cố định cần ít nhất 4 ký tự",
                    "Fixed password must be at least 4 characters",
                ));
            } else {
                {
                    let mut s = self.st.lock().unwrap();
                    if self.s_use_fixed {
                        let pw = self.s_fixed_pass.trim().to_string();
                        s.remote.cfg.fixed_password = Some(pw.clone());
                        s.remote.password = pw;
                    } else {
                        s.remote.cfg.fixed_password = None;
                        if s.remote.password.trim().is_empty() {
                            s.remote.password = random_pass6();
                        }
                    }
                    s.remote.cfg.auto_host = self.s_auto_host;
                    s.remote.cfg.sharpen_text = self.s_sharpen;
                    s.remote.cfg.custom_server_url = self.s_server_url.trim().to_string();
                    s.remote.cfg.host_udp_port = self.s_udp_port.trim().parse::<u16>().unwrap_or(0);
                    s.remote.save_cfg();
                    let pw = s.remote.password.clone();
                    let url = s.remote.cfg.custom_server_url.clone();
                    let udp = s.remote.cfg.host_udp_port;
                    if let Some(ref h) = s.remote.host {
                        h.update_credentials(pw, url, udp);
                    }
                }
                self.show_settings = false;
                self.show_toast(self.tr("Đã lưu cài đặt", "Settings saved"));
                return;
            }
        }
        if should_close || !open {
            self.show_settings = false;
        }
    }

    fn render_logs_modal(&mut self, ctx: &egui::Context, logs: &[String]) {
        let mut open = self.show_logs;
        let mut should_close = false;
        let mut copy_clicked = false;
        let joined = if logs.is_empty() {
            self.tr("Chưa có sự kiện nào.", "No events yet.").to_string()
        } else {
            logs.join("\n")
        };

        egui::Window::new(self.tr("Nhật ký kết nối Remote", "Remote Connection Logs"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([540.0, 360.0])
            .frame(
                Frame::window(&ctx.style())
                    .fill(BG_WHITE)
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(egui::Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                Frame::none()
                    .fill(Color32::from_rgb(17, 22, 34))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(egui::Margin::same(12.0))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("remote_logs_scroll")
                            .stick_to_bottom(true)
                            .max_height(260.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&joined)
                                            .monospace()
                                            .size(11.5)
                                            .color(Color32::from_rgb(220, 230, 247)),
                                    )
                                    .wrap(),
                                );
                            });
                    });

                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_btn(ui, self.tr("Đóng", "Close"), true, 80.0, 30.0) {
                        should_close = true;
                    }
                    if pill_btn(ui, self.tr("Copy nhật ký", "Copy logs"), false, 108.0, 30.0) {
                        copy_clicked = true;
                    }
                });
            });

        if copy_clicked {
            set_clipboard_text(&joined);
            self.show_toast(self.tr("Đã copy nhật ký", "Logs copied"));
        }
        if should_close || !open {
            self.show_logs = false;
        }
    }
}

// ================= UI HELPERS =================

fn apply_apple_light_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::light();
    v.window_fill = BG_WHITE;
    v.panel_fill = BG_WHITE;
    v.extreme_bg_color = BG_WHITE;
    v.faint_bg_color = BG_SOFT;
    v.widgets.noninteractive.bg_fill = BG_SOFT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    v.widgets.inactive.bg_fill = BG_WHITE;
    v.widgets.inactive.weak_bg_fill = BG_SOFT;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_INPUT);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    v.widgets.inactive.rounding = Rounding::same(8.0);
    v.widgets.hovered.bg_fill = BG_HOVER;
    v.widgets.hovered.weak_bg_fill = BG_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    v.widgets.hovered.rounding = Rounding::same(8.0);
    v.widgets.active.bg_fill = ACCENT_BLUE;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.rounding = Rounding::same(8.0);
    v.selection.bg_fill = ACCENT_BLUE_SOFT;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    ctx.set_theme(egui::Theme::Light);
    ctx.set_visuals_of(egui::Theme::Light, v.clone());
    ctx.set_visuals_of(egui::Theme::Dark, v);
}

fn seg_tab_btn(ui: &mut egui::Ui, label: &str, active: bool, dot: Option<Color32>) -> bool {
    let fill = if active { BG_WHITE } else { Color32::TRANSPARENT };
    let text = RichText::new(label).size(13.0).color(TEXT_MAIN);
    let text = if active { text.strong() } else { text };
    let resp = Frame::none()
        .fill(fill)
        .rounding(Rounding::same(7.0))
        .inner_margin(egui::Margin::symmetric(13.0, 5.5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(c) = dot {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 3.3, c);
                }
                ui.add(egui::Label::new(text).selectable(false));
            });
        })
        .response;
    resp.interact(Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn seg_small_btn(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let fill = if active { BG_WHITE } else { Color32::TRANSPARENT };
    let txt = RichText::new(label).size(11.5).color(TEXT_MAIN);
    let txt = if active { txt.strong() } else { txt };
    let btn = egui::Button::new(txt).fill(fill).stroke(Stroke::NONE).rounding(Rounding::same(6.0));
    ui.add_sized([30.0, 22.0], btn).clicked()
}

fn seg_mode_btn(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let fill = if active { BG_WHITE } else { Color32::TRANSPARENT };
    let txt = RichText::new(label).size(12.5).color(TEXT_MAIN);
    let txt = if active { txt.strong() } else { txt };
    let btn = egui::Button::new(txt).fill(fill).stroke(Stroke::NONE).rounding(Rounding::same(7.0));
    ui.add_sized([ui.available_width(), 28.0], btn).clicked()
}

fn pill_btn(ui: &mut egui::Ui, label: &str, primary: bool, w: f32, h: f32) -> bool {
    let (fill, fg) = if primary {
        (ACCENT_BLUE, Color32::WHITE)
    } else {
        (BG_SOFT, TEXT_MAIN)
    };
    let txt = RichText::new(label).size(13.0).color(fg);
    let txt = if primary { txt.strong() } else { txt };
    let btn = egui::Button::new(txt)
        .fill(fill)
        .stroke(if primary { Stroke::NONE } else { Stroke::new(1.0_f32, BORDER_LINE) })
        .rounding(Rounding::same(8.5));
    ui.add_sized([w, h], btn).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn white_btn(ui: &mut egui::Ui, label: &str, w: f32, h: f32) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(12.5).color(TEXT_MAIN))
        .fill(BG_WHITE)
        .stroke(Stroke::new(1.0_f32, BORDER_LINE))
        .rounding(Rounding::same(8.0));
    ui.add_sized([w, h], btn).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn ios_toggle(ui: &mut egui::Ui, on: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(42.0, 24.0), Sense::click());
    let bg = if on { STATUS_OK } else { Color32::from_rgb(199, 199, 204) };
    ui.painter().rect_filled(rect, Rounding::same(12.0), bg);
    let knob_x = if on { rect.right() - 12.0 } else { rect.left() + 12.0 };
    ui.painter().circle_filled(Pos2::new(knob_x, rect.center().y), 9.5, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn draw_ext_badge(ui: &mut egui::Ui, ext: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(7.0), BG_WHITE);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        ext,
        egui::FontId::proportional(9.5),
        ACCENT_BLUE,
    );
}

fn draw_qr_logo_badge(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(size * 0.25), ACCENT_BLUE);
    // Clean miniature 3-corner QR motif inside blue tile
    let u = size / 10.0;
    let x0 = rect.left();
    let y0 = rect.top();
    let sq = |gx: f32, gy: f32, gw: f32, gh: f32| {
        Rect::from_min_size(Pos2::new(x0 + gx * u, y0 + gy * u), Vec2::new(gw * u, gh * u))
    };
    p.rect_filled(sq(1.8, 1.8, 2.6, 2.6), Rounding::same(1.0), Color32::WHITE);
    p.rect_filled(sq(5.6, 1.8, 2.6, 2.6), Rounding::same(1.0), Color32::WHITE);
    p.rect_filled(sq(1.8, 5.6, 2.6, 2.6), Rounding::same(1.0), Color32::WHITE);
    p.rect_filled(sq(5.6, 5.6, 1.2, 1.2), Rounding::same(0.5), Color32::WHITE);
    p.rect_filled(sq(7.0, 7.0, 1.2, 1.2), Rounding::same(0.5), Color32::WHITE);
}

fn draw_dashed_rect(painter: &egui::Painter, rect: Rect, _r: f32, stroke: Stroke) {
    let dash = 6.0;
    let gap = 4.0;
    let step = dash + gap;
    let mut x = rect.left() + 8.0;
    while x < rect.right() - 8.0 {
        let x2 = (x + dash).min(rect.right() - 8.0);
        painter.line_segment([Pos2::new(x, rect.top()), Pos2::new(x2, rect.top())], stroke);
        painter.line_segment([Pos2::new(x, rect.bottom()), Pos2::new(x2, rect.bottom())], stroke);
        x += step;
    }
    let mut y = rect.top() + 8.0;
    while y < rect.bottom() - 8.0 {
        let y2 = (y + dash).min(rect.bottom() - 8.0);
        painter.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.left(), y2)], stroke);
        painter.line_segment([Pos2::new(rect.right(), y), Pos2::new(rect.right(), y2)], stroke);
        y += step;
    }
}

fn fmt_size(n: u64, en: bool) -> String {
    if n < 1024 {
        return format!("{} B", n);
    }
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut v = n as f64 / 1024.0;
    let mut i = 0usize;
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    let s = if v < 10.0 { format!("{:.1}", v) } else { format!("{:.0}", v) };
    format!("{} {}", if en { s } else { s.replace('.', ",") }, UNITS[i])
}

fn file_ext(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "DIR".to_string();
    }
    if let Some((_, ext)) = name.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return ext.to_ascii_uppercase();
        }
    }
    "FILE".to_string()
}
