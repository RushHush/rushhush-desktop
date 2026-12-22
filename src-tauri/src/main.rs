use rushhush_desktop_core::audio_frame::{sender_hash, AudioPacketHeader, PacketType};
use rushhush_desktop_core::sidecar::{MeshLaunchConfig, PortForward};

fn main() {
    let hdr = AudioPacketHeader {
        version: 1,
        packet_type: PacketType::OpusAudio,
        flags: 0,
        sequence: 1,
        timestamp: 960,
        sender_hash: sender_hash("u_desktop"),
        key_revision: 1,
        length: 0,
    };
    let cfg = MeshLaunchConfig {
        network_name: "rh-s9k2m7-ch_squad".to_string(),
        network_secret: "replace-with-mesh-ticket-secret".to_string(),
        bootstrap_peers: vec!["udp://127.0.0.1:11010".to_string()],
        virtual_ipv4: "10.144.12.2/24".to_string(),
        relay_only: false,
        private_mode: true,
        enable_tun: false,
        kcp_proxy: true,
        latency_first: true,
        mtu: 1380,
        subnet_proxies: vec![],
        port_forwards: vec![PortForward {
            proto: "udp".to_string(),
            local_addr: "127.0.0.1:29100".to_string(),
            remote_addr: "10.144.12.5:19100".to_string(),
        }],
    };
    println!(
        "RushHush Desktop core ready (header={}B, private_mode={}, args={:?})",
        hdr.encode().len(),
        cfg.private_mode,
        cfg.to_cli_args()
    );
}
