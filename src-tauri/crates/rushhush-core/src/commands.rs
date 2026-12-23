//! IPC command layer shared by Tauri v2 (`mesh_start`, `mesh_stop`,
//! `mesh_status`, `game_lan_export_toml`, `game_lan_start`, `set_ptt_key`,
//! `set_overlay_enabled`, `audio_dsp_status`).
//! Kept decoupled from the Tauri crate macro so core logic unit-tests in <1s.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::native_audio::{
    NativeAudioConfig, NativeAudioDevices, NativeAudioEngine, NativeAudioMetrics,
};
use crate::sidecar::{MeshLaunchConfig, PortForward, SidecarManager};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshTicketInput {
    pub network_name: String,
    pub network_secret: String,
    #[serde(default)]
    pub bootstrap_peers: Vec<String>,
    pub virtual_ipv4: String,
    #[serde(default)]
    pub audio_port: u16,
    #[serde(default)]
    pub relay_only: bool,
    #[serde(default = "default_true")]
    pub private_mode: bool,
    #[serde(default)]
    pub kcp_proxy: bool,
    #[serde(default = "default_true")]
    pub latency_first: bool,
    #[serde(default = "default_mtu")]
    pub mtu: u16,
    #[serde(default)]
    pub subnet_proxies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameLanSettingsInput {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_mtu")]
    pub mtu: u16,
    #[serde(default)]
    pub kcp_proxy: bool,
    #[serde(default = "default_true")]
    pub latency_first: bool,
    #[serde(default)]
    pub subnet_proxies: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_mtu() -> u16 {
    1380
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidecarStatus {
    pub running: bool,
    pub sidecar_path: String,
    pub sidecar_available: bool,
    pub active_network: Option<String>,
    pub virtual_ipv4: Option<String>,
    pub enable_tun: bool,
    pub ptt_key: String,
    pub overlay_enabled: bool,
    pub tray_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDspStatus {
    pub backends: Vec<String>,
    pub default_backend: String,
    pub sample_rate_hz: u32,
    pub frame_samples: usize,
}

/// Resolves the bundled `easytier-core` sidecar binary across dev and packaged Tauri layouts.
pub fn resolve_sidecar_binary() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "easytier-core.exe"
    } else {
        "easytier-core"
    };
    let triple_name = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "easytier-core-x86_64-pc-windows-msvc.exe"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "easytier-core-aarch64-pc-windows-msvc.exe"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "easytier-core-x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "easytier-core-aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "easytier-core-x86_64-apple-darwin"
    } else {
        exe_name
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(exe_name),
                dir.join(triple_name),
                dir.join("binaries").join(triple_name),
            ] {
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }
    let dev_candidate = crate::dev_asset_root()
        .join("binaries")
        .join(triple_name);
    if dev_candidate.exists() {
        return dev_candidate;
    }
    PathBuf::from(exe_name)
}

#[derive(Clone)]
pub struct AppRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
}

struct RuntimeInner {
    sidecar_path: PathBuf,
    sidecar: SidecarManager,
    native_audio: NativeAudioEngine,
    active_config: Option<MeshLaunchConfig>,
    ptt_key: String,
    overlay_enabled: bool,
    tray_enabled: bool,
}

impl AppRuntime {
    pub fn new(sidecar_binary: impl Into<PathBuf>) -> Self {
        let path = sidecar_binary.into();
        Self {
            inner: Arc::new(Mutex::new(RuntimeInner {
                sidecar: SidecarManager::new(&path),
                native_audio: NativeAudioEngine::new(),
                sidecar_path: path,
                active_config: None,
                ptt_key: "CapsLock".to_string(),
                overlay_enabled: false,
                tray_enabled: true,
            })),
        }
    }

    pub fn build_launch_config(ticket: &MeshTicketInput, enable_tun: bool) -> MeshLaunchConfig {
        let mut port_forwards = Vec::new();
        if !enable_tun && ticket.audio_port > 0 {
            port_forwards.push(PortForward {
                proto: "udp".to_string(),
                local_addr: format!("127.0.0.1:{}", ticket.audio_port.saturating_add(10000)),
                remote_addr: format!("127.0.0.1:{}", ticket.audio_port),
            });
        }
        MeshLaunchConfig {
            network_name: ticket.network_name.clone(),
            network_secret: ticket.network_secret.clone(),
            bootstrap_peers: ticket.bootstrap_peers.clone(),
            virtual_ipv4: ticket.virtual_ipv4.clone(),
            relay_only: ticket.relay_only,
            // Room-level visibility isolation always enforces private_mode.
            private_mode: true,
            enable_tun,
            kcp_proxy: ticket.kcp_proxy,
            latency_first: ticket.latency_first,
            mtu: if ticket.mtu > 0 { ticket.mtu } else { 1380 },
            subnet_proxies: ticket.subnet_proxies.clone(),
            port_forwards,
            ..Default::default()
        }
    }

    pub fn merge_game_lan_ticket(
        settings: &GameLanSettingsInput,
        ticket: &MeshTicketInput,
    ) -> MeshTicketInput {
        let mut merged = ticket.clone();
        merged.kcp_proxy = settings.kcp_proxy || ticket.kcp_proxy;
        merged.latency_first = settings.latency_first;
        if settings.mtu > 0 {
            merged.mtu = settings.mtu;
        }
        if !settings.subnet_proxies.is_empty() {
            merged.subnet_proxies = settings.subnet_proxies.clone();
        }
        merged
    }

    pub fn mesh_start(&self, ticket: MeshTicketInput, enable_tun: bool) -> Result<SidecarStatus, String> {
        let cfg = Self::build_launch_config(&ticket, enable_tun);
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        guard
            .sidecar
            .start(&cfg)
            .map_err(|e| format!("failed to start easytier-core ({}): {e}", guard.sidecar_path.display()))?;
        guard.active_config = Some(cfg);
        Ok(Self::snapshot(&mut guard))
    }

    pub fn mesh_stop(&self) -> SidecarStatus {
        let mut guard = self.inner.lock().expect("runtime lock");
        guard.sidecar.stop();
        guard.active_config = None;
        Self::snapshot(&mut guard)
    }

    pub fn export_game_lan_toml(&self, ticket: &MeshTicketInput, enable_tun: bool) -> String {
        Self::build_launch_config(ticket, enable_tun).to_toml()
    }

    pub fn set_ptt_key(&self, key: String) -> Result<SidecarStatus, String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err("PTT key cannot be empty".to_string());
        }
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        guard.ptt_key = trimmed.to_string();
        Ok(Self::snapshot(&mut guard))
    }

    pub fn set_overlay_enabled(&self, enabled: bool) -> SidecarStatus {
        let mut guard = self.inner.lock().expect("runtime lock");
        guard.overlay_enabled = enabled;
        Self::snapshot(&mut guard)
    }

    pub fn status(&self) -> SidecarStatus {
        let mut guard = self.inner.lock().expect("runtime lock");
        Self::snapshot(&mut guard)
    }

    pub fn audio_dsp_status() -> AudioDspStatus {
        let mut backends = vec!["off".to_string(), "rnnoise".to_string()];
        if cfg!(feature = "deepfilternet") {
            backends.push("deepfilternet".to_string());
        }
        AudioDspStatus {
            backends,
            default_backend: if cfg!(feature = "deepfilternet") {
                "deepfilternet".to_string()
            } else {
                "rnnoise".to_string()
            },
            sample_rate_hz: 48_000,
            frame_samples: 480,
        }
    }

    pub fn native_audio_devices(&self) -> NativeAudioDevices {
        NativeAudioEngine::list_devices()
    }

    pub fn native_audio_start(&self, cfg: NativeAudioConfig) -> Result<NativeAudioMetrics, String> {
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        guard.native_audio.start(cfg)
    }

    pub fn native_audio_start_call(
        &self,
        cfg: NativeAudioConfig,
    ) -> Result<
        (
            NativeAudioMetrics,
            tokio::sync::mpsc::UnboundedReceiver<[f32; crate::audio_dsp::FRAME_SAMPLES]>,
            Arc<Mutex<crate::native_audio::PeerMixer>>,
        ),
        String,
    > {
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        guard.native_audio.start_call(cfg)
    }

    pub fn native_audio_set_muted(&self, muted: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_muted(muted);
        }
    }

    pub fn native_audio_set_deafened(&self, deafened: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_deafened(deafened);
        }
    }

    pub fn native_audio_set_cues_enabled(&self, enabled: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_cues_enabled(enabled);
        }
    }

    pub fn native_audio_play_cue(&self, cue: crate::native_audio::AudioCue) {
        if let Ok(guard) = self.inner.lock() {
            guard.native_audio.play_cue(cue);
        }
    }

    pub fn native_audio_clip_mixer(&self) -> Arc<crate::native_audio::AudioClipMixer> {
        let guard = self.inner.lock().expect("runtime lock");
        guard.native_audio.clip_mixer()
    }

    pub fn native_audio_set_plugin_audio_inject(&self, enabled: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_plugin_audio_inject_enabled(enabled);
        }
    }

    pub fn native_audio_set_plugin_audio_gain(&self, gain: f32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_plugin_audio_gain(gain);
        }
    }

    pub fn native_audio_clear_plugin_audio(&self) {
        if let Ok(guard) = self.inner.lock() {
            guard.native_audio.clear_plugin_audio();
        }
    }

    pub fn native_audio_set_input_gain(&self, pct: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_input_gain(pct);
        }
    }

    pub fn native_audio_set_output_volume(&self, pct: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_output_volume(pct);
        }
    }

    pub fn native_audio_set_peer_gain(&self, user_id: String, gain: f32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.set_peer_gain(user_id, gain);
        }
    }

    pub fn native_audio_remove_peer(&self, user_id: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.native_audio.remove_peer(user_id);
        }
    }

    pub fn native_audio_update(&self, cfg: NativeAudioConfig) -> Result<NativeAudioMetrics, String> {
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        Ok(guard.native_audio.update_config(cfg))
    }

    pub fn native_audio_stop(&self) -> NativeAudioMetrics {
        let mut guard = self.inner.lock().expect("runtime lock");
        guard.native_audio.stop();
        guard.native_audio.metrics()
    }

    pub fn native_audio_metrics(&self) -> NativeAudioMetrics {
        let guard = self.inner.lock().expect("runtime lock");
        guard.native_audio.metrics()
    }

    fn snapshot(inner: &mut RuntimeInner) -> SidecarStatus {
        SidecarStatus {
            running: inner.sidecar.is_running(),
            sidecar_available: inner.sidecar_path.exists(),
            sidecar_path: inner.sidecar_path.display().to_string(),
            active_network: inner.active_config.as_ref().map(|c| c.network_name.clone()),
            virtual_ipv4: inner.active_config.as_ref().map(|c| c.virtual_ipv4.clone()),
            enable_tun: inner.active_config.as_ref().map(|c| c.enable_tun).unwrap_or(false),
            ptt_key: inner.ptt_key.clone(),
            overlay_enabled: inner.overlay_enabled,
            tray_enabled: inner.tray_enabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ticket() -> MeshTicketInput {
        MeshTicketInput {
            network_name: "rhg-s9k2m7-ch_squad".to_string(),
            network_secret: "sec-123".to_string(),
            bootstrap_peers: vec!["udp://voice.rushhush.local:11010".to_string()],
            virtual_ipv4: "10.144.20.2/24".to_string(),
            audio_port: 0,
            relay_only: false,
            private_mode: true,
            kcp_proxy: true,
            latency_first: true,
            mtu: 1380,
            subnet_proxies: vec!["192.168.1.50/32".to_string()],
        }
    }

    #[test]
    fn exports_game_lan_toml_with_tun_and_isolation() {
        let rt = AppRuntime::new("missing-easytier-core");
        let toml = rt.export_game_lan_toml(&sample_ticket(), true);
        assert!(toml.contains("no_tun = false"));
        assert!(toml.contains("private_mode = true"));
        assert!(toml.contains("rhg-s9k2m7-ch_squad"));
        assert!(toml.contains("enable_kcp_proxy = true"));
    }

    #[test]
    fn updates_ptt_and_overlay_state() {
        let rt = AppRuntime::new("missing-easytier-core");
        let st = rt.set_ptt_key("Mouse4".to_string()).unwrap();
        assert_eq!(st.ptt_key, "Mouse4");
        let st = rt.set_overlay_enabled(true);
        assert!(st.overlay_enabled);
        assert!(st.tray_enabled);
    }

    #[test]
    fn deserializes_camel_case_mesh_ticket_json() {
        let json = r#"{
            "networkName": "rh-sid-ch_lobby",
            "networkSecret": "sec",
            "bootstrapPeers": ["udp://127.0.0.1:11010"],
            "virtualIpv4": "10.144.10.2/24"
        }"#;
        let parsed: MeshTicketInput = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.network_name, "rh-sid-ch_lobby");
        assert!(parsed.private_mode);
        assert_eq!(parsed.mtu, 1380);
    }
}
