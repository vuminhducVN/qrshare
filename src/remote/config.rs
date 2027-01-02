use super::crypto::{random_id9, random_pass6};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentPeer {
    pub id9: String,
    pub label: String,
    pub last_connected: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub my_id9: String,
    pub fixed_password: Option<String>,
    #[serde(default)]
    pub custom_server_url: String,
    #[serde(default)]
    pub host_udp_port: u16,
    #[serde(default)]
    pub default_preset: u8,
    #[serde(default = "default_true")]
    pub sharpen_text: bool,
    #[serde(default)]
    pub auto_host: bool,
    #[serde(default)]
    pub run_as_admin: bool,
    /// Exe the Task Scheduler entry starts, empty = no entry (see `admin.rs`).
    #[serde(default)]
    pub admin_task_exe: String,
    #[serde(default)]
    pub recent_peers: Vec<RecentPeer>,
}

impl RemoteConfig {
    pub fn config_path() -> PathBuf {
        crate::data_dir().join("remote.json")
    }

    pub fn mtime() -> Option<SystemTime> {
        fs::metadata(Self::config_path()).ok()?.modified().ok()
    }

    /// `None` if there is no readable file. Main window and remote window share it, so a read may
    /// collide with a write of the other one: look again before believing it is broken.
    pub fn load() -> Option<Self> {
        for _ in 0..5 {
            match fs::read_to_string(Self::config_path()) {
                Ok(text) => {
                    if let Ok(cfg) = serde_json::from_str::<RemoteConfig>(&text) {
                        return Some(cfg);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(_) => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }

    pub fn load_or_create() -> Self {
        if let Some(mut cfg) = Self::load() {
            if cfg.my_id9.len() != 9 || !cfg.my_id9.chars().all(|c| c.is_ascii_digit()) {
                cfg.my_id9 = random_id9();
                cfg.save();
            }
            return cfg;
        }
        let cfg = Self {
            my_id9: random_id9(),
            fixed_password: None,
            custom_server_url: String::new(),
            host_udp_port: 0,
            default_preset: 0,
            sharpen_text: true,
            auto_host: false,
            run_as_admin: false,
            admin_task_exe: String::new(),
            recent_peers: Vec::new(),
        };
        cfg.save();
        cfg
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            // Never leave a half-written file: this PC's ID lives in it.
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    pub fn active_password(&self) -> String {
        match &self.fixed_password {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ => random_pass6(),
        }
    }

    pub fn record_peer(&mut self, id9: &str, host_name: &str) {
        self.recent_peers.retain(|p| p.id9 != id9);
        self.recent_peers.insert(
            0,
            RecentPeer {
                id9: id9.to_string(),
                label: if host_name.trim().is_empty() {
                    format!("PC {}", id9)
                } else {
                    host_name.trim().to_string()
                },
                last_connected: format!("{}", super::signaling::now_unix_sec()),
            },
        );
        if self.recent_peers.len() > 8 {
            self.recent_peers.truncate(8);
        }
        self.save();
    }

    pub fn remove_peer(&mut self, id9: &str) {
        self.recent_peers.retain(|p| p.id9 != id9);
        self.save();
    }
}

/// Order in the menus. 0 is what every install starts with (it was "1080p" up to 2.1.0).
pub const PRESETS: [u8; 6] = [0, 1, 5, 2, 3, 4];

pub fn preset_label(preset: u8, en: bool) -> (&'static str, &'static str) {
    match (preset, en) {
        (1, false) => ("Nhẹ mạng", "720p · 30 hình/giây"),
        (2, false) => ("Mượt", "1080p · 60 hình/giây"),
        (3, false) => ("Nét", "2K · 30 hình/giây"),
        (4, false) => ("Nét nhất", "4K · 30 hình/giây"),
        (5, false) => ("Cân bằng", "1080p · 30 hình/giây"),
        (_, false) => ("Tự động", "nét nhất mạng chịu được"),
        (1, true) => ("Light", "720p · 30 fps"),
        (2, true) => ("Smooth", "1080p · 60 fps"),
        (3, true) => ("Sharp", "2K · 30 fps"),
        (4, true) => ("Sharpest", "4K · 30 fps"),
        (5, true) => ("Balanced", "1080p · 30 fps"),
        (_, true) => ("Automatic", "best the network allows"),
    }
}

/// (max width, fps, kbps). Width 0 = automatic, decided by `auto_quality` once the link is known.
pub fn preset_params(preset: u8) -> (u16, u8, u16) {
    match preset {
        1 => (1280, 30, 3200),
        2 => (1920, 60, 9500),
        3 => (2560, 30, 10500),
        4 => (3840, 30, 20000),
        5 => (1920, 30, 7000),
        _ => (0, 30, 0),
    }
}
