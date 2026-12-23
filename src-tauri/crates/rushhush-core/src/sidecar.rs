//! EasyTier Sidecar launcher, userspace port-forward mapping, and TOML config exporter.
//! Aligns with rushhush-docs/specs/mesh-ticket.md (LGPL-3.0 isolated process).

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::plugin_ipc::{generate_ipc_token, verify_token_constant_time};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Self-reexec flag used when launching the elevated Windows sidecar helper via UAC.
pub const ELEVATED_SIDECAR_FLAG: &str = "--elevated-sidecar";

/// Maximum number of stdout/stderr lines retained in the sidecar ring buffer.
pub const MAX_SIDECAR_LOG_LINES: usize = 120;

static ELEVATED_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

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
            let mut added_listener = false;
            for listener in &self.listeners {
                if !listener.trim().is_empty() {
                    args.push("-l".to_string());
                    args.push(listener.trim().to_string());
                    added_listener = true;
                }
            }
            if !added_listener {
                args.push("-l".to_string());
                args.push("tcp://0.0.0.0:0".to_string());
                args.push("-l".to_string());
                args.push("udp://0.0.0.0:0".to_string());
            }
        }
        args.push("--rpc-portal".to_string());
        args.push("127.0.0.1:0".to_string());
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
    }

    let manifest_binaries = crate::dev_asset_root().join("binaries");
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

/// Returns `true` if the current process already has elevated privileges
/// (Administrator on Windows, always `true` on non-Windows since UAC is Windows-only).
pub fn is_process_elevated() -> bool {
    #[cfg(windows)]
    {
        use std::mem::size_of;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut ret_len: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            );
            CloseHandle(token);
            ok != 0 && elevation.TokenIsElevated != 0
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ElevatedLaunchSpec {
    port: u16,
    token: String,
    binary_path: PathBuf,
    args: Vec<String>,
    current_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum HelperEvent {
    Hello {
        token: String,
        ok: bool,
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        error: Option<String>,
    },
    Log {
        line: String,
    },
    Exited {
        code: Option<i32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperCmd {
    cmd: String,
}

fn push_log_line(logs: &Arc<Mutex<VecDeque<String>>>, line: String) {
    if let Ok(mut guard) = logs.lock() {
        if guard.len() >= MAX_SIDECAR_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line);
    }
}

fn send_helper_event(stream: &Arc<Mutex<TcpStream>>, ev: &HelperEvent) -> io::Result<()> {
    let mut line = serde_json::to_string(ev)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut guard = stream
        .lock()
        .map_err(|_| io::Error::other("helper stream lock poisoned"))?;
    guard.write_all(line.as_bytes())?;
    guard.flush()
}

fn spawn_helper_pipe_drainer<R: io::Read + Send + 'static>(
    reader: R,
    tag: &'static str,
    stream: Arc<Mutex<TcpStream>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("easytier-helper-{tag}"))
        .spawn(move || {
            let buf = BufReader::new(reader);
            for line in buf.lines() {
                match line {
                    Ok(text) => {
                        let _ = send_helper_event(
                            &stream,
                            &HelperEvent::Log {
                                line: format!("[{tag}] {text}"),
                            },
                        );
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("spawn helper pipe drainer")
}

/// Entrypoint for the UAC-elevated `--elevated-sidecar <req_file>` helper mode.
/// Reads and deletes `<req_file>`, connects back to the parent over authenticated loopback TCP,
/// runs `easytier-core` hidden, streams stdout/stderr logs, and exits cleanly when told to stop
/// or when the parent disconnects.
pub fn maybe_run_elevated_sidecar_helper() -> Option<i32> {
    let mut args = std::env::args_os();
    let _exe = args.next()?;
    let flag = args.next()?;
    if flag.to_string_lossy() != ELEVATED_SIDECAR_FLAG {
        return None;
    }
    let req_path = PathBuf::from(args.next()?);
    let raw = match fs::read_to_string(&req_path) {
        Ok(s) => s,
        Err(_) => {
            let _ = fs::remove_file(&req_path);
            return Some(2);
        }
    };
    let _ = fs::remove_file(&req_path);

    let spec: ElevatedLaunchSpec = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return Some(3),
    };

    let addr: SocketAddr = format!("127.0.0.1:{}", spec.port).parse().ok()?;
    let stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(_) => return Some(4),
    };
    let _ = stream.set_nodelay(true);
    let ctrl_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return Some(4),
    };
    let writer = Arc::new(Mutex::new(stream));

    let mut cmd = Command::new(&spec.binary_path);
    if let Some(dir) = &spec.current_dir {
        if !dir.as_os_str().is_empty() {
            cmd.current_dir(dir);
        }
    } else if let Some(parent) = spec.binary_path.parent() {
        if !parent.as_os_str().is_empty() {
            cmd.current_dir(parent);
        }
    }
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = send_helper_event(
                &writer,
                &HelperEvent::Hello {
                    token: spec.token,
                    ok: false,
                    pid: None,
                    error: Some(format!("启动 easytier-core 失败: {e}")),
                },
            );
            return Some(5);
        }
    };

    let child_pid = child.id();
    if send_helper_event(
        &writer,
        &HelperEvent::Hello {
            token: spec.token,
            ok: true,
            pid: Some(child_pid),
            error: None,
        },
    )
    .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return Some(6);
    }

    let drain_out = child
        .stdout
        .take()
        .map(|s| spawn_helper_pipe_drainer(s, "stdout", Arc::clone(&writer)));
    let drain_err = child
        .stderr
        .take()
        .map(|s| spawn_helper_pipe_drainer(s, "stderr", Arc::clone(&writer)));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_ctrl = Arc::clone(&stop_flag);
    let _ = thread::Builder::new()
        .name("easytier-helper-ctrl".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(ctrl_stream);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        stop_ctrl.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {
                        if let Ok(cmd) = serde_json::from_str::<HelperCmd>(line.trim()) {
                            if cmd.cmd == "stop" {
                                stop_ctrl.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                }
            }
        });

    let exit_code: Option<i32> = loop {
        if stop_flag.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Some(0);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(_) => break None,
        }
    };

    // Give stdout/stderr drainers a brief moment to flush trailing error lines.
    thread::sleep(Duration::from_millis(120));
    let _ = send_helper_event(&writer, &HelperEvent::Exited { code: exit_code });
    if let Ok(guard) = writer.lock() {
        let _ = guard.shutdown(Shutdown::Both);
    }
    drop(drain_out);
    drop(drain_err);
    Some(0)
}

fn spawn_elevated_reader_thread(
    reader: BufReader<TcpStream>,
    alive: Arc<AtomicBool>,
    logs: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("easytier-elevated-rx".to_string())
        .spawn(move || {
            let mut buf = reader;
            let mut line = String::new();
            loop {
                line.clear();
                match buf.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => match serde_json::from_str::<HelperEvent>(line.trim()) {
                        Ok(HelperEvent::Log { line }) => push_log_line(&logs, line),
                        Ok(HelperEvent::Exited { code }) => {
                            if let Some(c) = code {
                                if c != 0 {
                                    push_log_line(
                                        &logs,
                                        format!("[host] easytier-core exited with code {c}"),
                                    );
                                }
                            }
                            break;
                        }
                        _ => {}
                    },
                }
            }
            alive.store(false, Ordering::SeqCst);
        })
        .expect("spawn elevated reader thread")
}

struct ElevatedSidecarHandle {
    pid: u32,
    alive: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<TcpStream>>>,
    reader_thread: Option<JoinHandle<()>>,
}

impl ElevatedSidecarHandle {
    fn from_connected(
        stream: TcpStream,
        expected_token: &str,
        logs: Arc<Mutex<VecDeque<String>>>,
    ) -> io::Result<Self> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut first_line = String::new();
        let n = reader.read_line(&mut first_line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "提权助手连接后立即断开",
            ));
        }
        let hello: HelperEvent = serde_json::from_str(first_line.trim())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("提权握手无效: {e}")))?;
        let pid = match hello {
            HelperEvent::Hello {
                token,
                ok,
                pid,
                error,
            } => {
                if !verify_token_constant_time(expected_token, &token) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "提权助手鉴权令牌不匹配",
                    ));
                }
                if !ok {
                    return Err(io::Error::other(
                        error.unwrap_or_else(|| "提权助手启动 easytier-core 失败".to_string()),
                    ));
                }
                pid.unwrap_or(0)
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "提权助手未返回 Hello 握手帧",
                ));
            }
        };

        // Switch back to blocking reads without timeout so idle healthy sessions stay connected.
        let _ = reader.get_ref().set_read_timeout(None);
        let alive = Arc::new(AtomicBool::new(true));
        let reader_thread = spawn_elevated_reader_thread(reader, Arc::clone(&alive), logs);
        Ok(Self {
            pid,
            alive,
            stream: Arc::new(Mutex::new(Some(stream))),
            reader_thread: Some(reader_thread),
        })
    }

    fn is_running(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.stream.lock() {
            if let Some(mut s) = guard.take() {
                let _ = s.write_all(b"{\"cmd\":\"stop\"}\n");
                let _ = s.flush();
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        if let Some(j) = self.reader_thread.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn start_elevated_windows_sidecar(
    binary_path: &Path,
    args: Vec<String>,
    logs: Arc<Mutex<VecDeque<String>>>,
) -> io::Result<ElevatedSidecarHandle> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let token = generate_ipc_token();
    let current_dir = binary_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);

    let seq = ELEVATED_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let req_path = std::env::temp_dir().join(format!(
        "rh-et-elev-{}-{}.json",
        std::process::id(),
        seq
    ));
    let spec = ElevatedLaunchSpec {
        port,
        token: token.clone(),
        binary_path: binary_path.to_path_buf(),
        args,
        current_dir,
    };
    let spec_json = serde_json::to_vec(&spec)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&req_path, spec_json)?;

    let helper_exe = std::env::current_exe().inspect_err(|_| {
        let _ = fs::remove_file(&req_path);
    })?;
    let verb = to_wide_null("runas");
    let file = to_wide_null(&helper_exe.to_string_lossy());
    let params = to_wide_null(&format!(
        "{ELEVATED_SIDECAR_FLAG} \"{}\"",
        req_path.to_string_lossy()
    ));

    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.nShow = SW_HIDE;

    let launched = unsafe { ShellExecuteExW(&mut sei) };
    if launched == 0 {
        let err_code = unsafe { GetLastError() };
        let _ = fs::remove_file(&req_path);
        if err_code == ERROR_CANCELLED {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "已取消管理员权限授权（Windows 创建 TUN 虚拟网卡需要管理员权限）",
            ));
        }
        return Err(io::Error::from_raw_os_error(err_code as i32));
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let accepted = loop {
        match listener.accept() {
            Ok((stream, _)) => break Ok(stream),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if !sei.hProcess.is_null() {
                    let mut exit_code: u32 = 0;
                    let ok = unsafe { GetExitCodeProcess(sei.hProcess, &mut exit_code) };
                    if ok != 0 && exit_code != STILL_ACTIVE as u32 {
                        break Err(io::Error::other(format!(
                            "提权助手在连接前退出 (code={exit_code})"
                        )));
                    }
                }
                if Instant::now() >= deadline {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "等待提权助手连接超时",
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => break Err(e),
        }
    };

    if !sei.hProcess.is_null() {
        unsafe { CloseHandle(sei.hProcess) };
    }

    let stream = accepted.inspect_err(|_| {
        let _ = fs::remove_file(&req_path);
    })?;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let handle = ElevatedSidecarHandle::from_connected(stream, &token, logs)?;
    let _ = fs::remove_file(&req_path);
    Ok(handle)
}

enum RunningSidecar {
    Direct(Child),
    Elevated(ElevatedSidecarHandle),
}

/// Manages the lifecycle of the bundled `easytier-core` sidecar child process.
pub struct SidecarManager {
    binary_path: PathBuf,
    running: Option<RunningSidecar>,
    logs: Arc<Mutex<VecDeque<String>>>,
}

impl SidecarManager {
    pub fn new(binary_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
            running: None,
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

        #[cfg(windows)]
        if cfg.enable_tun && !is_process_elevated() {
            let elevated = start_elevated_windows_sidecar(
                &self.binary_path,
                cfg.to_cli_args(),
                Arc::clone(&self.logs),
            )?;
            self.running = Some(RunningSidecar::Elevated(elevated));
            return Ok(());
        }

        let mut cmd = Command::new(&self.binary_path);
        if let Some(parent) = self.binary_path.parent() {
            if !parent.as_os_str().is_empty() {
                cmd.current_dir(parent);
            }
        }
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
        self.running = Some(RunningSidecar::Direct(child));
        Ok(())
    }

    pub fn is_running(&mut self) -> bool {
        match self.running.as_mut() {
            Some(RunningSidecar::Direct(c)) => match c.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) | Err(_) => {
                    self.running = None;
                    false
                }
            },
            Some(RunningSidecar::Elevated(h)) => {
                if h.is_running() {
                    true
                } else {
                    self.running = None;
                    false
                }
            }
            None => false,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self.running.as_ref() {
            Some(RunningSidecar::Direct(c)) => Some(c.id()),
            Some(RunningSidecar::Elevated(h)) => Some(h.pid),
            None => None,
        }
    }

    pub fn recent_logs(&self) -> Vec<String> {
        match self.logs.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            match running {
                RunningSidecar::Direct(mut c) => {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                RunningSidecar::Elevated(mut h) => {
                    h.stop();
                }
            }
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
        assert!(args.contains(&"tcp://0.0.0.0:0".to_string()));
        assert!(args.contains(&"udp://0.0.0.0:0".to_string()));
        assert!(args.contains(&"--rpc-portal".to_string()));
        assert!(args.contains(&"127.0.0.1:0".to_string()));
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

    #[test]
    fn elevated_protocol_roundtrip_streams_logs_and_stops_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_ipc_token();
        let helper_token = token.clone();
        let got_stop = Arc::new(AtomicBool::new(false));
        let got_stop_clone = Arc::clone(&got_stop);

        let helper = thread::spawn(move || {
            let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let writer = Arc::new(Mutex::new(stream.try_clone().unwrap()));
            send_helper_event(
                &writer,
                &HelperEvent::Hello {
                    token: helper_token,
                    ok: true,
                    pid: Some(42424),
                    error: None,
                },
            )
            .unwrap();
            send_helper_event(
                &writer,
                &HelperEvent::Log {
                    line: "[stderr] tun ready".to_string(),
                },
            )
            .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 && line.contains("\"stop\"") {
                got_stop_clone.store(true, Ordering::SeqCst);
            }
            let _ = send_helper_event(&writer, &HelperEvent::Exited { code: Some(0) });
        });

        let (server_stream, _) = listener.accept().unwrap();
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        let mut handle =
            ElevatedSidecarHandle::from_connected(server_stream, &token, Arc::clone(&logs))
                .unwrap();
        assert_eq!(handle.pid, 42424);
        assert!(handle.is_running());

        for _ in 0..40 {
            if logs
                .lock()
                .map(|g| g.iter().any(|l| l.contains("tun ready")))
                .unwrap_or(false)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(logs.lock().unwrap().iter().any(|l| l.contains("tun ready")));

        handle.stop();
        assert!(!handle.is_running());
        helper.join().unwrap();
        assert!(got_stop.load(Ordering::SeqCst));
    }
}
