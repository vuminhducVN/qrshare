//! Shared look of the main window and the remote window: palette, fonts, window frame, widgets.
use crate::icons;
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Frame, Margin, Pos2,
    Rect, Response, Rounding, Sense, Stroke, Ui, Vec2, ViewportCommand,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy)]
pub struct Pal {
    pub bg: Color32,
    pub card: Color32,
    pub soft: Color32,
    pub hover: Color32,
    pub line: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub acc: Color32,
    pub on_acc: Color32,
    pub tint: Color32,
    pub warn: Color32,
    pub err: Color32,
}

const fn c(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const DARK: Pal = Pal {
    bg: c(0x131614),
    card: c(0x1b1f1c),
    soft: c(0x272c28),
    hover: c(0x323833),
    line: c(0x303631),
    text: c(0xe9ede9),
    muted: c(0x98a29a),
    acc: c(0x5fd0a4),
    on_acc: c(0x0b2419),
    tint: c(0x1c3a2e),
    warn: c(0xe2b053),
    err: c(0xff8a80),
};
const LIGHT: Pal = Pal {
    bg: c(0xf3f4f1),
    card: c(0xffffff),
    soft: c(0xe9ebe6),
    hover: c(0xdde0d9),
    line: c(0xd9dcd4),
    text: c(0x1c211d),
    muted: c(0x5f6760),
    acc: c(0x0b6b50),
    on_acc: c(0xffffff),
    tint: c(0xdcefe6),
    warn: c(0x8a5706),
    err: c(0xb3261e),
};

static IS_DARK: AtomicBool = AtomicBool::new(true);

pub fn is_dark() -> bool {
    IS_DARK.load(Ordering::Relaxed)
}

pub fn pal() -> Pal {
    if is_dark() { DARK } else { LIGHT }
}

pub fn semi(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semi".into()))
}
pub fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("medium".into()))
}
pub fn regular(size: f32) -> FontId {
    FontId::proportional(size)
}
pub fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icon".into()))
}

/// Reads the saved light/dark choice and sets up fonts and colours.
pub fn install(ctx: &egui::Context) {
    let light = std::fs::read_to_string(crate::data_dir().join("theme.txt")).is_ok_and(|s| s.trim() == "light");
    IS_DARK.store(!light, Ordering::Relaxed);
    ctx.set_fonts(fonts(false));
    apply_colors(ctx);
}

pub fn toggle_dark(ctx: &egui::Context) {
    let dark = !is_dark();
    IS_DARK.store(dark, Ordering::Relaxed);
    let _ = std::fs::write(crate::data_dir().join("theme.txt"), if dark { "dark" } else { "light" });
    apply_colors(ctx);
}

fn fonts(with_cjk: bool) -> FontDefinitions {
    let mut f = FontDefinitions::default();
    let mut add = |name: &str, data: FontData| {
        f.font_data.insert(name.to_owned(), data);
    };
    add("bvp", FontData::from_static(include_bytes!("../res/fonts/BeVietnamPro-Regular.ttf")));
    add("bvp-m", FontData::from_static(include_bytes!("../res/fonts/BeVietnamPro-Medium.ttf")));
    add("bvp-s", FontData::from_static(include_bytes!("../res/fonts/BeVietnamPro-SemiBold.ttf")));
    add(
        "icons",
        FontData::from_static(include_bytes!("../res/fonts/lucide.ttf")).tweak(FontTweak { y_offset_factor: 0.0, ..Default::default() }),
    );
    // File names can be in any script.
    let mut fallback = Vec::new();
    let mut system = vec![("segoe", "segoeui.ttf")];
    if with_cjk {
        system.extend([("cjk", "msyh.ttc"), ("korean", "malgun.ttf")]);
    }
    for (name, file) in system {
        if let Ok(d) = std::fs::read(format!("C:\\Windows\\Fonts\\{}", file)) {
            f.font_data.insert(name.to_owned(), FontData::from_owned(d));
            fallback.push(name.to_owned());
        }
    }
    let base = f.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut family = |fam: FontFamily, first: &str| {
        let mut list = vec![first.to_owned()];
        list.extend(fallback.iter().cloned());
        list.extend(base.iter().cloned());
        f.families.insert(fam, list);
    };
    family(FontFamily::Proportional, "bvp");
    family(FontFamily::Name("medium".into()), "bvp-m");
    family(FontFamily::Name("semi".into()), "bvp-s");
    f.families.insert(FontFamily::Name("icon".into()), vec!["icons".to_owned(), "bvp".to_owned()]);
    f
}

/// Loads the big Chinese/Japanese/Korean fonts only once such a file name shows up.
pub fn ensure_script(ctx: &egui::Context, text: &str) {
    static LOADED: AtomicBool = AtomicBool::new(false);
    if text.chars().any(|c| ('\u{2E80}'..'\u{E000}').contains(&c) || ('\u{F900}'..'\u{FB00}').contains(&c))
        && !LOADED.swap(true, Ordering::Relaxed)
    {
        ctx.set_fonts(fonts(true));
    }
}

fn apply_colors(ctx: &egui::Context) {
    let p = pal();
    let mut v = if is_dark() { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.override_text_color = Some(p.text);
    v.window_fill = p.card;
    v.panel_fill = p.bg;
    v.extreme_bg_color = p.soft;
    v.faint_bg_color = p.soft;
    v.window_stroke = Stroke::new(1.0_f32, p.line);
    v.window_rounding = Rounding::same(12.0);
    v.menu_rounding = Rounding::same(10.0);
    v.popup_shadow = egui::epaint::Shadow { offset: Vec2::new(0.0, 6.0), blur: 20.0, spread: 0.0, color: Color32::from_black_alpha(70) };
    v.window_shadow = v.popup_shadow;
    v.selection.bg_fill = p.acc.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0_f32, p.acc);
    v.hyperlink_color = p.acc;
    for (w, fill) in [
        (&mut v.widgets.inactive, p.soft),
        (&mut v.widgets.hovered, p.hover),
        (&mut v.widgets.active, p.hover),
        (&mut v.widgets.open, p.hover),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::NONE;
        w.fg_stroke = Stroke::new(1.0_f32, p.text);
        w.rounding = Rounding::same(8.0);
        w.expansion = 0.0;
    }
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.line);
    for t in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.set_visuals_of(t, v.clone());
        ctx.style_mut_of(t, |s| {
            s.interaction.selectable_labels = false;
            s.spacing.item_spacing = Vec2::new(8.0, 6.0);
            s.spacing.scroll.bar_width = 8.0;
            s.animation_time = 0.12;
        });
    }
}

// ---------------------------------------------------------------- text

pub fn text(ui: &mut Ui, s: impl Into<String>, font: FontId, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(s).font(font).color(color)))
}

pub fn wrapped(ui: &mut Ui, s: impl Into<String>, font: FontId, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(s).font(font).color(color)).wrap())
}

pub fn cut(ui: &mut Ui, s: impl Into<String>, font: FontId, color: Color32) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(s).font(font).color(color)).truncate())
}

pub fn icon_at(p: &egui::Painter, center: Pos2, icon: &str, size: f32, color: Color32) {
    p.text(center, Align2::CENTER_CENTER, icon, icon_font(size), color);
}

// ---------------------------------------------------------------- buttons

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Soft,
    /// No background until hovered.
    Ghost,
    Danger,
}

pub struct Btn<'a> {
    label: &'a str,
    icon: Option<&'a str>,
    trailing: Option<&'a str>,
    kind: Kind,
    height: f32,
    width: Option<f32>,
    enabled: bool,
    selected: bool,
}

impl<'a> Btn<'a> {
    pub fn new(label: &'a str) -> Self {
        Self { label, icon: None, trailing: None, kind: Kind::Soft, height: 36.0, width: None, enabled: true, selected: false }
    }
    pub fn icon(mut self, i: &'a str) -> Self {
        self.icon = Some(i);
        self
    }
    pub fn trailing(mut self, i: &'a str) -> Self {
        self.trailing = Some(i);
        self
    }
    pub fn kind(mut self, k: Kind) -> Self {
        self.kind = k;
        self
    }
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }
    pub fn width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }
    pub fn enabled(mut self, e: bool) -> Self {
        self.enabled = e;
        self
    }
    pub fn selected(mut self, s: bool) -> Self {
        self.selected = s;
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        let p = pal();
        let small = self.height < 34.0;
        let font = match self.kind {
            Kind::Primary | Kind::Danger => semi(if small { 12.5 } else { 13.5 }),
            _ => medium(if small { 12.5 } else { 13.5 }),
        };
        let icon_size = if small { 14.0 } else { 16.0 };
        let galley = ui.painter().layout_no_wrap(self.label.to_owned(), font, Color32::PLACEHOLDER);
        let gap = if self.label.is_empty() { 0.0 } else { 7.0 };
        let extra = |i: Option<&str>| if i.is_some() { icon_size + gap } else { 0.0 };
        let content = galley.size().x + extra(self.icon) + extra(self.trailing);
        let pad = if self.label.is_empty() { (self.height - icon_size) / 2.0 } else if small { 10.0 } else { 14.0 };
        let w = self.width.unwrap_or(content + pad * 2.0);
        let sense = if self.enabled { Sense::click() } else { Sense::hover() };
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, self.height), sense);
        if !ui.is_rect_visible(rect) {
            return resp;
        }
        let hot = self.enabled && resp.hovered();
        let (mut fill, mut fg) = match self.kind {
            Kind::Primary => (p.acc, p.on_acc),
            Kind::Danger => (p.err, if is_dark() { c(0x3a0d08) } else { Color32::WHITE }),
            Kind::Soft => (if hot { p.hover } else { p.soft }, p.text),
            Kind::Ghost => (if hot { p.soft } else { Color32::TRANSPARENT }, if hot || self.selected { p.text } else { p.muted }),
        };
        if self.selected {
            fill = p.soft;
        }
        if hot && matches!(self.kind, Kind::Primary | Kind::Danger) {
            fill = fill.lerp_to_gamma(if is_dark() { Color32::WHITE } else { Color32::BLACK }, 0.12);
        }
        if !self.enabled {
            fill = fill.gamma_multiply(0.5);
            fg = fg.gamma_multiply(0.5);
        }
        let paint = ui.painter();
        paint.rect_filled(rect, Rounding::same(8.0), fill);
        if resp.has_focus() {
            paint.rect_stroke(rect.expand(1.0), Rounding::same(9.0), Stroke::new(1.5_f32, p.acc));
        }
        let mut x = rect.center().x - content / 2.0;
        let y = rect.center().y + if resp.is_pointer_button_down_on() { 1.0 } else { 0.0 };
        if let Some(i) = self.icon {
            icon_at(paint, Pos2::new(x + icon_size / 2.0, y), i, icon_size, fg);
            x += icon_size + gap;
        }
        let tw = galley.size().x;
        paint.galley(Pos2::new(x, y - galley.size().y / 2.0), galley, fg);
        if let Some(i) = self.trailing {
            icon_at(paint, Pos2::new(x + tw + gap + icon_size / 2.0, y), i, icon_size, fg);
        }
        if self.enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
    }
}

pub fn icon_btn(ui: &mut Ui, icon: &str, tip: &str, size: f32, kind: Kind) -> Response {
    let r = Btn::new("").icon(icon).kind(kind).height(size).width(size).show(ui);
    if tip.is_empty() { r } else { r.on_hover_text(tip) }
}

/// Copy button that turns into a tick for a moment. Returns true when clicked.
pub fn copy_btn(ui: &mut Ui, id: &str, tip: &str, size: f32, kind: Kind) -> bool {
    let id = ui.id().with(("copied", id));
    let now = ui.input(|i| i.time);
    let done = ui.data(|d| d.get_temp::<f64>(id)).is_some_and(|t| now - t < 1.4);
    if done {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
    let r = icon_btn(ui, if done { icons::CHECK } else { icons::COPY }, tip, size, kind);
    if r.clicked() {
        ui.data_mut(|d| d.insert_temp(id, now));
    }
    r.clicked()
}

pub fn toggle(ui: &mut Ui, on: bool) -> bool {
    let p = pal();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(42.0, 24.0), Sense::click());
    let t = ui.ctx().animate_bool(resp.id, on);
    let paint = ui.painter();
    paint.rect_filled(rect, Rounding::same(12.0), p.hover.lerp_to_gamma(p.acc, t));
    let x = egui::lerp(rect.left() + 12.0..=rect.right() - 12.0, t);
    paint.circle_filled(Pos2::new(x, rect.center().y), 9.0, if on { p.on_acc } else { p.text });
    if resp.has_focus() {
        paint.rect_stroke(rect.expand(2.0), Rounding::same(14.0), Stroke::new(1.5_f32, p.acc));
    }
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// Label on the left, switch on the right, the whole line is clickable.
pub fn toggle_row(ui: &mut Ui, on: &mut bool, label: &str, note: &str) {
    ui.horizontal(|ui| {
        let w = ui.available_width() - 54.0;
        ui.allocate_ui(Vec2::new(w, 0.0), |ui| {
            ui.vertical(|ui| {
                ui.set_width(w);
                ui.spacing_mut().item_spacing.y = 1.0;
                wrapped(ui, label, medium(13.5), pal().text);
                if !note.is_empty() {
                    wrapped(ui, note, regular(12.0), pal().muted);
                }
            });
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if toggle(ui, *on) {
                *on = !*on;
            }
        });
    });
}

/// Equal-width switch between a few choices. Returns the clicked index.
pub fn segmented(ui: &mut Ui, width: f32, height: f32, items: &[(&str, &str)], active: usize) -> Option<usize> {
    let p = pal();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(9.0), p.soft);
    let inner = rect.shrink(3.0);
    let w = inner.width() / items.len() as f32;
    let mut hit = None;
    for (i, (icon, label)) in items.iter().enumerate() {
        let r = Rect::from_min_size(inner.min + Vec2::new(w * i as f32, 0.0), Vec2::new(w, inner.height()));
        let resp = ui.interact(r, ui.id().with(("seg", *label, i)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let on = i == active;
        if on {
            ui.painter().rect_filled(r, Rounding::same(7.0), if is_dark() { p.hover.lerp_to_gamma(p.text, 0.08) } else { p.card });
        }
        let fg = if on || resp.hovered() { p.text } else { p.muted };
        let galley = ui.painter().layout_no_wrap((*label).to_owned(), if on { semi(13.0) } else { medium(13.0) }, fg);
        let iw = if icon.is_empty() { 0.0 } else { 22.0 };
        let x = r.center().x - (galley.size().x + iw) / 2.0;
        if !icon.is_empty() {
            icon_at(ui.painter(), Pos2::new(x + 7.5, r.center().y), icon, 15.0, fg);
        }
        let y = r.center().y - galley.size().y / 2.0;
        ui.painter().galley(Pos2::new(x + iw, y), galley, fg);
        if resp.clicked() {
            hit = Some(i);
        }
    }
    hit
}

// ---------------------------------------------------------------- inputs & containers

/// Text field with room for small buttons at its right end.
pub fn field(
    ui: &mut Ui,
    value: &mut String,
    hint: &str,
    password: bool,
    font: FontId,
    trailing: f32,
    buttons: impl FnOnce(&mut Ui),
) -> Response {
    let p = pal();
    let w = ui.available_width();
    let (rect, bg) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::click());
    ui.painter().rect_filled(rect, Rounding::same(8.0), p.soft);
    let text_rect = Rect::from_min_max(rect.min + Vec2::new(12.0, 0.0), rect.max - Vec2::new(trailing + 8.0, 0.0));
    let resp = ui.put(
        text_rect,
        egui::TextEdit::singleline(value)
            .password(password)
            .font(font.clone())
            .hint_text(egui::RichText::new(hint).font(font).color(p.muted.gamma_multiply(0.7)))
            .frame(false)
            .margin(Margin::ZERO)
            .vertical_align(egui::Align::Center)
            .min_size(Vec2::new(0.0, 40.0))
            .desired_width(text_rect.width()),
    );
    if bg.clicked() {
        resp.request_focus();
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(rect, Rounding::same(8.0), Stroke::new(1.5_f32, p.acc));
    }
    if trailing > 0.0 {
        let r = Rect::from_min_max(Pos2::new(rect.right() - trailing - 4.0, rect.top()), rect.max - Vec2::new(4.0, 0.0));
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(r).layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                buttons(ui);
            },
        );
    }
    resp
}

pub fn card<R>(ui: &mut Ui, size: Vec2, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = pal();
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(rect, Rounding::same(12.0), p.card, Stroke::new(1.0_f32, p.line));
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(18.0, 16.0))).layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing.x = 8.0;
    add(&mut child)
}

pub fn dot(ui: &mut Ui, color: Color32) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(9.0, 8.0), Sense::hover());
    ui.painter().circle_filled(r.center(), 4.0, color);
}

pub fn logo(ui: &mut Ui, size: f32) {
    let p = pal();
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let paint = ui.painter();
    paint.rect_filled(rect, Rounding::same(size * 0.26), p.acc);
    let u = size / 10.0;
    let sq = |x: f32, y: f32, s: f32| Rect::from_min_size(rect.min + Vec2::new(x * u, y * u), Vec2::splat(s * u));
    for (x, y) in [(1.9, 1.9), (5.5, 1.9), (1.9, 5.5)] {
        paint.rect_filled(sq(x, y, 2.6), Rounding::same(u * 0.5), p.on_acc);
    }
    for (x, y) in [(5.5, 5.5), (7.0, 7.0)] {
        paint.rect_filled(sq(x, y, 1.1), Rounding::same(u * 0.25), p.on_acc);
    }
}

/// Dims the window and shows a centred dialog. Returns true if the user clicked beside it or pressed Esc.
pub fn dialog(ctx: &egui::Context, id: &str, width: f32, add: impl FnOnce(&mut Ui)) -> bool {
    let screen = ctx.screen_rect();
    let mut dismissed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    egui::Area::new(egui::Id::new((id, "dim"))).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
        let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
        ui.painter().rect_filled(r, Rounding::ZERO, Color32::from_black_alpha(130));
        dismissed |= resp.clicked();
    });
    egui::Area::new(egui::Id::new(id)).order(egui::Order::Foreground).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
        let p = pal();
        Frame::none().fill(p.card).stroke(Stroke::new(1.0_f32, p.line)).rounding(Rounding::same(14.0)).inner_margin(Margin::same(22.0)).show(
            ui,
            |ui| {
                ui.set_width(width);
                add(ui)
            },
        );
    });
    dismissed
}

// ---------------------------------------------------------------- window frame

pub fn icon_data() -> egui::IconData {
    egui::IconData { rgba: include_bytes!("../res/icon64.rgba").to_vec(), width: 64, height: 64 }
}

/// Native handle of the window that is being created.
pub fn window_handle(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

/// Rounded corners and shadow for our frameless windows (Windows 11; ignored elsewhere).
pub fn polish_window(hwnd: isize, min: (i32, i32)) {
    native_edges(hwnd, min);
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
    use windows::Win32::UI::Controls::MARGINS;
    let h = HWND(hwnd as *mut _);
    unsafe {
        let round = 2u32; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, 4);
        let _ = DwmExtendFrameIntoClientArea(h, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 1 });
    }
}

/// The one bar on top: content on the left, minimise / maximise / close on the right, drag to move.
pub fn window_bar(ctx: &egui::Context, height: f32, add: impl FnOnce(&mut Ui)) {
    let p = pal();
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    egui::TopBottomPanel::top("window_bar").exact_height(height).show_separator_line(false).frame(Frame::none().fill(p.card)).show(ctx, |ui| {
        let rect = ui.max_rect();
        ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0_f32, p.line));
        let drag = ui.interact(rect, ui.id().with("drag"), Sense::click_and_drag());
        if drag.double_clicked() {
            ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        } else if drag.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        const BW: f32 = 46.0;
        for (i, name) in ["close", "max", "min"].iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(rect.right() - BW * (i as f32 + 1.0), rect.top()), Vec2::new(BW, height - 1.0));
            let resp = ui.interact(r, ui.id().with(*name), Sense::click());
            let mut fg = p.text;
            if resp.hovered() {
                let close = *name == "close";
                ui.painter().rect_filled(r, Rounding::ZERO, if close { c(0xc42b1c) } else { p.soft });
                if close {
                    fg = Color32::WHITE;
                }
            }
            let (m, s) = (r.center(), Stroke::new(1.1_f32, fg));
            let paint = ui.painter();
            match *name {
                "close" => {
                    paint.line_segment([m + Vec2::new(-5.0, -5.0), m + Vec2::new(5.0, 5.0)], s);
                    paint.line_segment([m + Vec2::new(5.0, -5.0), m + Vec2::new(-5.0, 5.0)], s);
                }
                "max" if maximized => {
                    paint.rect_stroke(Rect::from_center_size(m + Vec2::new(-1.0, 1.0), Vec2::splat(8.0)), Rounding::same(1.0), s);
                    paint.line_segment([m + Vec2::new(-2.5, -5.0), m + Vec2::new(5.0, -5.0)], s);
                    paint.line_segment([m + Vec2::new(5.0, -5.0), m + Vec2::new(5.0, 2.5)], s);
                }
                "max" => {
                    paint.rect_stroke(Rect::from_center_size(m, Vec2::splat(10.0)), Rounding::same(1.5), s);
                }
                _ => {
                    paint.line_segment([m + Vec2::new(-5.0, 0.0), m + Vec2::new(5.0, 0.0)], s);
                }
            }
            if resp.clicked() {
                ctx.send_viewport_cmd(match *name {
                    "close" => ViewportCommand::Close,
                    "max" => ViewportCommand::Maximized(!maximized),
                    _ => ViewportCommand::Minimized(true),
                });
            }
        }
        let inner = Rect::from_min_max(rect.min + Vec2::new(16.0, 0.0), Pos2::new(rect.right() - BW * 3.0 - 8.0, rect.bottom()));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center)), add);
    });
}

/// Our windows have no system frame, so tell Windows where the edges are. It then does the rest
/// itself: pointer shapes, resizing, snapping. (Asking the UI library to start a resize hands wrong
/// coordinates to Windows and the window jumps to its smallest size.)
/// Files dropped on the window while QR Share runs with administrator rights.
static DROPPED: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

pub fn take_dropped() -> Vec<std::path::PathBuf> {
    DROPPED.lock().map(|mut d| std::mem::take(&mut *d)).unwrap_or_default()
}

/// The modern way of dropping files never reaches a program with more rights than Explorer. The old
/// message does, once it is allowed through.
unsafe fn accept_old_style_drops(h: windows::Win32::Foundation::HWND) {
    use windows::Win32::UI::Shell::DragAcceptFiles;
    use windows::Win32::UI::WindowsAndMessaging::{ChangeWindowMessageFilterEx, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES};
    const WM_COPYGLOBALDATA: u32 = 0x49;
    for m in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
        let _ = ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, None);
    }
    DragAcceptFiles(h, true);
}

unsafe fn collect_drop(h: windows::Win32::Foundation::HWND, w: windows::Win32::Foundation::WPARAM) {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
    let drop = HDROP(w.0 as *mut _);
    let mut files = Vec::new();
    for i in 0..DragQueryFileW(drop, u32::MAX, None) {
        let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
        let n = DragQueryFileW(drop, i, Some(&mut name)) as usize;
        files.push(std::path::PathBuf::from(std::ffi::OsString::from_wide(&name[..n])));
    }
    DragFinish(drop);
    if let Ok(mut d) = DROPPED.lock() {
        d.extend(files);
    }
    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(h, None, false); // wake the UI up
}

fn native_edges(hwnd: isize, min: (i32, i32)) {
    use std::sync::atomic::AtomicIsize;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::*;
    static NEXT: AtomicIsize = AtomicIsize::new(0);
    static MIN_W: AtomicIsize = AtomicIsize::new(0);
    static MIN_H: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let next: WNDPROC = std::mem::transmute(NEXT.load(Ordering::Relaxed));
        if msg == WM_DROPFILES {
            collect_drop(h, w);
            return LRESULT(0);
        }
        if msg == WM_GETMINMAXINFO {
            // Smallest size for the monitor the window is on now. The UI library fixes it in pixels
            // once, which is wrong as soon as the window moves to a monitor with another scale.
            let r = CallWindowProcW(next, h, msg, w, l);
            let dpi = GetDpiForWindow(h).max(96) as i32;
            let info = &mut *(l.0 as *mut MINMAXINFO);
            info.ptMinTrackSize.x = MIN_W.load(Ordering::Relaxed) as i32 * dpi / 96;
            info.ptMinTrackSize.y = MIN_H.load(Ordering::Relaxed) as i32 * dpi / 96;
            return r;
        }
        if msg == WM_NCHITTEST && !IsZoomed(h).as_bool() {
            let mut r = RECT::default();
            // In full screen the window has no size box and must not be resized by its edges.
            let framed = GetWindowLongW(h, GWL_STYLE) as u32 & WS_THICKFRAME.0 != 0;
            if framed && GetWindowRect(h, &mut r).is_ok() && !covers_monitor(h, &r) {
                let (x, y) = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
                if let Some(hit) = edge_at(x - r.left, y - r.top, r.right - r.left, r.bottom - r.top, GetDpiForWindow(h).max(96)) {
                    return LRESULT(hit as isize);
                }
            }
        }
        CallWindowProcW(next, h, msg, w, l)
    }

    if hwnd != 0 {
        unsafe {
            let h = HWND(hwnd as *mut _);
            MIN_W.store(min.0 as isize, Ordering::Relaxed);
            MIN_H.store(min.1 as isize, Ordering::Relaxed);
            NEXT.store(GetWindowLongPtrW(h, GWLP_WNDPROC), Ordering::Relaxed);
            SetWindowLongPtrW(h, GWLP_WNDPROC, proc as *const () as isize);
            if crate::is_elevated() {
                accept_old_style_drops(h);
            }
        }
    }
}

fn covers_monitor(h: windows::Win32::Foundation::HWND, r: &windows::Win32::Foundation::RECT) -> bool {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    let mut m = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut m) }.as_bool()
        && (r.left, r.top, r.right, r.bottom) == (m.rcMonitor.left, m.rcMonitor.top, m.rcMonitor.right, m.rcMonitor.bottom)
}

/// Which HT* code a point (relative to the window) belongs to; `None` = inside.
fn edge_at(x: i32, y: i32, w: i32, h: i32, dpi: u32) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let px = |v: i32| v * dpi as i32 / 96;
    let (edge, corner) = (px(6), px(14));
    if x < 0 || y < 0 || x >= w || y >= h {
        return None;
    }
    let (l, r, t, b) = (x < edge, x >= w - edge, y < edge, y >= h - edge);
    if !(l || r || t || b) {
        return None;
    }
    let (near_l, near_r, near_t, near_b) = (x < corner, x >= w - corner, y < corner, y >= h - corner);
    Some(match () {
        _ if near_t && near_l => HTTOPLEFT,
        _ if near_t && near_r => HTTOPRIGHT,
        _ if near_b && near_l => HTBOTTOMLEFT,
        _ if near_b && near_r => HTBOTTOMRIGHT,
        _ if l => HTLEFT,
        _ if r => HTRIGHT,
        _ if t => HTTOP,
        _ => HTBOTTOM,
    })
}

// ---------------------------------------------------------------- drop-down menus

/// Button that opens a menu below it; stays open while options are changed.
pub fn drop_down(ui: &mut Ui, id: &str, button: Btn<'_>, width: f32, add: impl FnOnce(&mut Ui)) {
    let pop = egui::Id::new(id);
    let open = ui.memory(|m| m.is_popup_open(pop));
    let resp = button.trailing(icons::CHEVRON_DOWN).selected(open).show(ui);
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(pop));
    }
    if !ui.memory(|m| m.is_popup_open(pop)) {
        return;
    }
    // Hangs from the left edge of the button, or from the right one if it would stick out.
    let screen = ui.ctx().screen_rect();
    let left = resp.rect.left() + width + 24.0 <= screen.right();
    let (pivot, at) = if left {
        (Align2::LEFT_TOP, resp.rect.left_bottom())
    } else {
        (Align2::RIGHT_TOP, resp.rect.right_bottom())
    };
    let area = egui::Area::new(pop).order(egui::Order::Foreground).pivot(pivot).fixed_pos(at + Vec2::new(0.0, 6.0)).show(ui.ctx(), |ui| {
        let p = pal();
        Frame::none()
            .fill(p.card)
            .stroke(Stroke::new(1.0_f32, p.line))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::same(6.0))
            .shadow(ui.visuals().popup_shadow)
            .show(ui, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 1.0;
                add(ui);
            });
    });
    if area.response.clicked_elsewhere() && !resp.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        ui.memory_mut(|m| m.close_popup());
    }
}

pub fn close_menus(ui: &Ui) {
    ui.memory_mut(|m| m.close_popup());
}

pub fn menu_title(ui: &mut Ui, s: &str) {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        text(ui, s, semi(11.5), pal().muted);
    });
    ui.add_space(1.0);
}

pub fn menu_line(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), Sense::hover());
    ui.painter().hline(r.x_range(), r.center().y, Stroke::new(1.0_f32, pal().line));
}

/// One menu entry. `icon` is a glyph, or the tick for switched-on options.
pub fn menu_item(ui: &mut Ui, icon: &str, label: &str, hint: &str) -> bool {
    let p = pal();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());
    if resp.hovered() || resp.has_focus() {
        ui.painter().rect_filled(rect, Rounding::same(7.0), p.soft);
    }
    let paint = ui.painter();
    let on = icon == icons::CHECK;
    icon_at(paint, Pos2::new(rect.left() + 18.0, rect.center().y), icon, 15.0, if on { p.acc } else { p.muted });
    paint.text(Pos2::new(rect.left() + 36.0, rect.center().y), Align2::LEFT_CENTER, label, regular(13.0), p.text);
    paint.text(Pos2::new(rect.right() - 10.0, rect.center().y), Align2::RIGHT_CENTER, hint, regular(12.0), p.muted);
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    #[test]
    fn every_edge_and_corner_can_be_grabbed() {
        for dpi in [96u32, 144, 192] {
            let (w, h) = (1230, 870);
            let at = |x, y| edge_at(x, y, w, h, dpi);
            assert_eq!(at(1, h / 2), Some(HTLEFT));
            assert_eq!(at(w - 1, h / 2), Some(HTRIGHT));
            assert_eq!(at(w / 2, 1), Some(HTTOP));
            assert_eq!(at(w / 2, h - 1), Some(HTBOTTOM));
            assert_eq!(at(2, 2), Some(HTTOPLEFT));
            assert_eq!(at(w - 1, 10), Some(HTTOPRIGHT));
            assert_eq!(at(10, h - 1), Some(HTBOTTOMLEFT));
            assert_eq!(at(w - 1, h - 1), Some(HTBOTTOMRIGHT));
            assert_eq!(at(w / 2, h / 2), None);
            assert_eq!(at(60, 40), None, "the title bar must stay clickable");
            assert_eq!(at(-1, 5), None);
        }
    }
}
