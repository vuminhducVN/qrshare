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
    pub recent_peers: Vec<RecentPeer>,
}

impl RemoteConfig {
    pub fn config_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("QRShare").join("remote.json")
    }

    pub fn mtime() -> Option<SystemTime> {
        fs::metadata(Self::config_path()).ok()?.modified().ok()
    }

    pub fn load_or_create() -> Self {
        let path = Self::config_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<RemoteConfig>(&text) {
                if cfg.my_id9.len() != 9 || !cfg.my_id9.chars().all(|c| c.is_ascii_digit()) {
                    cfg.my_id9 = random_id9();
                }
                return cfg;
            }
        }
        let cfg = Self {
            my_id9: random_id9(),
            fixed_password: None,
            custom_server_url: String::new(),
            host_udp_port: 0,
            default_preset: 0,
            sharpen_text: true,
            auto_host: false,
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
            let _ = fs::write(&path, json);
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

pub fn preset_params(preset: u8) -> (u16, u8, u16) {
    match preset {
        1 => (1280, 30, 3200),  // 720p • 30 FPS (Fast / 4G)
        2 => (1920, 60, 9500),  // 1080p • 60 FPS (Ultra smooth)
        3 => (2560, 30, 10500), // 2K • 30 FPS
        4 => (3840, 30, 14000), // 4K Native • 30 FPS
        _ => (1920, 30, 7000),  // 1080p • 30 FPS (Sharp default)
    }
}
