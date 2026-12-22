//! End-to-end IPC integration test spawning the real `rushhush-plugin-easytier` binary.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use rushhush_desktop_core::easytier_config::{
    EasyTierUserConfig, IpAssignMode, ENV_EASYTIER_CONFIG_PATH,
};
use rushhush_desktop_core::plugin_host::{
    HostEvent, PluginHost, PluginRuntimeState, CAP_GAME_LAN, CAP_MESH_EASYTIER, CAP_VOICE_OPUS,
    EASYTIER_PLUGIN_ID,
};
use rushhush_desktop_core::plugin_manifest::{PluginDescriptor, PluginManifest, PluginSource};
use rushhush_desktop_core::plugin_ui::PluginSlot;
use rushhush_desktop_core::sidecar::{MeshLaunchConfig, PortForward};

fn easytier_descriptor() -> PluginDescriptor {
    let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_rushhush-plugin-easytier"));
    let plugin_dir = bin_path.parent().map(PathBuf::from).unwrap_or_default();
    PluginDescriptor {
        manifest: PluginManifest {
            id: EASYTIER_PLUGIN_ID.to_string(),
            name: "EasyTier Mesh".to_string(),
            version: "0.1.0".to_string(),
            description: "Integration test EasyTier plugin".to_string(),
            api_version: 1,
            capabilities: vec![CAP_MESH_EASYTIER.to_string(), CAP_GAME_LAN.to_string()],
            ui_slots: vec![
                "SettingsPluginPanel".to_string(),
                "VoiceDockAction".to_string(),
                "OverlayBadge".to_string(),
            ],
            auto_start: true,
            entrypoints: BTreeMap::new(),
            sha256: BTreeMap::new(),
        },
        source: PluginSource::BundledDir,
        plugin_dir,
        binary_path: Some(bin_path),
        sha256_verified: true,
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }
}

#[tokio::test]
async fn easytier_plugin_full_ipc_lifecycle_and_crash_isolation() {
    let temp_cfg_dir = std::env::temp_dir().join(format!(
        "rushhush-et-ipc-cfg-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp_cfg_dir);
    let temp_cfg_path = temp_cfg_dir.join("config.json");
    std::env::set_var(ENV_EASYTIER_CONFIG_PATH, &temp_cfg_path);

    let host = PluginHost::with_descriptors(vec![easytier_descriptor()], vec![]);
    host.start_enabled_plugins();

    // 1. Wait for Hello handshake -> Running and all 3 UI slots published.
    let mut ready = false;
    for _ in 0..100 {
        let snaps = host.snapshots();
        if let Some(snap) = snaps.iter().find(|s| s.id == EASYTIER_PLUGIN_ID) {
            if snap.state == PluginRuntimeState::Running
                && snap.ui_specs.contains_key(&PluginSlot::SettingsPluginPanel)
                && snap.ui_specs.contains_key(&PluginSlot::VoiceDockAction)
                && snap.ui_specs.contains_key(&PluginSlot::OverlayBadge)
            {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ready,
        "plugin did not reach Running state with all 3 UI slots: {:?}",
        host.snapshots()
    );
    assert!(host.has_capability(CAP_VOICE_OPUS));
    assert!(host.has_capability(CAP_MESH_EASYTIER));
    assert!(host.has_capability(CAP_GAME_LAN));

    // 2. Refresh status RPC over IPC.
    let status = host
        .easytier_refresh_status()
        .await
        .expect("easytier_refresh_status RPC failed");
    assert_eq!(status.backend, "external");
    assert!(!status.voice.running);
    assert!(!status.game_lan.running);

    // 3. Export TOML RPC over IPC.
    let cfg = MeshLaunchConfig {
        network_name: "rh-ipc-test".to_string(),
        network_secret: "ipc-secret".to_string(),
        bootstrap_peers: vec!["udp://127.0.0.1:11010".to_string()],
        virtual_ipv4: "10.144.88.2/24".to_string(),
        relay_only: false,
        private_mode: true,
        enable_tun: true,
        kcp_proxy: true,
        latency_first: true,
        mtu: 1380,
        subnet_proxies: vec!["192.168.10.0/24".to_string()],
        port_forwards: vec![PortForward {
            proto: "udp".to_string(),
            local_addr: "127.0.0.1:29100".to_string(),
            remote_addr: "10.144.88.5:19100".to_string(),
        }],
        ..Default::default()
    };
    let toml = host
        .easytier_export_toml(&cfg)
        .await
        .expect("easytier_export_toml RPC failed");
    assert!(toml.contains("network_name = \"rh-ipc-test\""));
    assert!(toml.contains("private_mode = true"));
    assert!(toml.contains("no_tun = false"));

    // 3b. Config get/set/reset RPC over IPC (uses isolated temp config path).
    let initial_cfg = host
        .easytier_get_config()
        .await
        .expect("easytier_get_config failed");
    assert_eq!(initial_cfg.ip_mode, IpAssignMode::Ticket);
    let updated_cfg = EasyTierUserConfig {
        hostname: "IPC-Tester".to_string(),
        enable_udp_broadcast_relay: true,
        default_protocol: "udp".to_string(),
        ..initial_cfg
    };
    let (saved_cfg, _warnings) = host
        .easytier_set_config(updated_cfg)
        .await
        .expect("easytier_set_config failed");
    assert_eq!(saved_cfg.hostname, "IPC-Tester");
    assert!(saved_cfg.enable_udp_broadcast_relay);
    assert!(temp_cfg_path.exists());
    let roundtrip_cfg = host
        .easytier_get_config()
        .await
        .expect("second easytier_get_config failed");
    assert_eq!(roundtrip_cfg.hostname, "IPC-Tester");
    let reset_cfg = host
        .easytier_reset_config()
        .await
        .expect("easytier_reset_config failed");
    assert_eq!(reset_cfg.hostname, "");
    assert!(!reset_cfg.enable_udp_broadcast_relay);

    // 4. UiAction roundtrip triggers HostAction("open_game_lan") & ("open_easytier_config").
    let _ = host.drain_events();
    host.send_ui_action(
        EASYTIER_PLUGIN_ID,
        PluginSlot::VoiceDockAction,
        "btn_open_game_lan",
        "click",
        serde_json::json!({ "source": "integration-test" }),
    );
    host.send_ui_action(
        EASYTIER_PLUGIN_ID,
        PluginSlot::SettingsPluginPanel,
        "btn_open_config",
        "click",
        serde_json::json!({ "source": "integration-test" }),
    );
    let mut got_host_action = false;
    let mut got_open_config = false;
    for _ in 0..80 {
        for ev in host.drain_events() {
            if let HostEvent::HostAction {
                plugin_id, action, ..
            } = ev
            {
                if plugin_id == EASYTIER_PLUGIN_ID && action == "open_game_lan" {
                    got_host_action = true;
                }
                if plugin_id == EASYTIER_PLUGIN_ID && action == "open_easytier_config" {
                    got_open_config = true;
                }
            }
        }
        if got_host_action && got_open_config {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(got_host_action, "expected HostAction('open_game_lan')");
    assert!(got_open_config, "expected HostAction('open_easytier_config')");

    // 5. Crash isolation: kill the external plugin process and confirm cleanup.
    let pid = host
        .plugin_pid(EASYTIER_PLUGIN_ID)
        .expect("expected active plugin PID");
    let _ = host.drain_events();
    kill_pid(pid);

    let mut crashed_observed = false;
    let mut saw_crash_event = false;
    let mut saw_caps_changed = false;
    for _ in 0..120 {
        for ev in host.drain_events() {
            match ev {
                HostEvent::PluginCrashed { plugin_id, .. }
                    if plugin_id == EASYTIER_PLUGIN_ID =>
                {
                    saw_crash_event = true;
                }
                HostEvent::CapabilitiesChanged { .. } => {
                    saw_caps_changed = true;
                }
                _ => {}
            }
        }
        let snaps = host.snapshots();
        if let Some(snap) = snaps.iter().find(|s| s.id == EASYTIER_PLUGIN_ID) {
            if matches!(snap.state, PluginRuntimeState::Crashed(_)) && snap.ui_specs.is_empty() {
                crashed_observed = true;
            }
        }
        if crashed_observed && saw_crash_event && saw_caps_changed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(crashed_observed, "expected Crashed state and cleared ui_specs");
    assert!(saw_crash_event, "expected PluginCrashed event");
    assert!(saw_caps_changed, "expected CapabilitiesChanged event");
    assert!(!host.has_capability(CAP_MESH_EASYTIER));
    assert!(!host.has_capability(CAP_GAME_LAN));
    assert!(host.has_capability(CAP_VOICE_OPUS));
    assert!(host.ui_nodes_for_slot(PluginSlot::SettingsPluginPanel).is_empty());
    let _ = std::fs::remove_dir_all(&temp_cfg_dir);
    std::env::remove_var(ENV_EASYTIER_CONFIG_PATH);
}
