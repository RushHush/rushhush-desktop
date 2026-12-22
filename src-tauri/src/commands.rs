//! IPC command layer shared by Tauri v2 (`mesh_start`, `mesh_stop`,
//! `mesh_status`, `game_lan_export_toml`, `set_ptt_key`, `audio_status`).
//! Kept decoupled from the Tauri crate macro so core logic unit-tests in <1s.

use std::sync::{Arc, Mutex};

use crate::sidecar::{MeshLaunchConfig, PortForward, SidecarManager};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshTicketInput {
    pub network_name: String,
    pub network_secret: String,
    pub bootstrap_peers: Vec<String>,
    pub virtual_ipv4: String,
    pub audio_port: u16,
    pub relay_only: bool,
    pub private_mode: bool,
    pub kcp_proxy: bool,
    pub latency_first: bool,
    pub mtu: u16,
    pub subnet_proxies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarStatus {
    pub running: bool,
    pub active_network: Option<String>,
    pub virtual_ipv4: Option<String>,
    pub enable_tun: bool,
    pub ptt_key: String,
    pub overlay_enabled: bool,
    pub tray_enabled: bool,
}

#[derive(Clone)]
pub struct AppRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
}

struct RuntimeInner {
    sidecar: SidecarManager,
    active_config: Option<MeshLaunchConfig>,
    ptt_key: String,
    overlay_enabled: bool,
    tray_enabled: bool,
}

impl AppRuntime {
    pub fn new(sidecar_binary: impl Into<std::path::PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RuntimeInner {
                sidecar: SidecarManager::new(sidecar_binary),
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
            private_mode: ticket.private_mode || true,
            enable_tun,
            kcp_proxy: ticket.kcp_proxy,
            latency_first: ticket.latency_first,
            mtu: if ticket.mtu > 0 { ticket.mtu } else { 1380 },
            subnet_proxies: ticket.subnet_proxies.clone(),
            port_forwards,
        }
    }

    pub fn mesh_start(&self, ticket: MeshTicketInput, enable_tun: bool) -> Result<SidecarStatus, String> {
        let cfg = Self::build_launch_config(&ticket, enable_tun);
        let mut guard = self.inner.lock().map_err(|_| "runtime lock poisoned".to_string())?;
        guard.sidecar.start(&cfg).map_err(|e| format!("failed to start easytier-core: {e}"))?;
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

    fn snapshot(inner: &mut RuntimeInner) -> SidecarStatus {
        SidecarStatus {
            running: inner.sidecar.is_running(),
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
}
