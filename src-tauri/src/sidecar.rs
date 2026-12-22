//! EasyTier Sidecar launcher, userspace port-forward mapping, and TOML config exporter.
//! Aligns with rushhush-docs/specs/mesh-ticket.md (LGPL-3.0 isolated process).

use std::io;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForward {
    pub proto: String, // "udp" | "tcp"
    pub local_addr: String,
    pub remote_addr: String,
}

#[derive(Debug, Clone)]
pub struct MeshLaunchConfig {
    pub network_name: String,
    pub network_secret: String,
    pub bootstrap_peers: Vec<String>,
    pub virtual_ipv4: String,
    pub relay_only: bool,
    pub private_mode: bool,
    pub enable_tun: bool,
    pub kcp_proxy: bool,
    pub latency_first: bool,
    pub mtu: u16,
    pub subnet_proxies: Vec<String>,
    pub port_forwards: Vec<PortForward>,
}

impl MeshLaunchConfig {
    /// Builds CLI arguments aligned with specs/mesh-ticket.md.
    /// Defaults to `--no-tun` + `--private-mode true` so voice P2P needs zero admin elevation.
    pub fn to_cli_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.enable_tun {
            args.push("--no-tun".to_string());
        }
        args.extend([
            "--network-name".to_string(),
            self.network_name.clone(),
            "--network-secret".to_string(),
            self.network_secret.clone(),
            "--ipv4".to_string(),
            self.virtual_ipv4.clone(),
            "--private-mode".to_string(),
            if self.private_mode { "true" } else { "false" }.to_string(),
        ]);
        if self.mtu > 0 {
            args.push("--mtu".to_string());
            args.push(self.mtu.to_string());
        }
        for peer in &self.bootstrap_peers {
            args.push("--peers".to_string());
            args.push(peer.clone());
        }
        for cidr in &self.subnet_proxies {
            args.push("-n".to_string());
            args.push(cidr.clone());
        }
        for pf in &self.port_forwards {
            args.push("--port-forward".to_string());
            args.push(format!("{}://{}/{}", pf.proto, pf.local_addr, pf.remote_addr));
        }
        if self.relay_only {
            args.push("--disable-p2p".to_string());
        }
        if self.kcp_proxy {
            args.push("--enable-kcp-proxy".to_string());
        }
        if self.latency_first {
            args.push("--latency-first".to_string());
        }
        args
    }

    /// Exports an EasyTier TOML configuration file (used by Game LAN export & multi-instance `-c`).
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("ipv4 = \"{}\"\n", self.virtual_ipv4));
        out.push_str("[network_identity]\n");
        out.push_str(&format!("network_name = \"{}\"\n", self.network_name));
        out.push_str(&format!("network_secret = \"{}\"\n\n", self.network_secret));

        for peer in &self.bootstrap_peers {
            out.push_str(&format!("[[peer]]\nuri = \"{peer}\"\n\n"));
        }
        for cidr in &self.subnet_proxies {
            out.push_str(&format!("[[proxy_network]]\ncidr = \"{cidr}\"\n\n"));
        }
        for pf in &self.port_forwards {
            out.push_str(&format!(
                "[[port_forward]]\nbind_addr = \"{}\"\ndst_addr = \"{}\"\nproto = \"{}\"\n\n",
                pf.local_addr, pf.remote_addr, pf.proto
            ));
        }

        out.push_str("[flags]\n");
        out.push_str(&format!("no_tun = {}\n", !self.enable_tun));
        out.push_str(&format!("private_mode = {}\n", self.private_mode));
        out.push_str(&format!("disable_p2p = {}\n", self.relay_only));
        out.push_str(&format!("enable_kcp_proxy = {}\n", self.kcp_proxy));
        out.push_str(&format!("latency_first = {}\n", self.latency_first));
        if self.mtu > 0 {
            out.push_str(&format!("mtu = {}\n", self.mtu));
        }
        out
    }
}

/// Manages the lifecycle of the bundled `easytier-core` sidecar child process.
pub struct SidecarManager {
    binary_path: PathBuf,
    child: Option<Child>,
}

impl SidecarManager {
    pub fn new(binary_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
            child: None,
        }
    }

    pub fn start(&mut self, cfg: &MeshLaunchConfig) -> io::Result<()> {
        self.stop();
        let mut cmd = Command::new(&self.binary_path);
        cmd.args(cfg.to_cli_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let child = cmd.spawn()?;
        self.child = Some(child);
        Ok(())
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for SidecarManager {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> MeshLaunchConfig {
        MeshLaunchConfig {
            network_name: "rh-s9k2m7-ch_squad".to_string(),
            network_secret: "secret-abc".to_string(),
            bootstrap_peers: vec!["udp://voice.rushhush.local:11010".to_string()],
            virtual_ipv4: "10.144.12.2/24".to_string(),
            relay_only: false,
            private_mode: true,
            enable_tun: false,
            kcp_proxy: true,
            latency_first: true,
            mtu: 1380,
            subnet_proxies: vec!["192.168.1.50/32".to_string()],
            port_forwards: vec![PortForward {
                proto: "udp".to_string(),
                local_addr: "127.0.0.1:29100".to_string(),
                remote_addr: "10.144.12.5:19100".to_string(),
            }],
        }
    }

    #[test]
    fn cli_args_enforce_no_tun_and_private_mode() {
        let args = sample_config().to_cli_args();
        assert!(args.contains(&"--no-tun".to_string()));
        assert!(args.contains(&"--private-mode".to_string()));
        assert!(args.contains(&"true".to_string()));
        assert!(args.contains(&"--enable-kcp-proxy".to_string()));
        assert!(args.contains(&"--latency-first".to_string()));
        assert!(args.contains(&"udp://127.0.0.1:29100/10.144.12.5:19100".to_string()));
        assert!(!args.contains(&"--disable-p2p".to_string()));
    }

    #[test]
    fn toml_export_contains_isolation_and_game_lan_flags() {
        let toml = sample_config().to_toml();
        assert!(toml.contains("network_name = \"rh-s9k2m7-ch_squad\""));
        assert!(toml.contains("private_mode = true"));
        assert!(toml.contains("no_tun = true"));
        assert!(toml.contains("enable_kcp_proxy = true"));
        assert!(toml.contains("cidr = \"192.168.1.50/32\""));
        assert!(toml.contains("mtu = 1380"));
    }
}
