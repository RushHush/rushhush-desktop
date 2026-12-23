//! User-editable EasyTier configuration persisted inside the `rushhush.easytier`
//! plugin directory (`config.json`), aligned with `easytier-game` options while
//! keeping room identity (`networkName`, `networkSecret`, base `bootstrapPeers`,
//! ticket `virtualIpv4`) strictly synced with the active RushHush channel.

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plugin_manifest::user_plugins_dir;
use crate::sidecar::{MeshLaunchConfig, PortForward};

pub const ENV_EASYTIER_CONFIG_PATH: &str = "RUSHHUSH_EASYTIER_CONFIG_PATH";

pub const SUPPORTED_PROTOCOLS: &[&str] =
    &["auto", "udp", "tcp", "ws", "wss", "quic", "wg", "faketcp"];
pub const SUPPORTED_COMPRESSIONS: &[&str] = &["none", "zstd"];
pub const SUPPORTED_ENCRYPTION_ALGORITHMS: &[&str] =
    &["aes-gcm", "aes-256-gcm", "chacha20", "xor"];
pub const SUPPORTED_LOG_LEVELS: &[&str] = &["off", "error", "warn", "info", "debug", "trace"];
const VALID_PEER_SCHEMES: &[&str] = &["tcp", "udp", "ws", "wss", "quic", "wg", "faketcp", "ring"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpAssignMode {
    #[default]
    Ticket,
    Dhcp,
    Static,
}

impl IpAssignMode {
    pub const ALL: &'static [IpAssignMode] = &[
        IpAssignMode::Ticket,
        IpAssignMode::Dhcp,
        IpAssignMode::Static,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            IpAssignMode::Ticket => "跟随频道票据",
            IpAssignMode::Dhcp => "DHCP 自动",
            IpAssignMode::Static => "静态 IP",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EasyTierUserConfig {
    // Group 1: Basic (channel-synced room; no standalone room override)
    pub hostname: String,
    pub ip_mode: IpAssignMode,
    pub static_ipv4: String,
    pub extra_peers: Vec<String>,

    // Group 2: Game acceleration & LAN broadcast
    pub enable_udp_broadcast_relay: bool,
    pub latency_first: bool,
    pub enable_kcp_proxy: bool,
    pub enable_quic_proxy: bool,
    pub disable_kcp_input: bool,
    pub disable_quic_input: bool,
    pub default_protocol: String,
    pub compression: String,

    // Group 3: NAT traversal, privacy & encryption
    pub disable_p2p: bool,
    pub p2p_only: bool,
    pub disable_udp_hole_punching: bool,
    pub disable_tcp_hole_punching: bool,
    pub disable_sym_hole_punching: bool,
    pub disable_upnp: bool,
    pub disable_ipv6: bool,
    pub disable_encryption: bool,
    pub encryption_algorithm: String,

    // Group 4: Virtual NIC, subnet proxy & port forward
    pub no_tun: bool,
    pub dev_name: String,
    pub mtu: u16,
    pub multi_thread: bool,
    pub multi_thread_count: u8,
    pub use_smoltcp: bool,
    pub bind_device: bool,
    pub no_listener: bool,
    pub listeners: Vec<String>,
    pub extra_subnet_proxies: Vec<String>,
    pub extra_port_forwards: Vec<PortForward>,
    pub socks5_port: Option<u16>,
    pub accept_dns: bool,

    // Group 5: Core binary & logging
    pub custom_binary_path: String,
    pub console_log_level: String,
}

impl Default for EasyTierUserConfig {
    fn default() -> Self {
        Self {
            hostname: String::new(),
            ip_mode: IpAssignMode::Ticket,
            static_ipv4: String::new(),
            extra_peers: Vec::new(),

            enable_udp_broadcast_relay: false,
            latency_first: true,
            enable_kcp_proxy: false,
            enable_quic_proxy: false,
            disable_kcp_input: false,
            disable_quic_input: false,
            default_protocol: "auto".to_string(),
            compression: "none".to_string(),

            disable_p2p: false,
            p2p_only: false,
            disable_udp_hole_punching: false,
            disable_tcp_hole_punching: false,
            disable_sym_hole_punching: false,
            disable_upnp: false,
            disable_ipv6: false,
            disable_encryption: false,
            encryption_algorithm: "aes-gcm".to_string(),

            no_tun: false,
            dev_name: String::new(),
            mtu: 1380,
            multi_thread: false,
            multi_thread_count: 2,
            use_smoltcp: false,
            bind_device: false,
            no_listener: false,
            listeners: Vec::new(),
            extra_subnet_proxies: Vec::new(),
            extra_port_forwards: Vec::new(),
            socks5_port: None,
            accept_dns: false,

            custom_binary_path: String::new(),
            console_log_level: "warn".to_string(),
        }
    }
}

fn clean_list(items: &mut Vec<String>) {
    let mut out = Vec::with_capacity(items.len());
    for raw in items.iter() {
        let s = raw.trim();
        if !s.is_empty() && !out.iter().any(|existing: &String| existing == s) {
            out.push(s.to_string());
        }
    }
    *items = out;
}

fn merge_unique(base: &mut Vec<String>, extra: &[String]) {
    for raw in extra {
        let s = raw.trim();
        if !s.is_empty() && !base.iter().any(|existing| existing == s) {
            base.push(s.to_string());
        }
    }
}

fn is_valid_ipv4_or_cidr(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
        let Ok(_) = ip_part.parse::<Ipv4Addr>() else {
            return false;
        };
        matches!(prefix_part.parse::<u8>(), Ok(1..=32))
    } else {
        trimmed.parse::<Ipv4Addr>().is_ok()
    }
}

pub fn is_valid_peer_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if rest.trim().is_empty() {
        return false;
    }
    let lc = scheme.to_ascii_lowercase();
    VALID_PEER_SCHEMES.contains(&lc.as_str())
}

impl EasyTierUserConfig {
    pub fn sanitize(&mut self) {
        self.hostname = self.hostname.trim().to_string();
        self.static_ipv4 = self.static_ipv4.trim().to_string();
        self.dev_name = self.dev_name.trim().to_string();
        self.custom_binary_path = self.custom_binary_path.trim().to_string();

        clean_list(&mut self.extra_peers);
        clean_list(&mut self.listeners);
        clean_list(&mut self.extra_subnet_proxies);

        self.extra_port_forwards.retain(|pf| {
            !pf.proto.trim().is_empty()
                && !pf.local_addr.trim().is_empty()
                && !pf.remote_addr.trim().is_empty()
        });
        for pf in &mut self.extra_port_forwards {
            pf.proto = match pf.proto.trim().to_ascii_lowercase().as_str() {
                "tcp" => "tcp".to_string(),
                _ => "udp".to_string(),
            };
            pf.local_addr = pf.local_addr.trim().to_string();
            pf.remote_addr = pf.remote_addr.trim().to_string();
        }

        if self.mtu == 0 {
            self.mtu = 1380;
        } else {
            self.mtu = self.mtu.clamp(1200, 1500);
        }
        self.multi_thread_count = self.multi_thread_count.clamp(2, 16);
        if self.socks5_port == Some(0) {
            self.socks5_port = None;
        }

        let proto = self.default_protocol.trim().to_ascii_lowercase();
        self.default_protocol = if SUPPORTED_PROTOCOLS.contains(&proto.as_str()) {
            proto
        } else {
            "auto".to_string()
        };

        let comp = self.compression.trim().to_ascii_lowercase();
        self.compression = if SUPPORTED_COMPRESSIONS.contains(&comp.as_str()) {
            comp
        } else {
            "none".to_string()
        };

        let alg = self.encryption_algorithm.trim().to_ascii_lowercase();
        self.encryption_algorithm = if SUPPORTED_ENCRYPTION_ALGORITHMS.contains(&alg.as_str()) {
            alg
        } else {
            "aes-gcm".to_string()
        };

        let lvl = self.console_log_level.trim().to_ascii_lowercase();
        self.console_log_level = if SUPPORTED_LOG_LEVELS.contains(&lvl.as_str()) {
            lvl
        } else {
            "warn".to_string()
        };
    }

    /// Validates mutually exclusive flags and formats.
    /// Returns `Ok(warnings)` for non-fatal caveats or `Err(message)` for invalid config.
    pub fn validate(&self) -> Result<Vec<String>, String> {
        if self.disable_p2p && self.p2p_only {
            return Err("「仅中继模式 (禁用 P2P)」与「仅 P2P 直连模式」互斥，请取消其中一项。".to_string());
        }
        if self.ip_mode == IpAssignMode::Static && !is_valid_ipv4_or_cidr(&self.static_ipv4) {
            return Err("静态 IPv4 地址无效（示例：10.144.20.5/24）。".to_string());
        }
        for peer in &self.extra_peers {
            if !is_valid_peer_uri(peer) {
                return Err(format!(
                    "节点地址格式无效：{peer}（示例：tcp://host:11010 或 udp://host:11010）"
                ));
            }
        }
        for pf in &self.extra_port_forwards {
            let p = pf.proto.trim().to_ascii_lowercase();
            if p != "tcp" && p != "udp" {
                return Err(format!("端口转发协议仅支持 tcp / udp：{p}"));
            }
            if pf.local_addr.trim().is_empty() || pf.remote_addr.trim().is_empty() {
                return Err("端口转发的本地监听地址与目标地址不能为空。".to_string());
            }
        }

        let mut warnings = Vec::new();
        if self.enable_kcp_proxy && self.enable_quic_proxy {
            warnings.push("建议仅开启 KCP 代理或 QUIC 代理其中一项，避免协议开销叠加。".to_string());
        }
        if self.disable_encryption {
            warnings.push("关闭加密需确保同频道全部联机成员设置一致，否则无法互通。".to_string());
        }
        if self.enable_udp_broadcast_relay || !self.no_tun {
            warnings.push("Windows 下开启 TUN 网卡或 UDP 广播中继可能需要以管理员权限运行。".to_string());
        }
        if self.accept_dns {
            warnings.push("魔法 DNS 会修改系统 DNS 设置，请谨慎启用。".to_string());
        }
        Ok(warnings)
    }

    /// Merges all Game LAN tuning options onto a channel-issued `MeshLaunchConfig`.
    /// Room identity (`network_name`, `network_secret`, base `bootstrap_peers`) stays channel-synced.
    pub fn apply_to_game_lan_config(
        &self,
        mut base: MeshLaunchConfig,
        fallback_hostname: &str,
    ) -> MeshLaunchConfig {
        let host = if !self.hostname.trim().is_empty() {
            self.hostname.trim()
        } else {
            fallback_hostname.trim()
        };
        if !host.is_empty() {
            base.hostname = Some(host.to_string());
        }

        match self.ip_mode {
            IpAssignMode::Ticket => {
                base.dhcp = false;
            }
            IpAssignMode::Dhcp => {
                base.dhcp = true;
            }
            IpAssignMode::Static => {
                base.dhcp = false;
                if is_valid_ipv4_or_cidr(&self.static_ipv4) {
                    base.virtual_ipv4 = self.static_ipv4.trim().to_string();
                }
            }
        }

        merge_unique(&mut base.bootstrap_peers, &self.extra_peers);
        merge_unique(&mut base.subnet_proxies, &self.extra_subnet_proxies);
        for pf in &self.extra_port_forwards {
            if !base.port_forwards.contains(pf) {
                base.port_forwards.push(pf.clone());
            }
        }

        base.enable_tun = !self.no_tun;
        base.enable_udp_broadcast_relay = self.enable_udp_broadcast_relay;
        base.latency_first = self.latency_first;
        base.kcp_proxy = base.kcp_proxy || self.enable_kcp_proxy;
        base.quic_proxy = self.enable_quic_proxy;
        base.disable_kcp_input = self.disable_kcp_input;
        base.disable_quic_input = self.disable_quic_input;
        base.default_protocol = if self.default_protocol != "auto" {
            Some(self.default_protocol.clone())
        } else {
            None
        };
        base.compression = if self.compression != "none" {
            Some(self.compression.clone())
        } else {
            None
        };

        base.relay_only = base.relay_only || self.disable_p2p;
        base.p2p_only = !base.relay_only && self.p2p_only;
        base.disable_udp_hole_punching = self.disable_udp_hole_punching;
        base.disable_tcp_hole_punching = self.disable_tcp_hole_punching;
        base.disable_sym_hole_punching = self.disable_sym_hole_punching;
        base.disable_upnp = self.disable_upnp;
        base.disable_ipv6 = self.disable_ipv6;
        base.disable_encryption = self.disable_encryption;
        base.encryption_algorithm = if !self.disable_encryption {
            Some(self.encryption_algorithm.clone())
        } else {
            None
        };

        base.dev_name = (!self.dev_name.trim().is_empty()).then(|| self.dev_name.trim().to_string());
        base.mtu = self.mtu.clamp(1200, 1500);
        base.multi_thread = self.multi_thread;
        base.multi_thread_count = if self.multi_thread && self.multi_thread_count > 2 {
            Some(self.multi_thread_count)
        } else {
            None
        };
        base.use_smoltcp = self.use_smoltcp;
        base.bind_device = self.bind_device;
        base.no_listener = self.no_listener;
        base.listeners = if self.no_listener {
            Vec::new()
        } else {
            self.listeners.clone()
        };
        base.socks5_port = self.socks5_port.filter(|&p| p > 0);
        base.accept_dns = self.accept_dns;
        base.console_log_level = (!self.console_log_level.trim().is_empty())
            .then(|| self.console_log_level.trim().to_ascii_lowercase());
        base
    }

    /// Merges ONLY safe network-layer tuning options onto a Voice P2P launch config.
    /// Strictly locks `enable_tun = false`, `private_mode = true`, ticket IP/port-forwards,
    /// and default encryption so user game tweaks cannot break voice rooms.
    pub fn apply_to_voice_config(
        &self,
        mut base: MeshLaunchConfig,
        fallback_hostname: &str,
    ) -> MeshLaunchConfig {
        let host = if !self.hostname.trim().is_empty() {
            self.hostname.trim()
        } else {
            fallback_hostname.trim()
        };
        if !host.is_empty() {
            base.hostname = Some(host.to_string());
        }
        merge_unique(&mut base.bootstrap_peers, &self.extra_peers);
        base.default_protocol = if self.default_protocol != "auto" {
            Some(self.default_protocol.clone())
        } else {
            None
        };
        base.latency_first = self.latency_first;
        base.disable_ipv6 = self.disable_ipv6;
        base.disable_sym_hole_punching = self.disable_sym_hole_punching;
        base.disable_upnp = self.disable_upnp;
        base.console_log_level = (!self.console_log_level.trim().is_empty())
            .then(|| self.console_log_level.trim().to_ascii_lowercase());

        // Enforce voice safety invariants.
        base.enable_tun = false;
        base.private_mode = true;
        base.dhcp = false;
        base.disable_encryption = false;
        base.encryption_algorithm = None;
        base.enable_udp_broadcast_relay = false;
        base.accept_dns = false;
        base.socks5_port = None;
        base
    }
}

pub fn easytier_config_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os(ENV_EASYTIER_CONFIG_PATH) {
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }
    user_plugins_dir()
        .join("rushhush.easytier")
        .join("config.json")
}

pub fn load_easytier_config() -> EasyTierUserConfig {
    load_easytier_config_from(&easytier_config_path())
}

pub fn load_easytier_config_from(path: &Path) -> EasyTierUserConfig {
    let Ok(raw) = fs::read_to_string(path) else {
        return EasyTierUserConfig::default();
    };
    let mut cfg: EasyTierUserConfig = serde_json::from_str(&raw).unwrap_or_default();
    cfg.sanitize();
    cfg
}

pub fn save_easytier_config(cfg: &EasyTierUserConfig) -> Result<(), String> {
    save_easytier_config_to(&easytier_config_path(), cfg)
}

pub fn save_easytier_config_to(path: &Path, cfg: &EasyTierUserConfig) -> Result<(), String> {
    let mut clean = cfg.clone();
    clean.sanitize();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建 EasyTier 插件配置目录失败: {e}"))?;
        }
    }
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|e| format!("序列化 EasyTier 配置失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("写入临时配置失败: {e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        fs::write(path, json.as_bytes()).map_err(|e2| format!("写入配置失败: {e} / {e2}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-et-cfg-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("config.json")
    }

    fn base_ticket_cfg() -> MeshLaunchConfig {
        MeshLaunchConfig {
            network_name: "rhg-srv-ch1".to_string(),
            network_secret: "ticket-secret".to_string(),
            bootstrap_peers: vec!["udp://127.0.0.1:11010".to_string()],
            virtual_ipv4: "10.144.20.2/24".to_string(),
            relay_only: false,
            private_mode: true,
            enable_tun: true,
            kcp_proxy: false,
            latency_first: true,
            mtu: 1380,
            subnet_proxies: vec!["192.168.1.0/24".to_string()],
            port_forwards: vec![PortForward {
                proto: "udp".to_string(),
                local_addr: "127.0.0.1:29100".to_string(),
                remote_addr: "127.0.0.1:19100".to_string(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn roundtrip_and_sanitize() {
        let path = temp_path("roundtrip");
        let mut cfg = EasyTierUserConfig {
            hostname: "  Alice-PC  ".to_string(),
            ip_mode: IpAssignMode::Static,
            static_ipv4: "10.144.20.88/24".to_string(),
            extra_peers: vec![
                " tcp://s4.airgame.net:20010 ".to_string(),
                "tcp://s4.airgame.net:20010".to_string(),
                "".to_string(),
            ],
            enable_udp_broadcast_relay: true,
            enable_kcp_proxy: true,
            default_protocol: "UDP".to_string(),
            compression: "ZSTD".to_string(),
            mtu: 9000,
            multi_thread: true,
            multi_thread_count: 32,
            socks5_port: Some(0),
            console_log_level: "DEBUG".to_string(),
            ..Default::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.hostname, "Alice-PC");
        assert_eq!(cfg.extra_peers, vec!["tcp://s4.airgame.net:20010"]);
        assert_eq!(cfg.default_protocol, "udp");
        assert_eq!(cfg.compression, "zstd");
        assert_eq!(cfg.mtu, 1500);
        assert_eq!(cfg.multi_thread_count, 16);
        assert_eq!(cfg.socks5_port, None);
        assert_eq!(cfg.console_log_level, "debug");

        save_easytier_config_to(&path, &cfg).expect("save");
        let loaded = load_easytier_config_from(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn validate_mutex_and_warnings() {
        let mut cfg = EasyTierUserConfig {
            disable_p2p: true,
            p2p_only: true,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        cfg.p2p_only = false;
        cfg.ip_mode = IpAssignMode::Static;
        cfg.static_ipv4 = "not-an-ip".to_string();
        assert!(cfg.validate().is_err());

        cfg.static_ipv4 = "10.144.20.9/24".to_string();
        cfg.extra_peers = vec!["ftp://bad:21".to_string()];
        assert!(cfg.validate().is_err());

        cfg.extra_peers = vec!["tcp://relay.example.com:11010".to_string()];
        cfg.enable_kcp_proxy = true;
        cfg.enable_quic_proxy = true;
        cfg.disable_encryption = true;
        cfg.accept_dns = true;
        let warnings = cfg.validate().expect("should pass with warnings");
        assert!(warnings.len() >= 3);
    }

    #[test]
    fn voice_merge_enforces_safety_invariants() {
        let cfg = EasyTierUserConfig {
            hostname: "HostA".to_string(),
            ip_mode: IpAssignMode::Dhcp,
            extra_peers: vec!["tcp://relay.example.com:11010".to_string()],
            enable_udp_broadcast_relay: true,
            disable_encryption: true,
            no_tun: false,
            default_protocol: "tcp".to_string(),
            disable_ipv6: true,
            accept_dns: true,
            socks5_port: Some(1080),
            multi_thread: true,
            multi_thread_count: 4,
            ..Default::default()
        };

        let game = cfg.apply_to_game_lan_config(base_ticket_cfg(), "fallback");
        assert!(game.enable_tun);
        assert!(game.dhcp);
        assert!(game.enable_udp_broadcast_relay);
        assert!(game.disable_encryption);
        assert_eq!(game.socks5_port, Some(1080));
        assert!(game.accept_dns);
        assert_eq!(game.network_name, "rhg-srv-ch1");
        assert_eq!(game.network_secret, "ticket-secret");
        assert_eq!(game.multi_thread_count, Some(4));

        let voice = cfg.apply_to_voice_config(base_ticket_cfg(), "fallback");
        assert!(!voice.enable_tun);
        assert!(voice.private_mode);
        assert!(!voice.dhcp);
        assert!(!voice.disable_encryption);
        assert!(!voice.enable_udp_broadcast_relay);
        assert!(!voice.accept_dns);
        assert_eq!(voice.socks5_port, None);
        assert_eq!(voice.default_protocol.as_deref(), Some("tcp"));
        assert!(voice.disable_ipv6);
        assert_eq!(voice.hostname.as_deref(), Some("HostA"));
        assert!(voice
            .bootstrap_peers
            .contains(&"tcp://relay.example.com:11010".to_string()));
    }
}
