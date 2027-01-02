use crate::icons;
use crate::remote::config::{preset_label, RemoteConfig, PRESETS};
use crate::remote::crypto::random_pass6;
use crate::remote::input::{get_clipboard_text, set_clipboard_text};
use crate::remote::parse_smart_credentials;
use crate::remote::protocol::{format_id9, normalize_id9};
use crate::remote::viewer_win::{enable_per_monitor_dpi_awareness, show_error_box, ViewerLaunchPayload};
use crate::theme::{self, medium, pal, regular, semi, Btn, Kind};
use crate::{
    add_paths, clear_done_uploads, data_dir, lan_ip, new_share_link, open_recv_target, remove_upload, restart_as_admin,
    spawn_remote_viewer, tunnel_start, tunnel_stop, Tun, S,
};
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CursorIcon, FontFamily, FontId, Frame, Key, Layout, Margin, Pos2, Rect,
    RichText, Rounding, Sense, Stroke, TextureFilter, TextureHandle, TextureOptions, Ui, Vec2,
};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const NEAREST: TextureOptions = TextureOptions {
    magnification: TextureFilter::Nearest,
    minification: TextureFilter::Linear,
    ..TextureOptions::NEAREST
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
            .with_inner_size([960.0, 640.0])
            .with_decorations(false)
            // Windows does not let Explorer drop files this way on a program with more rights, see `theme`.
            .with_drag_and_drop(!crate::is_elevated())
            .with_icon(theme::icon_data()),
        ..Default::default()
    };
    #[cfg(feature = "devtest")]
    let options = eframe::NativeOptions { viewport: crate::ui_script::place(options.viewport.clone()), ..options };
    let res = eframe::run_native("QR Share", options, Box::new(move |cc| Ok(Box::new(QrShareApp::new(cc, st)))));
    if let Err(e) = res {
        show_error_box("QR Share", &format!("Không mở được cửa sổ QR Share:\r\n\r\n{}", e));
    }
}

/// Settings dialog, edited on a copy until "Save".
struct SettingsForm {
    use_fixed: bool,
    fixed_pass: String,
    show_pass: bool,
    auto_host: bool,
    run_as_admin: bool,
    advanced: bool,
    server_url: String,
    udp_port: String,
}

struct QrShareApp {
    st: S,
    tab: Tab,
    mode: ShareMode,
    en: bool,
    qr_text: String,
    qr_tex: Option<TextureHandle>,
    cached_lan_ip: Option<String>,
    last_lan_probe: Instant,
    known_done_ups: HashSet<String>,
    toast: Option<(String, Instant)>,
    partner_id: String,
    partner_pass: String,
    show_partner_pass: bool,
    focus_pass_next: bool,
    preset: u8,
    settings: Option<SettingsForm>,
    show_logs: bool,
    #[cfg(feature = "devtest")]
    script: crate::ui_script::Script,
}

struct UiSnapshot {
    token: String,
    port: u16,
    clients: usize,
    items: Vec<(u32, String, u64, bool)>,
    recv_dir: String,
    ups: Vec<UpRow>,
    tun: u8, // 0=off, 1=dl, 2=starting, 3=on, 4=err
    tun_text: String,
    id9: String,
    pass: String,
    has_fixed: bool,
    host_on: bool,
    connected: bool,
    viewer: String,
    fps: u32,
    kbps: u32,
    logs: Vec<String>,
    recent: Vec<(String, String)>,
    preset: u8,
}

struct UpRow {
    id: String,
    name: String,
    total: u64,
    got: u64,
    speed: u64,
    done: bool,
    stalled: bool,
}

impl QrShareApp {
    fn new(cc: &eframe::CreationContext<'_>, st: S) -> Self {
        theme::install(&cc.egui_ctx);
        theme::polish_window(theme::window_handle(cc), (820, 580));
        let en = fs::read_to_string(data_dir().join("lang.txt")).is_ok_and(|s| s.trim() == "en");
        // `QRShare.exe --tab remote` opens straight on the Remote tab (shortcuts, support).
        let remote = std::env::args().any(|a| a == "remote");
        let preset = {
            let mut s = st.lock().unwrap();
            s.lang = if en { "en".into() } else { "vi".into() };
            if remote {
                s.remote.ensure_host_started();
            }
            s.remote.cfg.default_preset
        };
        Self {
            st,
            tab: if remote { Tab::Remote } else { Tab::Send },
            mode: ShareMode::Lan,
            en,
            qr_text: String::new(),
            qr_tex: None,
            cached_lan_ip: lan_ip(),
            last_lan_probe: Instant::now(),
            known_done_ups: HashSet::new(),
            toast: None,
            partner_id: String::new(),
            partner_pass: String::new(),
            show_partner_pass: false,
            focus_pass_next: false,
            preset,
            settings: None,
            show_logs: false,
            #[cfg(feature = "devtest")]
            script: crate::ui_script::Script::load("QRS_SCRIPT"),
        }
    }

    fn tr(&self, vi: &'static str, en: &'static str) -> &'static str {
        if self.en { en } else { vi }
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn copy(&mut self, what: &str, vi: &'static str, en: &'static str) {
        if set_clipboard_text(what) {
            self.say(self.tr(vi, en));
        } else {
            self.say(self.tr("App khác đang giữ clipboard, bấm lại lần nữa", "Another app is using the clipboard, click again"));
        }
    }

    fn set_lang(&mut self, en: bool) {
        self.en = en;
        let code = if en { "en" } else { "vi" };
        let _ = fs::write(data_dir().join("lang.txt"), code);
        self.st.lock().unwrap().lang = code.to_string();
    }

    fn update_qr(&mut self, ctx: &egui::Context, text: &str) {
        if self.qr_text == text {
            return;
        }
        self.qr_text = text.to_string();
        self.qr_tex = None;
        if text.is_empty() {
            return;
        }
        if let Ok(code) = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M) {
            let w = code.width();
            let pixels = code
                .to_colors()
                .into_iter()
                .map(|c| if c == qrcode::Color::Dark { Color32::from_rgb(16, 20, 17) } else { Color32::WHITE })
                .collect();
            self.qr_tex = Some(ctx.load_texture("qr_code", ColorImage { size: [w, w], pixels }, NEAREST));
        }
    }

    fn spawn_picker(&self, ctx: &egui::Context, kind: &'static str) {
        let (st, en, ctx) = (self.st.clone(), self.en, ctx.clone());
        std::thread::spawn(move || {
            let dlg = |vi: &str, e: &str| rfd::FileDialog::new().set_title(if en { e } else { vi });
            match kind {
                "files" => {
                    if let Some(v) = dlg("Chọn file để gửi", "Choose files to send").pick_files() {
                        add_paths(&st, v);
                    }
                }
                "dir" => {
                    if let Some(v) = dlg("Chọn thư mục để gửi", "Choose folders to send").pick_folders() {
                        add_paths(&st, v);
                    }
                }
                _ => {
                    if let Some(p) = dlg("Chọn nơi lưu file nhận", "Choose where to save received files").pick_folder() {
                        let _ = fs::write(data_dir().join("recv.txt"), p.to_string_lossy().as_bytes());
                        st.lock().unwrap().recv_dir = p;
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    fn connect_partner(&mut self) {
        let id9 = normalize_id9(&self.partner_id);
        let password = self.partner_pass.trim().to_string();
        if id9.len() != 9 {
            return self.say(self.tr("ID phải đủ 9 số", "The ID has 9 digits"));
        }
        if password.is_empty() {
            self.focus_pass_next = true;
            return self.say(self.tr("Nhập mật khẩu của máy kia", "Enter the other PC's password"));
        }
        let payload = {
            let s = self.st.lock().unwrap();
            if id9 == s.remote.cfg.my_id9 {
                drop(s);
                return self.say(self.tr("Đây là ID của chính máy này", "That is this PC's own ID"));
            }
            ViewerLaunchPayload {
                id9,
                password,
                custom_server_url: s.remote.cfg.custom_server_url.clone(),
                preset: self.preset,
                sharpen_text: s.remote.cfg.sharpen_text,
                lang: if self.en { "en".into() } else { "vi".into() },
            }
        };
        match spawn_remote_viewer(payload) {
            Ok(()) => self.say(self.tr("Đang mở cửa sổ điều khiển...", "Opening the remote window...")),
            Err(e) => self.say(format!("{}: {}", self.tr("Không mở được", "Could not open"), e)),
        }
    }

    /// Fills the partner fields from the clipboard. `only`: the button of a single field was used.
    fn paste_partner(&mut self, only: Option<&str>) {
        let clip = get_clipboard_text().unwrap_or_default();
        let (id, pass) = parse_smart_credentials(&clip);
        let both = id.is_some() && pass.is_some();
        match only {
            // Copied "ID + password" always fills both, no matter which paste button was hit.
            _ if both => {
                self.partner_id = format_id9(&id.unwrap());
                self.partner_pass = pass.unwrap();
                self.say(self.tr("Đã dán ID và mật khẩu", "Pasted ID and password"));
            }
            Some("pass") => {
                let raw = clip.trim();
                if raw.is_empty() || raw.chars().count() > 64 || raw.contains('\n') {
                    return self.say(self.tr("Clipboard không có mật khẩu", "No password in the clipboard"));
                }
                self.partner_pass = pass.unwrap_or_else(|| raw.to_string());
                self.say(self.tr("Đã dán mật khẩu", "Pasted password"));
            }
            _ => match id {
                Some(id) => {
                    self.partner_id = format_id9(&id);
                    self.focus_pass_next = true;
                    self.say(self.tr("Đã dán ID", "Pasted ID"));
                }
                None => self.say(self.tr("Clipboard không có ID 9 số", "No 9-digit ID in the clipboard")),
            },
        }
    }

    fn apply_host_password(&mut self, fixed: Option<String>) {
        let mut s = self.st.lock().unwrap();
        s.remote.password = fixed.clone().unwrap_or_else(random_pass6);
        s.remote.cfg.fixed_password = fixed;
        s.remote.save_cfg();
        s.remote.push_to_host();
    }

    fn snapshot(&self) -> UiSnapshot {
        let mut s = self.st.lock().unwrap();
        s.remote.sync_from_disk_if_newer();
        s.clients.retain(|_, t| t.elapsed() < Duration::from_secs(10));
        let (tun, tun_text) = match &s.tun {
            Tun::Off => (0, String::new()),
            Tun::Downloading => (1, String::new()),
            Tun::Starting => (2, String::new()),
            Tun::On(u) => (3, u.clone()),
            Tun::Err(m) => (4, m.clone()),
        };
        let ups = s
            .ups_order
            .iter()
            .rev()
            .filter_map(|k| {
                let u = s.ups.get(k)?;
                let name = u.fin.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string());
                Some(UpRow {
                    id: k.clone(),
                    name: name.unwrap_or_else(|| u.name.clone()),
                    total: u.total,
                    got: u.got(),
                    speed: u.speed(),
                    done: u.done,
                    stalled: !u.done && u.last_at.elapsed() > Duration::from_secs(8),
                })
            })
            .collect();
        let host = s.remote.host.as_ref().map(|h| h.snapshot());
        let host_on = host.is_some();
        let h = host.unwrap_or_default();
        UiSnapshot {
            token: s.token.clone(),
            port: s.port,
            clients: s.clients.len(),
            items: s.items.iter().map(|i| (i.id, i.name.clone(), i.size, i.dir)).collect(),
            recv_dir: s.recv_dir.display().to_string(),
            ups,
            tun,
            tun_text,
            id9: format_id9(&s.remote.cfg.my_id9),
            pass: s.remote.password.clone(),
            has_fixed: s.remote.cfg.fixed_password.as_ref().is_some_and(|x| !x.trim().is_empty()),
            host_on,
            connected: host_on && h.connected,
            viewer: h.viewer_name,
            fps: h.fps,
            kbps: h.kbps,
            logs: h.logs,
            recent: s.remote.cfg.recent_peers.iter().map(|p| (p.id9.clone(), p.label.clone())).collect(),
            preset: s.remote.cfg.default_preset,
        }
    }
}

impl eframe::App for QrShareApp {
    #[cfg(feature = "devtest")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.script.feed(ctx, raw);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.last_lan_probe.elapsed() >= Duration::from_millis(2500) {
            self.cached_lan_ip = lan_ip();
            self.last_lan_probe = Instant::now();
        }

        let dropping = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        let dropped = if dropped.is_empty() { theme::take_dropped() } else { dropped };
        if !dropped.is_empty() {
            add_paths(&self.st, dropped);
            self.tab = Tab::Send;
        }

        let snap = self.snapshot();
        self.preset = snap.preset;
        for u in &snap.ups {
            theme::ensure_script(ctx, &u.name);
            if u.done && self.known_done_ups.insert(u.id.clone()) {
                self.say(format!("{} {}", self.tr("Đã nhận", "Received"), u.name));
            }
        }
        for i in &snap.items {
            theme::ensure_script(ctx, &i.1);
        }

        self.top_bar(ctx, &snap);

        egui::CentralPanel::default().frame(Frame::none().fill(pal().bg).inner_margin(Margin::same(16.0))).show(ctx, |ui| {
            let size = ui.available_size();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                if self.tab == Tab::Remote {
                    let w = (size.x - 16.0) / 2.0;
                    theme::card(ui, Vec2::new(w, size.y), |ui| self.host_card(ui, &snap));
                    theme::card(ui, Vec2::new(w, size.y), |ui| self.partner_card(ui, &snap));
                } else {
                    theme::card(ui, Vec2::new(284.0, size.y), |ui| self.qr_card(ui, ctx, &snap));
                    theme::card(ui, Vec2::new(size.x - 300.0, size.y), |ui| {
                        if self.tab == Tab::Send {
                            self.send_card(ui, ctx, &snap, dropping)
                        } else {
                            self.recv_card(ui, ctx, &snap)
                        }
                    });
                }
            });
        });

        self.settings_dialog(ctx);
        if self.show_logs {
            self.logs_dialog(ctx, &snap.logs);
        }
        self.toast(ctx);
        // Uploads, tunnel state and session numbers change in the background.
        let busy = snap.connected || snap.ups.iter().any(|u| !u.done) || snap.tun == 1 || snap.tun == 2;
        ctx.request_repaint_after(Duration::from_millis(if busy { 250 } else { 600 }));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        tunnel_stop(&self.st);
        self.st.lock().unwrap().remote.stop_host();
    }
}

// ==================================================================== frame

impl QrShareApp {
    fn top_bar(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        let wide = ctx.screen_rect().width() >= 900.0;
        theme::window_bar(ctx, 56.0, |ui| {
            theme::logo(ui, 26.0);
            theme::text(ui, "QR Share", semi(15.5), pal().text);
            ui.add_space(12.0);

            let receiving = snap.ups.iter().filter(|u| !u.done).count();
            let recv = if receiving > 0 { format!("{} ({})", self.tr("Nhận về", "Receive"), receiving) } else { self.tr("Nhận về", "Receive").into() };
            let items = [
                (icons::UPLOAD, self.tr("Gửi đi", "Send")),
                (icons::DOWNLOAD, recv.as_str()),
                (icons::MONITOR, self.tr("Điều khiển", "Remote")),
            ];
            let active = match self.tab {
                Tab::Send => 0,
                Tab::Receive => 1,
                Tab::Remote => 2,
            };
            let picked = theme::segmented(ui, 372.0, 36.0, &items, active);
            if let Some(i) = picked {
                self.tab = [Tab::Send, Tab::Receive, Tab::Remote][i];
                if self.tab == Tab::Remote {
                    let mut s = self.st.lock().unwrap();
                    if !s.remote.manually_stopped {
                        s.remote.ensure_host_started();
                    }
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let (icon, tip) = if theme::is_dark() {
                    (icons::SUN, self.tr("Nền sáng", "Light mode"))
                } else {
                    (icons::MOON, self.tr("Nền tối", "Dark mode"))
                };
                if theme::icon_btn(ui, icon, tip, 34.0, Kind::Ghost).clicked() {
                    theme::toggle_dark(ctx);
                }
                let lang = if self.en { "EN" } else { "VI" };
                if Btn::new(lang).kind(Kind::Ghost).height(34.0).width(38.0).show(ui).on_hover_text(self.tr("Switch to English", "Đổi sang tiếng Việt")).clicked() {
                    self.set_lang(!self.en);
                }
                ui.add_space(6.0);
                let who = match (snap.clients, self.en) {
                    (0, false) => "Chưa có điện thoại nào".to_string(),
                    (n, false) => format!("{} điện thoại đang mở", n),
                    (0, true) => "No phone yet".to_string(),
                    (1, true) => "1 phone connected".to_string(),
                    (n, true) => format!("{} phones connected", n),
                };
                if self.tab != Tab::Remote && (wide || snap.clients > 0) {
                    if wide {
                        theme::text(ui, who, regular(12.5), pal().muted);
                    }
                    theme::dot(ui, if snap.clients > 0 { pal().acc } else { pal().line });
                }
            });
        });
    }

    fn toast(&mut self, ctx: &egui::Context) {
        let Some((msg, at)) = &self.toast else { return };
        if at.elapsed() >= Duration::from_millis(2200) {
            self.toast = None;
            return;
        }
        let p = pal();
        egui::Area::new(egui::Id::new("toast")).order(egui::Order::Tooltip).anchor(Align2::CENTER_BOTTOM, [0.0, -24.0]).interactable(false).show(ctx, |ui| {
            Frame::none().fill(p.text).rounding(Rounding::same(8.0)).inner_margin(Margin::symmetric(18.0, 10.0)).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(msg).font(medium(13.5)).color(p.bg)).extend());
            });
        });
    }
}

// ==================================================================== send / receive

fn big_note(ui: &mut Ui, icon: &str, title: &str, note: &str) {
    let p = pal();
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.5 - 60.0).max(12.0));
        let (r, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
        theme::icon_at(ui.painter(), r.center(), icon, 30.0, p.muted);
        ui.add_space(6.0);
        theme::text(ui, title, medium(14.0), p.text);
        theme::wrapped(ui, note, regular(13.0), p.muted);
    });
}

fn file_badge(ui: &mut Ui, ext: &str) {
    let p = pal();
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(8.0), p.tint);
    if ext == "DIR" {
        theme::icon_at(ui.painter(), rect.center(), icons::FOLDER_OPEN, 17.0, p.acc);
    } else {
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, ext, semi(10.5), p.acc);
    }
}

/// One line of a file list; `right` draws the buttons at the end.
fn file_row(ui: &mut Ui, ext: &str, name: &str, sub: &str, progress: Option<f32>, right_w: f32, right: impl FnOnce(&mut Ui)) {
    let p = pal();
    let h = if progress.is_some() { 64.0 } else { 56.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(10.0), if resp.contains_pointer() { p.soft } else { Color32::TRANSPARENT });
    ui.painter().hline(rect.shrink2(Vec2::new(10.0, 0.0)).x_range(), rect.bottom(), Stroke::new(1.0_f32, p.line));
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(10.0, 0.0))).layout(Layout::left_to_right(Align::Center)), |ui| {
        file_badge(ui, ext);
        ui.add_space(4.0);
        let w = (ui.available_width() - right_w - 8.0).max(60.0);
        ui.allocate_ui_with_layout(Vec2::new(w, 40.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add_space(1.0);
            theme::cut(ui, name, medium(13.5), p.text);
            theme::cut(ui, sub, regular(12.0), p.muted);
            if let Some(f) = progress {
                ui.add_space(3.0);
                let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 4.0), Sense::hover());
                ui.painter().rect_filled(bar, Rounding::same(2.0), p.line);
                let fill = Rect::from_min_size(bar.min, Vec2::new(bar.width() * f.clamp(0.0, 1.0), 4.0));
                ui.painter().rect_filled(fill, Rounding::same(2.0), p.acc);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), right);
    });
}

impl QrShareApp {
    fn qr_card(&mut self, ui: &mut Ui, ctx: &egui::Context, snap: &UiSnapshot) {
        let p = pal();
        let url = match self.mode {
            ShareMode::Lan => self.cached_lan_ip.as_ref().map(|ip| format!("http://{}:{}/{}/", ip, snap.port, snap.token)),
            ShareMode::Net => (snap.tun == 3).then(|| format!("{}/{}/", snap.tun_text, snap.token)),
        }
        .unwrap_or_default();
        self.update_qr(ctx, &url);
        let w = ui.available_width();

        let picked = theme::segmented(
            ui,
            w,
            36.0,
            &[(icons::WIFI, self.tr("Cùng Wi-Fi", "Same Wi-Fi")), (icons::GLOBE, self.tr("Ngoài mạng", "Anywhere"))],
            (self.mode == ShareMode::Net) as usize,
        );
        if let Some(i) = picked {
            self.mode = if i == 0 { ShareMode::Lan } else { ShareMode::Net };
            if i == 1 && (snap.tun == 0 || snap.tun == 4) {
                tunnel_start(&self.st);
            }
        }
        ui.add_space(8.0);

        let (rect, _) = ui.allocate_exact_size(Vec2::splat(w), Sense::hover());
        if let Some(tex) = &self.qr_tex {
            ui.painter().rect_filled(rect, Rounding::same(12.0), Color32::WHITE);
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            ui.painter().image(tex.id(), rect.shrink(18.0), uv, Color32::WHITE);
        } else {
            ui.painter().rect_filled(rect, Rounding::same(12.0), p.soft);
            let inner = Rect::from_center_size(rect.center(), Vec2::new(w - 32.0, 120.0));
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Center)), |ui| self.qr_placeholder(ui, snap));
        }

        ui.add_space(8.0);
        let has = !url.is_empty();
        let (r, _) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::hover());
        ui.painter().rect_filled(r, Rounding::same(8.0), p.soft);
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(r.shrink2(Vec2::new(4.0, 0.0))).layout(Layout::right_to_left(Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if theme::icon_btn(ui, icons::REFRESH_CW, self.tr("Đổi link mới, link cũ hết dùng được", "New link, the old one stops working"), 32.0, Kind::Ghost).clicked() {
                new_share_link(&self.st);
                self.say(self.tr("Đã đổi link, link cũ hết dùng được", "New link created, the old one no longer works"));
            }
            if has && theme::copy_btn(ui, "url", self.tr("Copy link", "Copy link"), 32.0, Kind::Ghost) {
                self.copy(&url, "Đã copy link", "Link copied");
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add_space(8.0);
                let shown = if has { url.trim_start_matches("https://").trim_start_matches("http://") } else { "—" };
                theme::cut(ui, shown, regular(12.5), p.muted).on_hover_text(&url);
            });
        });

        ui.add_space(6.0);
        let hint = if self.mode == ShareMode::Lan {
            self.tr(
                "Mở camera điện thoại quét mã, rồi tải file về hoặc gửi file lên máy này.",
                "Scan with the phone camera, then download files or send files to this PC.",
            )
        } else {
            self.tr(
                "Điện thoại ở đâu cũng quét được, kể cả 4G. Chậm hơn khi dùng chung Wi-Fi.",
                "Works from anywhere, even on mobile data. Slower than the same Wi-Fi.",
            )
        };
        theme::wrapped(ui, hint, regular(12.5), p.muted);
    }

    fn qr_placeholder(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let p = pal();
        let line = |ui: &mut Ui, s: &str| {
            let g = ui.painter().layout(s.to_owned(), regular(13.0), p.muted, ui.available_width());
            let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), g.size().y), Sense::hover());
            // Each row centred on its own.
            for row in &g.rows {
                let t: String = row.glyphs.iter().map(|g| g.chr).collect();
                ui.painter().text(Pos2::new(r.center().x, r.top() + row.rect.center().y), Align2::CENTER_CENTER, t.trim_end(), regular(13.0), p.muted);
            }
        };
        if self.mode == ShareMode::Lan {
            line(ui, self.tr("Máy này chưa vào Wi-Fi hay mạng dây nào.", "This PC is not on any Wi-Fi or wired network."));
            ui.add_space(10.0);
            if Btn::new(self.tr("Dùng Ngoài mạng", "Use Anywhere")).kind(Kind::Primary).show(ui).clicked() {
                self.mode = ShareMode::Net;
                tunnel_start(&self.st);
            }
            return;
        }
        match snap.tun {
            1 | 2 => {
                ui.add_space(20.0);
                ui.add(egui::Spinner::new().size(24.0).color(p.acc));
                ui.add_space(10.0);
                line(ui, if snap.tun == 1 {
                    self.tr("Đang tải bộ kết nối, chỉ lần đầu (khoảng 30 MB)...", "Downloading the connector, first time only (about 30 MB)...")
                } else {
                    self.tr("Đang tạo link...", "Creating the link...")
                });
            }
            4 => {
                line(ui, match snap.tun_text.as_str() {
                    "dl_fail" => self.tr("Không tải được bộ kết nối. Kiểm tra mạng rồi thử lại.", "Could not download the connector. Check your internet and retry."),
                    "save_fail" | "run_fail" => self.tr("Windows chặn bộ kết nối. Tắt phần mềm diệt virus rồi thử lại.", "Windows blocked the connector. Check your antivirus and retry."),
                    _ => self.tr("Link bị ngắt. Kiểm tra mạng rồi thử lại.", "The link dropped. Check your internet and retry."),
                });
                ui.add_space(10.0);
                if Btn::new(self.tr("Thử lại", "Retry")).kind(Kind::Primary).show(ui).clicked() {
                    tunnel_start(&self.st);
                }
            }
            _ => {
                ui.add_space(36.0);
                if Btn::new(self.tr("Bật link", "Turn on")).kind(Kind::Primary).show(ui).clicked() {
                    tunnel_start(&self.st);
                }
            }
        }
    }

    fn send_card(&mut self, ui: &mut Ui, ctx: &egui::Context, snap: &UiSnapshot, dropping: bool) {
        let p = pal();
        let total: u64 = snap.items.iter().map(|i| i.2).sum();
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            theme::text(ui, self.tr("File cho điện thoại tải về", "Files for the phone"), semi(15.0), p.text);
            if !snap.items.is_empty() && ui.available_width() > 390.0 {
                theme::text(ui, format!("{} · {}", snap.items.len(), fmt_size(total, self.en)), regular(12.5), p.muted);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !snap.items.is_empty() {
                    if theme::icon_btn(ui, icons::TRASH_2, self.tr("Bỏ hết khỏi danh sách (file gốc vẫn còn)", "Clear the list (files stay on the PC)"), 36.0, Kind::Ghost).clicked() {
                        self.st.lock().unwrap().items.clear();
                    }
                    if Btn::new(self.tr("Thêm file", "Add files")).icon(icons::FILE_PLUS).kind(Kind::Primary).show(ui).clicked() {
                        self.spawn_picker(ctx, "files");
                    }
                }
                if Btn::new(self.tr("Thư mục", "Folder")).icon(icons::FOLDER_PLUS).show(ui).clicked() {
                    self.spawn_picker(ctx, "dir");
                }
            });
        });
        ui.add_space(8.0);

        let area = ui.available_rect_before_wrap();
        if snap.items.is_empty() {
            let resp = ui.interact(area, ui.id().with("drop"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
            let hot = dropping || resp.hovered();
            ui.painter().rect_filled(area, Rounding::same(12.0), if hot { p.tint } else { p.soft.gamma_multiply(0.5) });
            dashed(ui.painter(), area.shrink(1.0), Stroke::new(1.5_f32, if hot { p.acc } else { p.line }));
            big_note(
                ui,
                icons::UPLOAD,
                self.tr("Thả file hoặc thư mục vào đây", "Drop files or folders here"),
                self.tr("hoặc bấm để chọn file", "or click to choose files"),
            );
            if resp.clicked() {
                self.spawn_picker(ctx, "files");
            }
            return;
        }
        let mut gone = None;
        egui::ScrollArea::vertical().id_salt("send").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (id, name, size, dir) in &snap.items {
                let sub = match (*dir, *size) {
                    (false, n) => fmt_size(n, self.en),
                    (true, 0) => self.tr("đang tính dung lượng...", "measuring...").to_string(),
                    (true, n) => format!("{} · {}", fmt_size(n, self.en), self.tr("tải về thành file .zip", "downloads as .zip")),
                };
                file_row(ui, &file_ext(name, *dir), name, &sub, None, 36.0, |ui| {
                    if theme::icon_btn(ui, icons::X, self.tr("Bỏ khỏi danh sách", "Remove from the list"), 32.0, Kind::Ghost).clicked() {
                        gone = Some(*id);
                    }
                });
            }
        });
        if let Some(id) = gone {
            self.st.lock().unwrap().items.retain(|i| i.id != id);
        }
        if dropping {
            ui.painter().rect_filled(area, Rounding::same(12.0), p.tint.gamma_multiply(0.92));
            dashed(ui.painter(), area.shrink(1.0), Stroke::new(1.5_f32, p.acc));
            ui.painter().text(area.center(), Align2::CENTER_CENTER, self.tr("Thả ra để thêm", "Drop to add"), semi(16.0), p.acc);
        }
    }

    fn recv_card(&mut self, ui: &mut Ui, ctx: &egui::Context, snap: &UiSnapshot) {
        let p = pal();
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            theme::text(ui, self.tr("File điện thoại gửi lên", "Files from the phone"), semi(15.0), p.text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if snap.ups.iter().any(|u| u.done)
                    && theme::icon_btn(ui, icons::TRASH_2, self.tr("Dọn danh sách (file vẫn còn trong thư mục)", "Clear the list (files stay in the folder)"), 36.0, Kind::Ghost).clicked()
                {
                    clear_done_uploads(&self.st);
                }
                if Btn::new(self.tr("Mở thư mục", "Open folder")).icon(icons::FOLDER_OPEN).kind(Kind::Primary).show(ui).clicked() {
                    open_recv_target(&self.st, None);
                }
                if Btn::new(self.tr("Đổi nơi lưu", "Change")).show(ui).clicked() {
                    self.spawn_picker(ctx, "recv");
                }
            });
        });
        theme::cut(ui, format!("{} {}", self.tr("Lưu vào", "Saved to"), snap.recv_dir), regular(12.5), p.muted).on_hover_text(&snap.recv_dir);
        ui.add_space(8.0);

        if snap.ups.is_empty() {
            big_note(
                ui,
                icons::SMARTPHONE,
                self.tr("Chưa nhận file nào", "Nothing received yet"),
                self.tr("Trên điện thoại, quét mã rồi bấm “Chọn file gửi lên máy tính”.", "On the phone, scan the code and tap “Choose files to send”."),
            );
            return;
        }
        egui::ScrollArea::vertical().id_salt("recv").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for u in &snap.ups {
                let total = fmt_size(u.total, self.en);
                let sub = if u.done {
                    format!("{} · {}", total, self.tr("đã nhận", "received"))
                } else if u.stalled {
                    format!("{} / {} · {}", fmt_size(u.got, self.en), total, self.tr("điện thoại ngừng gửi", "the phone stopped sending"))
                } else {
                    format!("{} / {} · {}/s", fmt_size(u.got, self.en), total, fmt_size(u.speed, self.en))
                };
                let frac = (!u.done).then(|| if u.total > 0 { u.got as f32 / u.total as f32 } else { 0.0 });
                file_row(ui, &file_ext(&u.name, false), &u.name, &sub, frac, 74.0, |ui| {
                    if u.done {
                        if Btn::new(self.tr("Mở", "Show")).height(32.0).show(ui).clicked() {
                            open_recv_target(&self.st, Some(&u.id));
                        }
                    } else if theme::icon_btn(ui, icons::X, self.tr("Huỷ file này", "Cancel this file"), 32.0, Kind::Ghost).clicked() {
                        remove_upload(&self.st, &u.id);
                    }
                });
            }
        });
    }
}

// ==================================================================== remote

impl QrShareApp {
    /// "This PC" line: caption, big value, buttons at the end.
    fn value_row(&self, ui: &mut Ui, caption: &str, value: &str, dim: bool, buttons: impl FnOnce(&mut Ui)) {
        let p = pal();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 72.0), Sense::hover());
        ui.painter().rect_filled(rect, Rounding::same(10.0), p.soft);
        let x = rect.left() + 16.0;
        ui.painter().text(Pos2::new(x, rect.top() + 19.0), Align2::LEFT_CENTER, caption, medium(12.0), p.muted);
        let long = value.chars().count() > 14;
        ui.painter().with_clip_rect(rect.with_max_x(rect.right() - 92.0)).text(
            Pos2::new(x, rect.top() + 46.0),
            Align2::LEFT_CENTER,
            value,
            semi(if long { 16.0 } else { 25.0 }),
            if dim { p.muted } else { p.text },
        );
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(10.0, 0.0))).layout(Layout::right_to_left(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                buttons(ui);
            },
        );
    }

    fn host_card(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let p = pal();
        ui.horizontal(|ui| {
            ui.set_height(32.0);
            theme::text(ui, self.tr("Cho máy khác vào máy này", "Let others control this PC"), semi(15.0), p.text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::toggle(ui, snap.host_on) {
                    let mut s = self.st.lock().unwrap();
                    s.remote.manually_stopped = snap.host_on;
                    if snap.host_on {
                        s.remote.stop_host();
                    } else {
                        s.remote.ensure_host_started();
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            ui.set_height(28.0);
            let (color, msg) = if !snap.host_on {
                (p.line, self.tr("Đang tắt, không ai vào được", "Off, nobody can connect").to_string())
            } else if snap.connected {
                (p.warn, format!("{} {}", snap.viewer, self.tr("đang điều khiển máy này", "is controlling this PC")))
            } else {
                (p.acc, self.tr("Sẵn sàng. Gửi ID và mật khẩu cho người cần vào", "Ready. Share the ID and password").to_string())
            };
            theme::dot(ui, color);
            let room = if snap.connected { 92.0 } else { 0.0 };
            ui.allocate_ui_with_layout(Vec2::new(ui.available_width() - room, 28.0), Layout::left_to_right(Align::Center), |ui| {
                let r = theme::cut(ui, msg, regular(13.0), if snap.connected { p.text } else { p.muted });
                if snap.connected {
                    r.on_hover_text(format!("{} {} · {:.1} Mbps", snap.fps, self.tr("hình/giây", "fps"), snap.kbps as f32 / 1000.0));
                }
            });
            if snap.connected {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if Btn::new(self.tr("Ngắt", "End")).icon(icons::UNPLUG).kind(Kind::Danger).height(28.0).show(ui).clicked() {
                        if let Some(h) = &self.st.lock().unwrap().remote.host {
                            h.disconnect_active_viewer();
                        }
                    }
                });
            }
        });
        ui.add_space(6.0);

        let (mut copy_id, mut copy_pass, mut renew) = (false, false, false);
        self.value_row(ui, self.tr("ID máy này", "This PC's ID"), &snap.id9, !snap.host_on, |ui| {
            copy_id = theme::copy_btn(ui, "id", self.tr("Copy ID", "Copy ID"), 38.0, Kind::Ghost);
        });
        ui.add_space(2.0);
        let cap = if snap.has_fixed { self.tr("Mật khẩu (cố định)", "Password (fixed)") } else { self.tr("Mật khẩu", "Password") };
        self.value_row(ui, cap, &snap.pass, !snap.host_on, |ui| {
            copy_pass = theme::copy_btn(ui, "pass", self.tr("Copy mật khẩu", "Copy password"), 38.0, Kind::Ghost);
            let tip = if snap.has_fixed {
                self.tr("Bỏ mật khẩu cố định, tạo mật khẩu mới", "Drop the fixed password and create a new one")
            } else {
                self.tr("Tạo mật khẩu mới", "New password")
            };
            renew = theme::icon_btn(ui, icons::REFRESH_CW, tip, 38.0, Kind::Ghost).clicked();
        });
        if copy_id {
            self.copy(&snap.id9, "Đã copy ID", "ID copied");
        }
        if copy_pass {
            self.copy(&snap.pass, "Đã copy mật khẩu", "Password copied");
        }
        if renew {
            self.apply_host_password(None);
            self.say(self.tr("Đã đổi mật khẩu", "Password changed"));
        }

        ui.add_space(6.0);
        let w = ui.available_width();
        if Btn::new(self.tr("Copy cả ID và mật khẩu", "Copy ID and password")).icon(icons::COPY).kind(Kind::Primary).width(w).height(42.0).show(ui).clicked() {
            let both = if self.en {
                format!("QR Share ID: {} | Pass: {}", snap.id9, snap.pass)
            } else {
                format!("QR Share ID: {} | Mật khẩu: {}", snap.id9, snap.pass)
            };
            self.copy(&both, "Đã copy ID và mật khẩu", "ID and password copied");
        }

        // Ghost buttons have 14 px of invisible padding; shift them so the icons line up.
        let foot = Rect::from_min_max(Pos2::new(ui.max_rect().left() - 14.0, ui.max_rect().bottom() - 30.0), ui.max_rect().max + Vec2::new(0.0, 4.0));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(foot), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if Btn::new(self.tr("Cài đặt", "Settings")).icon(icons::SETTINGS).kind(Kind::Ghost).height(34.0).show(ui).clicked() {
                    self.open_settings();
                }
                if Btn::new(self.tr("Nhật ký", "Log")).icon(icons::SCROLL_TEXT).kind(Kind::Ghost).height(34.0).show(ui).clicked() {
                    self.show_logs = true;
                }
            });
        });
    }

    fn partner_card(&mut self, ui: &mut Ui, snap: &UiSnapshot) {
        let p = pal();
        ui.horizontal(|ui| {
            ui.set_height(32.0);
            theme::text(ui, self.tr("Điều khiển máy khác", "Control another PC"), semi(15.0), p.text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if Btn::new(self.tr("Dán ID và mật khẩu", "Paste ID and password")).icon(icons::CLIPBOARD_PASTE).height(32.0).show(ui).clicked() {
                    self.paste_partner(None);
                }
            });
        });
        ui.add_space(6.0);

        let big = FontId::new(17.0, FontFamily::Name("medium".into()));
        theme::text(ui, self.tr("ID máy kia", "Their ID"), medium(12.5), p.muted);
        let (mut paste_id, mut paste_pass) = (false, false);
        let tip = self.tr("Dán", "Paste");
        let id_resp = theme::field(ui, &mut self.partner_id, "123 456 789", false, big.clone(), 34.0, |ui| {
            paste_id = theme::icon_btn(ui, icons::CLIPBOARD_PASTE, tip, 32.0, Kind::Ghost).clicked();
        });
        if id_resp.changed() {
            self.tidy_partner_id(ui.ctx(), id_resp.id);
        }
        if id_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            self.focus_pass_next = true;
        }

        ui.add_space(4.0);
        theme::text(ui, self.tr("Mật khẩu", "Password"), medium(12.5), p.muted);
        let show = self.show_partner_pass;
        let eye_tip = if show { self.tr("Ẩn", "Hide") } else { self.tr("Hiện", "Show") };
        let hint = self.tr("Mật khẩu trên máy kia", "Password on the other PC");
        let mut flip = false;
        let pw_font = if self.partner_pass.is_empty() { regular(14.0) } else { big };
        let pw = theme::field(ui, &mut self.partner_pass, hint, !show, pw_font, 68.0, |ui| {
            paste_pass = theme::icon_btn(ui, icons::CLIPBOARD_PASTE, tip, 32.0, Kind::Ghost).clicked();
            flip = theme::icon_btn(ui, if show { icons::EYE_OFF } else { icons::EYE }, eye_tip, 32.0, Kind::Ghost).clicked();
        });
        if flip {
            self.show_partner_pass = !show;
        }
        if std::mem::take(&mut self.focus_pass_next) {
            pw.request_focus();
        }
        if paste_id {
            self.paste_partner(Some("id"));
        }
        if paste_pass {
            self.paste_partner(Some("pass"));
        }
        let enter = pw.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.set_height(32.0);
            theme::text(ui, self.tr("Chất lượng hình", "Picture quality"), medium(12.5), p.muted);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (name, detail) = preset_label(self.preset, self.en);
                let label = format!("{} · {}", name, detail);
                let before = self.preset;
                theme::drop_down(ui, "main_quality", Btn::new(&label).kind(Kind::Ghost).height(32.0), 260.0, |ui| {
                    for idx in PRESETS {
                        let (name, detail) = preset_label(idx, self.en);
                        if theme::menu_item(ui, if idx == self.preset { icons::CHECK } else { "" }, name, detail) {
                            self.preset = idx;
                            theme::close_menus(ui);
                        }
                    }
                });
                if self.preset != before {
                    let mut s = self.st.lock().unwrap();
                    s.remote.cfg.default_preset = self.preset;
                    s.remote.save_cfg();
                }
            });
        });
        ui.add_space(4.0);
        let w = ui.available_width();
        if Btn::new(self.tr("Kết nối", "Connect")).icon(icons::MOUSE_POINTER_CLICK).kind(Kind::Primary).width(w).height(42.0).show(ui).clicked() || enter {
            self.connect_partner();
        }

        ui.add_space(12.0);
        if snap.recent.is_empty() {
            theme::wrapped(
                ui,
                self.tr("Máy đã từng kết nối sẽ hiện ở đây để bấm lại cho nhanh.", "PCs you have connected to will show up here."),
                regular(12.5),
                p.muted,
            );
            return;
        }
        theme::text(ui, self.tr("Gần đây", "Recent"), medium(12.5), p.muted);
        let mut gone = None;
        egui::ScrollArea::vertical().id_salt("recent").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (id9, label) in &snap.recent {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::click());
                let hot = resp.contains_pointer();
                if hot {
                    ui.painter().rect_filled(rect, Rounding::same(8.0), p.soft);
                }
                theme::icon_at(ui.painter(), Pos2::new(rect.left() + 20.0, rect.center().y), icons::MONITOR, 16.0, p.muted);
                let clip = rect.with_max_x(rect.right() - 150.0);
                ui.painter().with_clip_rect(clip).text(Pos2::new(rect.left() + 40.0, rect.center().y), Align2::LEFT_CENTER, label, medium(13.5), p.text);
                ui.painter().text(Pos2::new(rect.right() - 44.0, rect.center().y), Align2::RIGHT_CENTER, format_id9(id9), regular(12.5), p.muted);
                let x_rect = Rect::from_center_size(Pos2::new(rect.right() - 20.0, rect.center().y), Vec2::splat(30.0));
                let x = ui.interact(x_rect, ui.id().with(("rm", id9)), Sense::click());
                if hot {
                    theme::icon_at(ui.painter(), x_rect.center(), icons::X, 14.0, if x.hovered() { p.text } else { p.muted });
                }
                if x.on_hover_text(self.tr("Xoá khỏi danh sách", "Remove from the list")).clicked() {
                    gone = Some(id9.clone());
                } else if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    self.partner_id = format_id9(id9);
                    self.partner_pass.clear();
                    self.focus_pass_next = true;
                }
            }
        });
        if let Some(id) = gone {
            let mut s = self.st.lock().unwrap();
            s.remote.cfg.remove_peer(&id);
            s.remote.cfg_mtime = RemoteConfig::mtime();
        }
    }

    /// Keeps the ID as "123 456 789" while typing and understands a pasted "ID ... | Pass ...".
    fn tidy_partner_id(&mut self, ctx: &egui::Context, field: egui::Id) {
        let raw = self.partner_id.clone();
        if raw.chars().any(|c| c.is_alphabetic()) || raw.chars().filter(|c| c.is_ascii_digit()).count() > 9 {
            let (id, pass) = parse_smart_credentials(&raw);
            if let Some(id) = id {
                self.partner_id = format_id9(&id);
                if let Some(pw) = pass {
                    self.partner_pass = pw;
                }
                self.focus_pass_next = self.partner_pass.is_empty();
                return;
            }
        }
        let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).take(9).collect();
        let nice = digits.as_bytes().chunks(3).map(|c| std::str::from_utf8(c).unwrap_or("")).collect::<Vec<_>>().join(" ");
        if nice == raw {
            return;
        }
        // Keep the text cursor behind the same digit although spaces moved.
        if let Some(mut state) = egui::TextEdit::load_state(ctx, field) {
            if let Some(r) = state.cursor.char_range() {
                let before = raw.chars().take(r.primary.index).filter(|c| c.is_ascii_digit()).count().min(digits.len());
                let at = before + before.saturating_sub(1) / 3;
                state.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(at))));
                state.store(ctx, field);
            }
        }
        self.partner_id = nice;
    }
}

// ==================================================================== dialogs

impl QrShareApp {
    fn open_settings(&mut self) {
        let s = self.st.lock().unwrap();
        let c = &s.remote.cfg;
        let fixed = c.fixed_password.clone().unwrap_or_default();
        self.settings = Some(SettingsForm {
            use_fixed: !fixed.trim().is_empty(),
            fixed_pass: fixed,
            show_pass: false,
            auto_host: c.auto_host,
            run_as_admin: c.run_as_admin,
            advanced: !c.custom_server_url.is_empty() || c.host_udp_port != 0,
            server_url: c.custom_server_url.clone(),
            udp_port: if c.host_udp_port == 0 { String::new() } else { c.host_udp_port.to_string() },
        });
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut f) = self.settings.take() else { return };
        let p = pal();
        let en = self.en;
        let tr = |vi: &'static str, e: &'static str| if en { e } else { vi };
        let (mut save, mut cancel, mut admin) = (false, false, false);
        let elevated = crate::is_elevated();
        let dismissed = theme::dialog(ctx, "settings", 440.0, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            theme::text(ui, tr("Cài đặt điều khiển từ xa", "Remote control settings"), semi(17.0), p.text);
            theme::toggle_row(ui, &mut f.use_fixed, tr("Dùng mật khẩu cố định", "Use a fixed password"), tr("Để vào lại máy này lúc nào cũng được, không phải hỏi mật khẩu mới", "Get back into this PC any time without asking for a new password"));
            if f.use_fixed {
                let show = f.show_pass;
                let hint = tr("Ít nhất 6 ký tự", "At least 6 characters");
                let mut flip = false;
                theme::field(ui, &mut f.fixed_pass, hint, !show, regular(15.0), 34.0, |ui| {
                    flip = theme::icon_btn(ui, if show { icons::EYE_OFF } else { icons::EYE }, "", 32.0, Kind::Ghost).clicked();
                });
                f.show_pass ^= flip;
            }
            theme::toggle_row(ui, &mut f.auto_host, tr("Mở QR Share là cho vào luôn", "Accept connections as soon as QR Share starts"), "");
            ui.horizontal(|ui| {
                let w = ui.available_width() - 130.0;
                ui.allocate_ui(Vec2::new(w, 0.0), |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        theme::text(ui, tr("Quyền Admin", "Administrator rights"), medium(13.5), p.text);
                        theme::wrapped(ui, tr("Cần để người điều khiển bấm được vào Task Manager, trình cài đặt...", "Needed so the other side can click Task Manager, installers..."), regular(12.0), p.muted);
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if elevated {
                        theme::text(ui, tr("Đang bật", "On"), medium(13.0), p.acc);
                    } else {
                        admin = Btn::new(tr("Mở lại", "Restart")).icon(icons::SHIELD).show(ui).clicked();
                    }
                });
            });
            theme::toggle_row(ui, &mut f.run_as_admin, tr("Lần nào mở cũng chạy quyền Admin", "Always start with administrator rights"), tr("Windows chỉ hỏi một lần khi bật. Chuột không bị chặn khi gặp cửa sổ quyền Admin.", "Windows asks only once, now. Windows of administrators no longer block the mouse."));
            let chevron = if f.advanced { icons::CHEVRON_UP } else { icons::CHEVRON_DOWN };
            if Btn::new(tr("Nâng cao", "Advanced")).trailing(chevron).kind(Kind::Ghost).height(32.0).show(ui).clicked() {
                f.advanced = !f.advanced;
            }
            if f.advanced {
                theme::text(ui, tr("Máy chủ trung gian riêng (để trống là tự động)", "Own relay server (empty = automatic)"), medium(12.5), p.muted);
                theme::field(ui, &mut f.server_url, "http://1.2.3.4:19500", false, regular(14.0), 0.0, |_| {});
                theme::text(ui, tr("Cổng UDP cố định (để trống là tự động)", "Fixed UDP port (empty = automatic)"), medium(12.5), p.muted);
                theme::field(ui, &mut f.udp_port, "0", false, regular(14.0), 0.0, |_| {});
            }
            ui.add_space(4.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                save = Btn::new(tr("Lưu", "Save")).kind(Kind::Primary).width(96.0).show(ui).clicked();
                cancel = Btn::new(tr("Huỷ", "Cancel")).width(80.0).show(ui).clicked();
            });
        });
        if admin {
            if restart_as_admin() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.say(self.tr("Chưa cấp quyền Admin", "Administrator rights were not granted"));
            }
        }
        if save {
            let pw = f.fixed_pass.trim().to_string();
            let url = f.server_url.trim().to_string();
            let port = f.udp_port.trim();
            let bad = if f.use_fixed && pw.chars().count() < 6 {
                Some(self.tr("Mật khẩu cố định cần ít nhất 6 ký tự", "The fixed password needs at least 6 characters"))
            } else if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
                Some(self.tr("Địa chỉ máy chủ phải bắt đầu bằng http:// hoặc https://", "The server address must start with http:// or https://"))
            } else if !port.is_empty() && port.parse::<u16>().is_err() {
                Some(self.tr("Cổng UDP là số từ 0 đến 65535", "The UDP port is a number from 0 to 65535"))
            } else {
                None
            };
            if let Some(m) = bad {
                self.say(m);
                self.settings = Some(f);
                return;
            }
            let turn_on = {
                let mut s = self.st.lock().unwrap();
                let c = &mut s.remote.cfg;
                let on = f.run_as_admin && !c.run_as_admin;
                if !f.run_as_admin {
                    crate::admin::drop_task(c);
                }
                c.run_as_admin = f.run_as_admin;
                on
            };
            let had_fixed = {
                let mut s = self.st.lock().unwrap();
                s.remote.cfg.auto_host = f.auto_host;
                s.remote.cfg.custom_server_url = url;
                s.remote.cfg.host_udp_port = port.parse().unwrap_or(0);
                s.remote.cfg.fixed_password.is_some()
            };
            if f.use_fixed {
                self.apply_host_password(Some(pw));
            } else if had_fixed {
                self.apply_host_password(None); // the old fixed password must stop working
            } else {
                let mut s = self.st.lock().unwrap();
                s.remote.save_cfg();
                s.remote.push_to_host();
            }
            if turn_on && elevated {
                let ok = crate::admin::keep_task(&mut self.st.lock().unwrap().remote.cfg);
                if !ok {
                    self.say(self.tr("Đã lưu, nhưng mỗi lần mở Windows sẽ hỏi quyền Admin", "Saved, but Windows will ask for administrator rights at every start"));
                    return;
                }
            } else if turn_on {
                // The copy that starts now has the rights to register itself for next time.
                if restart_as_admin() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    let mut s = self.st.lock().unwrap();
                    s.remote.cfg.run_as_admin = false;
                    s.remote.save_cfg();
                    drop(s);
                    self.say(self.tr("Chưa cấp quyền Admin", "Administrator rights were not granted"));
                }
                return;
            }
            self.say(self.tr("Đã lưu", "Saved"));
            return;
        }
        if !(cancel || dismissed || admin) {
            self.settings = Some(f);
        }
    }

    fn logs_dialog(&mut self, ctx: &egui::Context, logs: &[String]) {
        let p = pal();
        let (mut close, mut copy) = (false, false);
        let empty = self.tr("Chưa có gì.", "Nothing yet.");
        let dismissed = theme::dialog(ctx, "logs", 560.0, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            theme::text(ui, self.tr("Nhật ký kết nối", "Connection log"), semi(17.0), p.text);
            Frame::none().fill(p.soft).rounding(Rounding::same(10.0)).inner_margin(Margin::same(12.0)).show(ui, |ui| {
                egui::ScrollArea::vertical().stick_to_bottom(true).max_height(280.0).min_scrolled_height(280.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let all = if logs.is_empty() { empty.to_string() } else { logs.join("\n") };
                    ui.add(egui::Label::new(RichText::new(all).font(FontId::monospace(12.0)).color(p.text)).wrap().selectable(true));
                });
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = Btn::new(self.tr("Đóng", "Close")).kind(Kind::Primary).width(96.0).show(ui).clicked();
                copy = !logs.is_empty() && Btn::new(self.tr("Copy", "Copy")).icon(icons::COPY).show(ui).clicked();
            });
        });
        if copy {
            self.copy(&logs.join("\r\n"), "Đã copy nhật ký", "Log copied");
        }
        if close || dismissed {
            self.show_logs = false;
        }
    }
}

// ==================================================================== helpers

fn dashed(painter: &egui::Painter, r: Rect, stroke: Stroke) {
    // Rounded corners as short arcs, then dashes along all four sides.
    let rad = 12.0;
    let arc = |cx: f32, cy: f32, from: f32| -> Vec<Pos2> {
        (0..=6).map(|i| (from + i as f32 * 15.0).to_radians()).map(|a| Pos2::new(cx + rad * a.cos(), cy + rad * a.sin())).collect()
    };
    let mut path = arc(r.right() - rad, r.top() + rad, -90.0);
    path.extend(arc(r.right() - rad, r.bottom() - rad, 0.0));
    path.extend(arc(r.left() + rad, r.bottom() - rad, 90.0));
    path.extend(arc(r.left() + rad, r.top() + rad, 180.0));
    path.push(path[0]);
    painter.extend(egui::Shape::dashed_line(&path, stroke, 7.0, 5.0));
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
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() && ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()) => ext.to_ascii_uppercase(),
        _ => "FILE".to_string(),
    }
}
