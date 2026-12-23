//! EasyTier Sidecar launcher, userspace port-forward mapping, and TOML config exporter.
//! Aligns with rushhush-docs/specs/mesh-ticket.md (LGPL-3.0 isolated process).

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde::{Deserialize, Serialize};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum number of stdout/stderr lines retained in the sidecar ring buffer.
pub const MAX_SIDECAR_LOG_LINES: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForward {
    pub proto: String, // "udp" | "tcp"
    pub local_addr: String,
    pub remote_addr: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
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
    // Extended easytier-game parity options (all default/backwards-compatible)
    pub hostname: Option<String>,
    pub dhcp: bool,
    pub enable_udp_broadcast_relay: bool,
    pub quic_proxy: bool,
    pub disable_kcp_input: bool,
    pub disable_quic_input: bool,
    pub default_protocol: Option<String>,
    pub compression: Option<String>,
    pub p2p_only: bool,
    pub disable_udp_hole_punching: bool,
    pub disable_tcp_hole_punching: bool,
    pub disable_sym_hole_punching: bool,
    pub disable_upnp: bool,
    pub disable_ipv6: bool,
    pub disable_encryption: bool,
    pub encryption_algorithm: Option<String>,
    pub dev_name: Option<String>,
    pub multi_thread: bool,
    pub multi_thread_count: Option<u8>,
    pub use_smoltcp: bool,
    pub bind_device: bool,
    pub no_listener: bool,
    pub listeners: Vec<String>,
    pub socks5_port: Option<u16>,
    pub accept_dns: bool,
    pub console_log_level: Option<String>,
}

impl MeshLaunchConfig {
    /// Builds CLI arguments aligned with specs/mesh-ticket.md and verified `easytier-core --help` flags.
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
        ]);
        if self.dhcp {
            args.push("-d".to_string());
            args.push("true".to_string());
        } else if !self.virtual_ipv4.trim().is_empty() {
            args.push("--ipv4".to_string());
            args.push(self.virtual_ipv4.clone());
        }
        args.extend([
            "--private-mode".to_string(),
            if self.private_mode { "true" } else { "false" }.to_string(),
        ]);
        if let Some(host) = self.hostname.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--hostname".to_string());
            args.push(host.to_string());
        }
        if let Some(dev) = self.dev_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--dev-name".to_string());
            args.push(dev.to_string());
        }
        if self.mtu > 0 {
            args.push("--mtu".to_string());
            args.push(self.mtu.to_string());
        }
        for peer in &self.bootstrap_peers {
            if !peer.trim().is_empty() {
                args.push("--peers".to_string());
                args.push(peer.trim().to_string());
            }
        }
        if self.no_listener {
            args.push("--no-listener".to_string());
        } else {
            for listener in &self.listeners {
                if !listener.trim().is_empty() {
                    args.push("-l".to_string());
                    args.push(listener.trim().to_string());
                }
            }
        }
        for cidr in &self.subnet_proxies {
            if !cidr.trim().is_empty() {
                args.push("-n".to_string());
                args.push(cidr.trim().to_string());
            }
        }
        for pf in &self.port_forwards {
            args.push("--port-forward".to_string());
            args.push(format!("{}://{}/{}", pf.proto, pf.local_addr, pf.remote_addr));
        }
        if let Some(proto) = self
            .default_protocol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        {
            args.push("--default-protocol".to_string());
            args.push(proto.to_ascii_lowercase());
        }
        if let Some(comp) = self
            .compression
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        {
            args.push("--compression".to_string());
            args.push(comp.to_ascii_lowercase());
        }
        if self.relay_only {
            args.push("--disable-p2p".to_string());
        } else if self.p2p_only {
            args.push("--p2p-only".to_string());
            args.push("true".to_string());
        }
        if self.disable_udp_hole_punching {
            args.push("--disable-udp-hole-punching".to_string());
            args.push("true".to_string());
        }
        if self.disable_tcp_hole_punching {
            args.push("--disable-tcp-hole-punching".to_string());
            args.push("true".to_string());
        }
        if self.disable_sym_hole_punching {
            args.push("--disable-sym-hole-punching".to_string());
            args.push("true".to_string());
        }
        if self.disable_upnp {
            args.push("--disable-upnp".to_string());
            args.push("true".to_string());
        }
        if self.disable_ipv6 {
            args.push("--disable-ipv6".to_string());
            args.push("true".to_string());
        }
        if self.disable_encryption {
            args.push("--disable-encryption".to_string());
            args.push("true".to_string());
        } else if let Some(alg) = self
            .encryption_algorithm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("aes-gcm"))
        {
            args.push("--encryption-algorithm".to_string());
            args.push(alg.to_ascii_lowercase());
        }
        if self.enable_udp_broadcast_relay {
            args.push("--enable-udp-broadcast-relay".to_string());
            args.push("true".to_string());
        }
        if self.kcp_proxy {
            args.push("--enable-kcp-proxy".to_string());
        }
        if self.disable_kcp_input {
            args.push("--disable-kcp-input".to_string());
            args.push("true".to_string());
        }
        if self.quic_proxy {
            args.push("--enable-quic-proxy".to_string());
            args.push("true".to_string());
        }
        if self.disable_quic_input {
            args.push("--disable-quic-input".to_string());
            args.push("true".to_string());
        }
        if self.latency_first {
            args.push("--latency-first".to_string());
        }
        if self.multi_thread {
            args.push("--multi-thread".to_string());
            args.push("true".to_string());
            // easytier-core requires --multi-thread-count > 2 when explicitly supplied.
            if let Some(cnt) = self.multi_thread_count.filter(|&c| c > 2) {
                args.push("--multi-thread-count".to_string());
                args.push(cnt.to_string());
            }
        }
        if self.use_smoltcp {
            args.push("--use-smoltcp".to_string());
            args.push("true".to_string());
        }
        if self.bind_device {
            args.push("--bind-device".to_string());
            args.push("true".to_string());
        }
        if let Some(port) = self.socks5_port.filter(|&p| p > 0) {
            args.push("--socks5".to_string());
            args.push(port.to_string());
        }
        if self.accept_dns {
            args.push("--accept-dns".to_string());
            args.push("true".to_string());
        }
        if let Some(lvl) = self
            .console_log_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            args.push("--console-log-level".to_string());
            args.push(lvl.to_ascii_lowercase());
        }
        args
    }

    /// Formats the CLI argument list with `--network-secret` redacted for safe UI preview.
    pub fn to_redacted_cli_preview(&self) -> String {
        let mut args = self.to_cli_args();
        let mut i = 0;
        while i + 1 < args.len() {
            if args[i] == "--network-secret" {
                args[i + 1] = "***".to_string();
                i += 2;
                continue;
            }
            i += 1;
        }
        args.into_iter()
            .map(|a| {
                if a.contains(' ') {
                    format!("\"{a}\"")
                } else {
                    a
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Exports an EasyTier TOML configuration file (used by Game LAN export & multi-instance `-c`).
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        if self.dhcp {
            out.push_str("dhcp = true\n");
        } else if !self.virtual_ipv4.trim().is_empty() {
            out.push_str(&format!("ipv4 = \"{}\"\n", self.virtual_ipv4));
        }
        if let Some(host) = self.hostname.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.push_str(&format!("hostname = \"{host}\"\n"));
        }
        if !self.no_listener && !self.listeners.is_empty() {
            let list = self
                .listeners
                .iter()
                .map(|l| format!("\"{}\"", l.trim()))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("listeners = [{list}]\n"));
        } else if self.no_listener {
            out.push_str("listeners = []\n");
        }
        if let Some(port) = self.socks5_port.filter(|&p| p > 0) {
            out.push_str(&format!("socks5_proxy = \"socks5://127.0.0.1:{port}\"\n"));
        }
        out.push_str("[network_identity]\n");
        out.push_str(&format!("network_name = \"{}\"\n", self.network_name));
        out.push_str(&format!("network_secret = \"{}\"\n\n", self.network_secret));

        for peer in &self.bootstrap_peers {
            if !peer.trim().is_empty() {
                out.push_str(&format!("[[peer]]\nuri = \"{}\"\n\n", peer.trim()));
            }
        }
        for cidr in &self.subnet_proxies {
            if !cidr.trim().is_empty() {
                out.push_str(&format!("[[proxy_network]]\ncidr = \"{}\"\n\n", cidr.trim()));
            }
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
        if self.p2p_only && !self.relay_only {
            out.push_str("p2p_only = true\n");
        }
        out.push_str(&format!("enable_kcp_proxy = {}\n", self.kcp_proxy));
        if self.disable_kcp_input {
            out.push_str("disable_kcp_input = true\n");
        }
        if self.quic_proxy {
            out.push_str("enable_quic_proxy = true\n");
        }
        if self.disable_quic_input {
            out.push_str("disable_quic_input = true\n");
        }
        if self.enable_udp_broadcast_relay {
            out.push_str("enable_udp_broadcast_relay = true\n");
        }
        out.push_str(&format!("latency_first = {}\n", self.latency_first));
        if self.mtu > 0 {
            out.push_str(&format!("mtu = {}\n", self.mtu));
        }
        if let Some(proto) = self
            .default_protocol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        {
            out.push_str(&format!("default_protocol = \"{}\"\n", proto.to_ascii_lowercase()));
        }
        if let Some(comp) = self
            .compression
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        {
            out.push_str(&format!("data_compress_algo = \"{}\"\n", comp.to_ascii_lowercase()));
        }
        if self.disable_encryption {
            out.push_str("enable_encryption = false\n");
        } else if let Some(alg) = self
            .encryption_algorithm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!("encryption_algorithm = \"{}\"\n", alg.to_ascii_lowercase()));
        }
        if self.disable_udp_hole_punching {
            out.push_str("disable_udp_hole_punching = true\n");
        }
        if self.disable_tcp_hole_punching {
            out.push_str("disable_tcp_hole_punching = true\n");
        }
        if self.disable_sym_hole_punching {
            out.push_str("disable_sym_hole_punching = true\n");
        }
        if self.disable_upnp {
            out.push_str("disable_upnp = true\n");
        }
        if self.disable_ipv6 {
            out.push_str("disable_ipv6 = true\n");
        }
        if let Some(dev) = self.dev_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.push_str(&format!("dev_name = \"{dev}\"\n"));
        }
        if self.multi_thread {
            out.push_str("multi_thread = true\n");
            if let Some(cnt) = self.multi_thread_count.filter(|&c| c > 2) {
                out.push_str(&format!("multi_thread_count = {cnt}\n"));
            }
        }
        if self.use_smoltcp {
            out.push_str("use_smoltcp = true\n");
        }
        if self.bind_device {
            out.push_str("bind_device = true\n");
        }
        if self.accept_dns {
            out.push_str("accept_dns = true\n");
        }
        out
    }
}

/// Resolves `easytier-core` honoring an optional user-specified binary path override first.
pub fn resolve_easytier_binary_with_override(
    custom_path: Option<&str>,
    extra_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(raw);
        if candidate.exists() {
            return candidate;
        }
    }
    resolve_easytier_binary(extra_dirs)
}

/// Resolves `easytier-core` across caller-supplied extra dirs, exe dir, and dev binaries dir.
pub fn resolve_easytier_binary(extra_dirs: &[PathBuf]) -> PathBuf {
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
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "easytier-core-aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "easytier-core-aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "easytier-core-x86_64-apple-darwin"
    } else {
        exe_name
    };

    for dir in extra_dirs {
        for name in [exe_name, triple_name] {
            let candidate = dir.join(name);
            if candidate.exists() {
                return candidate;
            }
        }
        let nested = dir.join("binaries").join(triple_name);
        if nested.exists() {
            return nested;
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(exe_name),
                dir.join(triple_name),
                dir.join("binaries").join(exe_name),
                dir.join("binaries").join(triple_name),
            ] {
                if candidate.exists() {
                    return candidate;
                }
            }
        }
        if let Some(resources_dir) = crate::plugin_manifest::macos_bundle_resources_dir_for_exe(&exe) {
            for candidate in [
                resources_dir.join(exe_name),
                resources_dir.join(triple_name),
                resources_dir.join("binaries").join(exe_name),
                resources_dir.join("binaries").join(triple_name),
            ] {
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }

    let manifest_binaries = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("binaries");
    for name in [triple_name, exe_name] {
        let candidate = manifest_binaries.join(name);
        if candidate.exists() {
            return candidate;
        }
    }
    manifest_binaries.join(triple_name)
}

fn spawn_log_drainer<R: io::Read + Send + 'static>(
    reader: R,
    tag: &'static str,
    logs: Arc<Mutex<VecDeque<String>>>,
) {
    let _ = thread::Builder::new()
        .name(format!("easytier-drain-{tag}"))
        .spawn(move || {
            let buf = BufReader::new(reader);
            for line in buf.lines() {
                match line {
                    Ok(text) => {
                        if let Ok(mut guard) = logs.lock() {
                            if guard.len() >= MAX_SIDECAR_LOG_LINES {
                                guard.pop_front();
                            }
                            guard.push_back(format!("[{tag}] {text}"));
                        }
                    }
                    Err(_) => break,
                }
            }
        });
}

/// Manages the lifecycle of the bundled `easytier-core` sidecar child process.
pub struct SidecarManager {
    binary_path: PathBuf,
    child: Option<Child>,
    logs: Arc<Mutex<VecDeque<String>>>,
}

impl SidecarManager {
    pub fn new(binary_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
            child: None,
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_SIDECAR_LOG_LINES))),
        }
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary_path
    }

    pub fn set_binary_path(&mut self, path: impl Into<PathBuf>) {
        self.binary_path = path.into();
    }

    pub fn start(&mut self, cfg: &MeshLaunchConfig) -> io::Result<()> {
        self.stop();
        if let Ok(mut guard) = self.logs.lock() {
            guard.clear();
        }
        let mut cmd = Command::new(&self.binary_path);
        cmd.args(cfg.to_cli_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        if let Some(stdout) = child.stdout.take() {
            spawn_log_drainer(stdout, "stdout", Arc::clone(&self.logs));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_drainer(stderr, "stderr", Arc::clone(&self.logs));
        }
        self.child = Some(child);
        Ok(())
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => match c.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    false
                }
            },
            None => false,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn recent_logs(&self) -> Vec<String> {
        match self.logs.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(_) => Vec::new(),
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
            ..Default::default()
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

    #[test]
    fn mesh_launch_config_serde_roundtrip() {
        let cfg = sample_config();
        let json = serde_json::to_string(&cfg).expect("serialize MeshLaunchConfig");
        let parsed: MeshLaunchConfig =
            serde_json::from_str(&json).expect("deserialize MeshLaunchConfig");
        assert_eq!(parsed.network_name, cfg.network_name);
        assert_eq!(parsed.port_forwards, cfg.port_forwards);
        assert_eq!(parsed.mtu, cfg.mtu);
    }

    #[test]
    fn log_drainer_is_bounded_and_tags_output() {
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        let mut input = String::new();
        for i in 0..150 {
            input.push_str(&format!("line-{i}\n"));
        }
        spawn_log_drainer(io::Cursor::new(input.into_bytes()), "stdout", Arc::clone(&logs));
        for _ in 0..100 {
            if logs.lock().map(|g| g.len() == MAX_SIDECAR_LOG_LINES).unwrap_or(false) {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let guard = logs.lock().unwrap();
        assert_eq!(guard.len(), MAX_SIDECAR_LOG_LINES);
        assert_eq!(guard.front().map(String::as_str), Some("[stdout] line-30"));
        assert_eq!(guard.back().map(String::as_str), Some("[stdout] line-149"));
    }

    #[test]
    fn cli_args_handle_dhcp_multithread_and_redaction() {
        let cfg = MeshLaunchConfig {
            dhcp: true,
            virtual_ipv4: "10.144.12.2/24".to_string(),
            network_secret: "super-secret-xyz".to_string(),
            enable_tun: true,
            enable_udp_broadcast_relay: true,
            quic_proxy: true,
            multi_thread: true,
            multi_thread_count: Some(2),
            default_protocol: Some("udp".to_string()),
            compression: Some("zstd".to_string()),
            ..Default::default()
        };
        let args = cfg.to_cli_args();
        assert!(args.contains(&"-d".to_string()));
        assert!(!args.contains(&"--ipv4".to_string()));
        assert!(args.contains(&"--enable-udp-broadcast-relay".to_string()));
        assert!(args.contains(&"--enable-quic-proxy".to_string()));
        assert!(args.contains(&"--multi-thread".to_string()));
        // Must omit --multi-thread-count when <= 2 (easytier-core requires > 2).
        assert!(!args.contains(&"--multi-thread-count".to_string()));
        assert!(args.contains(&"--default-protocol".to_string()));
        assert!(args.contains(&"--compression".to_string()));

        let preview = cfg.to_redacted_cli_preview();
        assert!(preview.contains("--network-secret ***"));
        assert!(!preview.contains("super-secret-xyz"));
    }
}
