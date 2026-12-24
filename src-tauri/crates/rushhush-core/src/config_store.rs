//! Local configuration & session persistence (`%APPDATA%\RushHush\config.json`
//! on Windows, `$XDG_CONFIG_HOME/rushhush/config.json` or `$HOME/.config/rushhush/config.json`
//! on Unix).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::audio_dsp::NoiseMode;
use crate::audio_quality::UserBitratePref;
use crate::native_audio::DEFAULT_PLUGIN_AUDIO_GAIN;
use crate::overlay::OverlayAnchor;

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

    pub overlay_enabled: bool,
    pub overlay_locked: bool,
    pub overlay_auto_voice_only: bool,
    pub overlay_speaking_only: bool,
    pub overlay_show_header: bool,
    pub overlay_anchor: OverlayAnchor,
    pub overlay_x: f32,
    pub overlay_y: f32,
    pub overlay_opacity: f32,
    pub overlay_max_members: u8,
    pub overlay_toggle_hotkey: String,
    pub overlay_lock_hotkey: String,

    pub disabled_plugins: Vec<String>,
    /// Explicit Plugin V2 Developer Mode toggle (default `false`).
    /// Relaxes ONLY missing signature (`unsigned`) and untrusted key (`untrusted`);
    /// never relaxes invalid signatures, hash mismatches, zip-slip, or revoked keys.
    pub plugin_developer_mode: bool,
    /// Opt-in gate for plugin `voice.playClip` short-audio PCM uplink injection (default `false`).
    #[serde(default)]
    pub allow_plugin_audio_inject: bool,
    /// Independent linear gain `[0.0, 1.0]` for injected plugin audio clips (default `0.7`).
    #[serde(default = "default_plugin_audio_gain")]
    pub plugin_audio_gain: f32,

    /// Pluggable UI skin identifier (e.g. `"minimal-obsidian"`, `"gaming-pulse"`).
    pub ui_skin_id: String,
    /// Compact UI spacing density preference.
    pub ui_density_compact: bool,
    /// Whether the right-side inspector drawer is open in the workspace.
    pub inspector_open: bool,
    /// Whether the voice channel stage grid is collapsed.
    pub voice_stage_collapsed: bool,
}

fn default_plugin_audio_gain() -> f32 {
    DEFAULT_PLUGIN_AUDIO_GAIN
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
            overlay_enabled: false,
            overlay_locked: true,
            overlay_auto_voice_only: true,
            overlay_speaking_only: false,
            overlay_show_header: true,
            overlay_anchor: OverlayAnchor::TopLeft,
            overlay_x: 24.0,
            overlay_y: 24.0,
            overlay_opacity: 0.85,
            overlay_max_members: 8,
            overlay_toggle_hotkey: "Alt+F9".to_string(),
            overlay_lock_hotkey: "Alt+F10".to_string(),
            disabled_plugins: Vec::new(),
            plugin_developer_mode: false,
            allow_plugin_audio_inject: false,
            plugin_audio_gain: DEFAULT_PLUGIN_AUDIO_GAIN,
            ui_skin_id: "minimal-obsidian".to_string(),
            ui_density_compact: false,
            inspector_open: true,
            voice_stage_collapsed: false,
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
        self.overlay_opacity = if self.overlay_opacity.is_finite() {
            self.overlay_opacity.clamp(0.40, 1.0)
        } else {
            0.85
        };
        self.overlay_max_members = self.overlay_max_members.clamp(2, 16);
        if !self.overlay_x.is_finite() {
            self.overlay_x = 24.0;
        }
        if !self.overlay_y.is_finite() {
            self.overlay_y = 24.0;
        }
        if self.overlay_toggle_hotkey.trim().is_empty() {
            self.overlay_toggle_hotkey = "Alt+F9".to_string();
        }
        if self.overlay_lock_hotkey.trim().is_empty() {
            self.overlay_lock_hotkey = "Alt+F10".to_string();
        }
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
        let mut deduped = Vec::with_capacity(self.disabled_plugins.len());
        for raw in self.disabled_plugins.drain(..) {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() && !deduped.contains(&trimmed) {
                deduped.push(trimmed);
            }
        }
        self.disabled_plugins = deduped;
        self.plugin_audio_gain = if self.plugin_audio_gain.is_finite() {
            self.plugin_audio_gain.clamp(0.0, 1.0)
        } else {
            DEFAULT_PLUGIN_AUDIO_GAIN
        };
        if self.ui_skin_id.trim().is_empty() {
            self.ui_skin_id = "minimal-obsidian".to_string();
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

/// Directory storing user-provided custom JSON UI skins (`<config_parent>/skins`).
pub fn skins_dir() -> PathBuf {
    let cfg = config_path();
    match cfg.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("skins"),
        _ => PathBuf::from("skins"),
    }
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
        cfg.overlay_enabled = true;
        cfg.overlay_locked = false;
        cfg.overlay_auto_voice_only = false;
        cfg.overlay_speaking_only = true;
        cfg.overlay_show_header = false;
        cfg.overlay_anchor = OverlayAnchor::BottomRight;
        cfg.overlay_x = 1420.0;
        cfg.overlay_y = 840.0;
        cfg.overlay_opacity = 0.72;
        cfg.overlay_max_members = 12;
        cfg.overlay_toggle_hotkey = "Alt+O".to_string();
        cfg.overlay_lock_hotkey = "Alt+L".to_string();
        cfg.send_bitrate_pref = UserBitratePref::Low;
        cfg.adaptive_bitrate = true;
        assert!(!cfg.plugin_developer_mode);
        assert!(!cfg.allow_plugin_audio_inject);
        assert!((cfg.plugin_audio_gain - DEFAULT_PLUGIN_AUDIO_GAIN).abs() < 1e-6);
        cfg.plugin_developer_mode = true;
        cfg.allow_plugin_audio_inject = true;
        cfg.plugin_audio_gain = 0.42;
        cfg.disabled_plugins = vec![
            " rushhush.easytier ".to_string(),
            "".to_string(),
            "rushhush.easytier".to_string(),
            "com.example.demo".to_string(),
        ];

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
        assert!(loaded.overlay_enabled);
        assert!(!loaded.overlay_locked);
        assert!(!loaded.overlay_auto_voice_only);
        assert!(loaded.overlay_speaking_only);
        assert!(!loaded.overlay_show_header);
        assert_eq!(loaded.overlay_anchor, OverlayAnchor::BottomRight);
        assert_eq!(loaded.overlay_x, 1420.0);
        assert_eq!(loaded.overlay_y, 840.0);
        assert!((loaded.overlay_opacity - 0.72).abs() < 0.001);
        assert_eq!(loaded.overlay_max_members, 12);
        assert_eq!(loaded.overlay_toggle_hotkey, "Alt+O");
        assert_eq!(loaded.overlay_lock_hotkey, "Alt+L");
        assert_eq!(loaded.send_bitrate_pref, UserBitratePref::Low);
        assert!(loaded.adaptive_bitrate);
        assert_eq!(
            loaded.disabled_plugins,
            vec!["rushhush.easytier".to_string(), "com.example.demo".to_string()]
        );
        assert!(loaded.plugin_developer_mode);
        assert!(loaded.allow_plugin_audio_inject);
        assert!((loaded.plugin_audio_gain - 0.42).abs() < 1e-6);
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

    #[test]
    fn plugin_audio_settings_default_and_sanitize() {
        let path = temp_config_file("plugin-audio-legacy");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"inputVolume": 90.0}"#).unwrap();
        let legacy = load_config_from(&path);
        assert!(!legacy.allow_plugin_audio_inject);
        assert!((legacy.plugin_audio_gain - DEFAULT_PLUGIN_AUDIO_GAIN).abs() < 1e-6);

        fs::write(&path, r#"{"allowPluginAudioInject": true, "pluginAudioGain": 2.5}"#).unwrap();
        let clamped_hi = load_config_from(&path);
        assert!(clamped_hi.allow_plugin_audio_inject);
        assert_eq!(clamped_hi.plugin_audio_gain, 1.0);

        fs::write(&path, r#"{"pluginAudioGain": -0.5}"#).unwrap();
        let clamped_lo = load_config_from(&path);
        assert_eq!(clamped_lo.plugin_audio_gain, 0.0);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ui_skin_fields_default_and_roundtrip() {
        let path = temp_config_file("ui-legacy");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Legacy config missing new UI fields deserializes with modern defaults.
        fs::write(&path, r#"{"lastUsername":"alice","inputVolume":90.0}"#).unwrap();
        let legacy = load_config_from(&path);
        assert_eq!(legacy.ui_skin_id, "minimal-obsidian");
        assert!(!legacy.ui_density_compact);
        assert!(legacy.inspector_open);
        assert!(!legacy.voice_stage_collapsed);

        let mut updated = legacy;
        updated.ui_skin_id = "gaming-pulse".to_string();
        updated.ui_density_compact = true;
        updated.inspector_open = false;
        updated.voice_stage_collapsed = true;
        save_config_to(&path, &updated).expect("save updated ui config");

        let reloaded = load_config_from(&path);
        assert_eq!(reloaded.ui_skin_id, "gaming-pulse");
        assert!(reloaded.ui_density_compact);
        assert!(!reloaded.inspector_open);
        assert!(reloaded.voice_stage_collapsed);

        // Blank skin id sanitizes back to default.
        fs::write(&path, r#"{"uiSkinId":"   "}"#).unwrap();
        let blank = load_config_from(&path);
        assert_eq!(blank.ui_skin_id, "minimal-obsidian");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
