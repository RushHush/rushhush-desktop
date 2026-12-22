//! Local configuration & session persistence (`%APPDATA%\RushHush\config.json`
//! on Windows, `$XDG_CONFIG_HOME/rushhush/config.json` or `$HOME/.config/rushhush/config.json`
//! on Unix).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::audio_dsp::NoiseMode;
use crate::audio_quality::UserBitratePref;

pub const DEFAULT_SERVER_URL: &str = "http://8.156.68.40:8080";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedServer {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub last_username: String,
}

impl SavedServer {
    pub fn normalized_url(url: &str) -> String {
        url.trim().trim_end_matches('/').to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfig {
    pub servers: Vec<SavedServer>,
    pub last_server_url: String,
    pub refresh_token: Option<String>,
    pub last_username: String,
    pub last_display_name: String,

    pub input_device_id: String,
    pub output_device_id: String,
    pub input_volume: f32,
    pub output_volume: f32,

    pub noise_mode: NoiseMode,
    pub high_pass_on: bool,
    pub gate_enabled: bool,
    pub vad_threshold: f32,
    pub privacy_relay_only: bool,
    pub send_bitrate_pref: UserBitratePref,
    pub adaptive_bitrate: bool,

    pub ptt_enabled: bool,
    pub ptt_key: String,
    pub cues_enabled: bool,
    pub overlay_compact: bool,
    pub close_to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            servers: vec![SavedServer {
                name: "RushHush 默认".to_string(),
                url: DEFAULT_SERVER_URL.to_string(),
                last_username: String::new(),
            }],
            last_server_url: DEFAULT_SERVER_URL.to_string(),
            refresh_token: None,
            last_username: String::new(),
            last_display_name: String::new(),
            input_device_id: String::new(),
            output_device_id: String::new(),
            input_volume: 100.0,
            output_volume: 100.0,
            noise_mode: NoiseMode::DeepFilterNet,
            high_pass_on: true,
            gate_enabled: false,
            vad_threshold: 0.35,
            privacy_relay_only: false,
            send_bitrate_pref: UserBitratePref::Auto,
            adaptive_bitrate: false,
            ptt_enabled: false,
            ptt_key: "CapsLock".to_string(),
            cues_enabled: true,
            overlay_compact: false,
            close_to_tray: false,
        }
    }
}

impl AppConfig {
    /// Adds or updates a server entry by normalized URL, and keeps `last_server_url` in sync.
    pub fn upsert_server(&mut self, name: impl Into<String>, url: &str, last_username: &str) {
        let norm = SavedServer::normalized_url(url);
        if norm.is_empty() {
            return;
        }
        let clean_name = {
            let n = name.into();
            let trimmed = n.trim();
            if trimmed.is_empty() {
                norm.clone()
            } else {
                trimmed.to_string()
            }
        };
        if let Some(existing) = self
            .servers
            .iter_mut()
            .find(|s| SavedServer::normalized_url(&s.url) == norm)
        {
            existing.name = clean_name;
            existing.url = norm.clone();
            if !last_username.trim().is_empty() {
                existing.last_username = last_username.trim().to_string();
            }
        } else {
            self.servers.push(SavedServer {
                name: clean_name,
                url: norm.clone(),
                last_username: last_username.trim().to_string(),
            });
        }
        self.last_server_url = norm;
    }

    /// Removes a server entry by URL (keeps at least one server if possible).
    pub fn remove_server(&mut self, url: &str) -> bool {
        let norm = SavedServer::normalized_url(url);
        let before = self.servers.len();
        self.servers
            .retain(|s| SavedServer::normalized_url(&s.url) != norm);
        let removed = self.servers.len() != before;
        if self.servers.is_empty() {
            self.servers.push(SavedServer {
                name: "RushHush 默认".to_string(),
                url: DEFAULT_SERVER_URL.to_string(),
                last_username: String::new(),
            });
        }
        if SavedServer::normalized_url(&self.last_server_url) == norm {
            self.last_server_url = self.servers[0].url.clone();
        }
        removed
    }

    fn sanitize(&mut self) {
        self.input_volume = self.input_volume.clamp(0.0, 150.0);
        self.output_volume = self.output_volume.clamp(0.0, 100.0);
        self.vad_threshold = self.vad_threshold.clamp(0.05, 0.85);
        if self.ptt_key.trim().is_empty() {
            self.ptt_key = "CapsLock".to_string();
        }
        if self.last_server_url.trim().is_empty() {
            self.last_server_url = self
                .servers
                .first()
                .map(|s| s.url.clone())
                .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
        }
        if self.servers.is_empty() {
            self.servers.push(SavedServer {
                name: "RushHush 默认".to_string(),
                url: self.last_server_url.clone(),
                last_username: self.last_username.clone(),
            });
        }
    }
}

/// Resolves the platform configuration file path.
/// - Windows: `%APPDATA%\RushHush\config.json`
/// - Unix/other: `$XDG_CONFIG_HOME/rushhush/config.json` or `$HOME/.config/rushhush/config.json`
pub fn config_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("RushHush").join("config.json");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("RushHush")
                .join("config.json");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("rushhush").join("config.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("rushhush")
                .join("config.json");
        }
    }
    PathBuf::from("rushhush-config.json")
}

pub fn load_config() -> AppConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> AppConfig {
    let Ok(raw) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_default();
    cfg.sanitize();
    cfg
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    save_config_to(&config_path(), cfg)
}

pub fn save_config_to(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("写入临时配置失败: {e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        // Windows may fail rename if destination exists on older filesystems; fallback overwrite.
        let _ = fs::remove_file(&tmp);
        fs::write(path, json.as_bytes()).map_err(|e2| format!("写入配置失败: {e} / {e2}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-cfg-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("config.json")
    }

    #[test]
    fn roundtrip_save_and_load() {
        let path = temp_config_file("roundtrip");
        let mut cfg = AppConfig::default();
        cfg.upsert_server("My Squad", "https://voice.example.com/", "linche");
        cfg.refresh_token = Some("rt_secret_123".to_string());
        cfg.input_volume = 125.0;
        cfg.output_volume = 72.0;
        cfg.noise_mode = NoiseMode::Rnnoise;
        cfg.ptt_enabled = true;
        cfg.ptt_key = "F9".to_string();
        cfg.cues_enabled = false;
        cfg.overlay_compact = true;
        cfg.close_to_tray = true;
        cfg.send_bitrate_pref = UserBitratePref::Low;
        cfg.adaptive_bitrate = true;

        save_config_to(&path, &cfg).expect("save config");
        let loaded = load_config_from(&path);
        assert_eq!(loaded.last_server_url, "https://voice.example.com");
        assert_eq!(loaded.refresh_token.as_deref(), Some("rt_secret_123"));
        assert_eq!(loaded.input_volume, 125.0);
        assert_eq!(loaded.output_volume, 72.0);
        assert_eq!(loaded.noise_mode, NoiseMode::Rnnoise);
        assert!(loaded.ptt_enabled);
        assert_eq!(loaded.ptt_key, "F9");
        assert!(!loaded.cues_enabled);
        assert!(loaded.overlay_compact);
        assert!(loaded.close_to_tray);
        assert_eq!(loaded.send_bitrate_pref, UserBitratePref::Low);
        assert!(loaded.adaptive_bitrate);
        assert!(loaded.servers.iter().any(|s| s.name == "My Squad"));

        if let Some(p) = path.parent() {
            let _ = fs::remove_dir_all(p);
        }
    }

    #[test]
    fn falls_back_on_missing_or_corrupt_file() {
        let path = temp_config_file("corrupt");
        let missing = load_config_from(&path);
        assert_eq!(missing.ptt_key, "CapsLock");
        assert!(missing.cues_enabled);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not-valid-json").unwrap();
        let corrupt = load_config_from(&path);
        assert_eq!(corrupt.input_volume, 100.0);
        assert!(!corrupt.servers.is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn upsert_and_remove_server_entries() {
        let mut cfg = AppConfig::default();
        cfg.upsert_server("Node B", "http://10.0.0.2:8080/", "alice");
        assert_eq!(cfg.servers.len(), 2);
        cfg.upsert_server("Node B Renamed", "http://10.0.0.2:8080", "bob");
        assert_eq!(cfg.servers.len(), 2);
        assert_eq!(cfg.servers[1].name, "Node B Renamed");
        assert_eq!(cfg.servers[1].last_username, "bob");

        assert!(cfg.remove_server("http://10.0.0.2:8080/"));
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.last_server_url, DEFAULT_SERVER_URL);
    }
}
