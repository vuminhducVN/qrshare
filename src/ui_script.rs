//! devtest builds only: drives a window from a text file (`QRS_SCRIPT`) and saves screenshots, so the
//! UI can be checked without touching the real mouse, keyboard or network settings.
//!
//! One command per line: `wait ms`, `move x y`, `click x y`, `down x y`, `up x y`, `wheel dy`,
//! `text abc`, `key F11`, `size w h`, `shot file.ppm`, `quit`.
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Vec2, ViewportCommand};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Script {
    lines: VecDeque<String>,
    until: Option<Instant>,
    pending_shot: Option<String>,
    pos: Pos2,
    active: bool,
    ticking: bool,
}

impl Script {
    pub fn load(var: &str) -> Self {
        let text = std::env::var(var).ok().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        let lines: VecDeque<String> = text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        Self { active: !lines.is_empty(), lines, ..Default::default() }
    }

    pub fn feed(&mut self, ctx: &egui::Context, raw: &mut RawInput) {
        if !self.active {
            return;
        }
        if !std::mem::replace(&mut self.ticking, true) {
            // A window that shows something static does not repaint by itself, the script needs a clock.
            let ctx = ctx.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(15));
                ctx.request_repaint();
            });
        }
        raw.focused = true;
        // The real mouse must not disturb the test.
        raw.events.retain(|e| !matches!(e, Event::PointerMoved(_) | Event::PointerButton { .. } | Event::PointerGone | Event::MouseWheel { .. }));
        for e in &raw.events {
            if let (Event::Screenshot { image, .. }, Some(f)) = (e, self.pending_shot.as_ref()) {
                let mut out = format!("P6 {} {} 255\n", image.size[0], image.size[1]).into_bytes();
                out.extend(image.pixels.iter().flat_map(|p| [p.r(), p.g(), p.b()]));
                let _ = std::fs::write(f, out);
                self.pending_shot = None;
            }
        }
        if self.pending_shot.is_some() || self.until.is_some_and(|t| Instant::now() < t) {
            return;
        }
        self.until = None;
        let Some(line) = self.lines.pop_front() else { return };
        log(&line);
        let (cmd, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        let n: Vec<f32> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if matches!(cmd, "move" | "click" | "down" | "up") && n.len() == 2 {
            self.pos = Pos2::new(n[0], n[1]);
            raw.events.push(Event::PointerMoved(self.pos));
        }
        let pos = self.pos;
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        match cmd {
            "wait" => self.until = Some(Instant::now() + Duration::from_millis(n.first().copied().unwrap_or(100.0) as u64)),
            "click" => {
                self.lines.push_front(format!("up {} {}", pos.x, pos.y));
                self.lines.push_front(format!("down {} {}", pos.x, pos.y));
            }
            "down" => raw.events.push(button(true)),
            "up" => raw.events.push(button(false)),
            "wheel" => raw.events.push(Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: Vec2::new(0.0, n[0]), modifiers: Modifiers::NONE }),
            "text" => raw.events.push(Event::Text(rest.to_string())),
            "key" => {
                if let Some(key) = Key::from_name(rest) {
                    for pressed in [true, false] {
                        raw.events.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE });
                    }
                }
            }
            "size" => ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(n[0], n[1]))),
            "shot" => {
                self.pending_shot = Some(rest.to_string());
                ctx.send_viewport_cmd(ViewportCommand::Screenshot);
            }
            "quit" => ctx.send_viewport_cmd(ViewportCommand::Close),
            _ => {}
        }
    }
}

/// Timeline of a test run on stderr.
pub fn log(what: &str) {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    eprintln!("{:6.2}s [{}] {}", T0.get_or_init(Instant::now).elapsed().as_secs_f32(), std::process::id(), what);
}

/// `QRS_OFFSCREEN=1` keeps test windows out of sight and away from the keyboard focus.
pub fn place(v: egui::ViewportBuilder) -> egui::ViewportBuilder {
    if std::env::var_os("QRS_OFFSCREEN").is_some() {
        v.with_position([-6000.0, 100.0]).with_active(false).with_taskbar(false)
    } else {
        v
    }
}
