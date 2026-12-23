//! End-to-end integration tests for RushHush Desktop `wasmtime` Plugin V2 host
//! (`PluginHost` + `PluginPackageManager` + `TrustStore` + `PluginUiDrafts` + V1 coexistence).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use rushhush_core::plugin_host::{
    HostEvent, PluginHost, PluginRuntimeState, CAP_GAME_LAN, CAP_MESH_EASYTIER, CAP_VOICE_OPUS,
    EASYTIER_PLUGIN_ID,
};
use rushhush_core::plugin_json::{signing_message, strict_parse};
use rushhush_core::plugin_manifest::builtin_easytier_descriptor;
use rushhush_core::plugin_package::{
    PluginKind, PluginPackageManager, PluginUiMode, SignatureStatus, VerifyOptions,
};
use rushhush_core::plugin_trust::{compute_key_id, TrustStore};
use rushhush_core::plugin_ui::{PluginSlot, PluginUiDrafts, UiNode};
use rushhush_core::plugin_wasm::{WasmEventKind, WasmHostLimits};
use rushhush_core::plugin_zip::write_stored_zip;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

fn temp_plugins_dir(tag: &str) -> PathBuf {
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rushhush-wasm-host-e2e-{}-{}-{}",
        std::process::id(),
        tag,
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp plugins dir");
    dir
}

struct TestSigner {
    signing_key: SigningKey,
    public_bytes: [u8; 32],
    public_b64: String,
    key_id: String,
}

impl TestSigner {
    fn deterministic(seed_byte: u8) -> Self {
        let seed = [seed_byte; 32];
        let signing_key = SigningKey::from_bytes(&seed);
        let public_bytes = signing_key.verifying_key().to_bytes();
        let public_b64 = BASE64_STD.encode(public_bytes);
        let key_id = compute_key_id(&public_bytes);
        Self {
            signing_key,
            public_bytes,
            public_b64,
            key_id,
        }
    }

    fn trust_store_for_server(&self, server_url: &str) -> TrustStore {
        let mut ts = TrustStore::default();
        ts.confirm_server_key(server_url, None, &self.public_b64)
            .expect("confirm test server key");
        ts
    }

    fn trusted_map(&self) -> BTreeMap<String, [u8; 32]> {
        let mut map = BTreeMap::new();
        map.insert(self.key_id.clone(), self.public_bytes);
        map
    }
}

fn build_rhplugin(manifest: &Value, wasm_bytes: &[u8], signer: Option<&TestSigner>) -> Vec<u8> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest).expect("serialize manifest");
    let hashes = json!({
        "schemaVersion": 1,
        "algorithm": "sha256",
        "files": {
            "manifest.json": {
                "sha256": hex::encode(Sha256::digest(&manifest_bytes)),
                "size": manifest_bytes.len(),
            },
            "plugin.wasm": {
                "sha256": hex::encode(Sha256::digest(wasm_bytes)),
                "size": wasm_bytes.len(),
            }
        }
    });
    let hashes_bytes = serde_json::to_vec_pretty(&hashes).expect("serialize hashes");

    let mut entries: Vec<(&str, Vec<u8>)> = vec![
        ("hashes.json", hashes_bytes.clone()),
        ("manifest.json", manifest_bytes.clone()),
        ("plugin.wasm", wasm_bytes.to_vec()),
    ];

    if let Some(s) = signer {
        let signed_at = "2026-12-23T12:00:00Z";
        let raw_manifest = strict_parse(&manifest_bytes).unwrap();
        let raw_hashes = strict_parse(&hashes_bytes).unwrap();
        let msg = signing_message(&raw_manifest, &raw_hashes, &s.key_id, signed_at).unwrap();
        let sig = s.signing_key.sign(&msg);
        let sig_json = json!({
            "schemaVersion": 1,
            "algorithm": "ed25519",
            "keyId": s.key_id,
            "publicKey": s.public_b64,
            "signedAt": signed_at,
            "signature": BASE64_STD.encode(sig.to_bytes()),
        });
        entries.push(("signature.json", serde_json::to_vec_pretty(&sig_json).unwrap()));
    }

    entries.sort_by(|a, b| a.0.cmp(b.0));
    let refs: Vec<(&str, &[u8])> = entries.iter().map(|(k, v)| (*k, v.as_slice())).collect();
    write_stored_zip(&refs)
}

fn wait_until<F: Fn() -> bool>(what: &str, timeout: Duration, cond: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

#[test]
fn none_mode_event_hook_kv_persistence_and_permission_gating() {
    let dir = temp_plugins_dir("none-mode");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x11);
    let srv = "https://plugins.test.local";

    // Wasm module:
    // - rh_init logs "booted"
    // - rh_on_event stores event JSON in kv["last_event"] and calls message_send("general", "pong")
    let wasm = wat::parse_str(
        r#"
        (module
            (import "rushhush" "log" (func $log (param i32 i32 i32)))
            (import "rushhush" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
            (import "rushhush" "message_send" (func $msg_send (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "booted")
            (data (i32.const 16) "last_event")
            (data (i32.const 32) "general")
            (data (i32.const 48) "pong")
            (func (export "rh_alloc") (param i32) (result i32)
                i32.const 1024)
            (func (export "rh_init") (result i32)
                (call $log (i32.const 1) (i32.const 0) (i32.const 6))
                i32.const 0)
            (func (export "rh_on_event") (param $kind i32) (param $ptr i32) (param $len i32) (result i32)
                (drop (call $kv_set (i32.const 16) (i32.const 10) (local.get $ptr) (local.get $len)))
                (drop (call $msg_send (i32.const 32) (i32.const 7) (i32.const 48) (i32.const 4)))
                i32.const 0)
        )
        "#,
    )
    .unwrap();

    let manifest = json!({
        "id": "community.none-bot",
        "name": "None Mode Bot",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["server", "desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" },
        "permissions": ["message.read", "message.send", "storage.kv"],
        "capabilities": ["bot.echo"]
    });
    let pkg = build_rhplugin(&manifest, &wasm, Some(&signer));
    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);
    pkg_mgr
        .verify_and_install(&pkg, &install_opts, None, Some(srv), false)
        .expect("install signed wasm package");

    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr.clone(),
        signer.trust_store_for_server(srv),
        false,
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();

    wait_until("none-bot running", Duration::from_secs(5), || {
        host.plugin_snapshot("community.none-bot")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });

    let snap = host.plugin_snapshot("community.none-bot").unwrap();
    assert_eq!(snap.kind, PluginKind::Wasm);
    assert_eq!(snap.api_version, 2);
    assert_eq!(snap.ui_mode, PluginUiMode::None);
    assert_eq!(snap.signature_status, Some(SignatureStatus::Verified));
    assert!(snap.recent_logs.iter().any(|l| l.contains("booted")));
    assert!(host.has_capability("bot.echo"));

    // Channel event requires `channel.read` -> must NOT be delivered
    host.dispatch_wasm_event(
        WasmEventKind::Channel,
        json!({"type": "channel.created", "channelId": "c1"}),
    );
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(host.wasm_kv_get("community.none-bot", "last_event"), None);

    // MessageCreated requires `message.read` -> MUST be delivered
    host.drain_events();
    host.dispatch_wasm_event(
        WasmEventKind::MessageCreated,
        json!({
            "type": "message.created",
            "channelId": "c1",
            "messageId": "m1",
            "authorId": "u1",
            "authorName": "Alice",
            "content": "!ping",
            "createdAt": "2026-12-23T12:00:00Z"
        }),
    );

    wait_until("kv persisted after event", Duration::from_secs(5), || {
        host.wasm_kv_get("community.none-bot", "last_event")
            .is_some()
    });
    let saved = String::from_utf8(
        host.wasm_kv_get("community.none-bot", "last_event")
            .unwrap(),
    )
    .unwrap();
    assert!(saved.contains("!ping"));

    let events = host.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        HostEvent::HostAction { plugin_id, action, value }
        if plugin_id == "community.none-bot"
            && action == "message.send"
            && value.get("channelId").and_then(Value::as_str) == Some("general")
            && value.get("content").and_then(Value::as_str) == Some("pong")
    )));

    // KV persists across hot restart!
    host.restart_plugin("community.none-bot");
    wait_until("none-bot restarted", Duration::from_secs(5), || {
        host.plugin_snapshot("community.none-bot")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });
    assert_eq!(
        host.wasm_kv_get("community.none-bot", "last_event")
            .map(|b| String::from_utf8(b).unwrap()),
        Some(saved)
    );

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn declarative_ui_slots_actions_drafts_validation_and_clear() {
    let dir = temp_plugins_dir("declarative-ui");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x22);
    let srv = "https://plugins.test.local";

    let slot_panel = "SettingsPluginPanel";
    let slot_dock = "VoiceDockAction";
    let slot_overlay = "OverlayBadge";
    let slot_undeclared = "WorkspaceCustomTab";

    let panel_v1 = r#"[{"type":"textInput","id":"note_in","label":"Note","value":""},{"type":"button","id":"btn_go","label":"Go"}]"#;
    let panel_v2 = r#"[{"type":"badge","text":"Clicked!","tone":"success"}]"#;
    let dock_v1 = r#"[{"type":"button","id":"btn_dock","label":"Ping"}]"#;
    let overlay_v1 = r#"[{"type":"badge","text":"WASM OK","tone":"success"}]"#;
    let bad_nodes = r#"[{"type":"button","id":"","label":"Invalid empty ID"}]"#;

    let wat_src = format!(
        r#"
        (module
            (import "rushhush" "ui_publish" (func $ui_publish (param i32 i32 i32 i32) (result i32)))
            (import "rushhush" "ui_clear" (func $ui_clear (param i32 i32) (result i32)))
            (import "rushhush" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) {slot_panel_lit})
            (data (i32.const 32) {slot_dock_lit})
            (data (i32.const 64) {slot_overlay_lit})
            (data (i32.const 96) {slot_undeclared_lit})
            (data (i32.const 128) {panel_v1_lit})
            (data (i32.const 512) {panel_v2_lit})
            (data (i32.const 768) {dock_v1_lit})
            (data (i32.const 1024) {overlay_v1_lit})
            (data (i32.const 1280) {bad_nodes_lit})
            (data (i32.const 1536) "undeclared_rc")
            (data (i32.const 1568) "bad_rc")
            (data (i32.const 1600) "ok")
            (data (i32.const 1616) "last_action")
            (func (export "rh_alloc") (param i32) (result i32)
                i32.const 2048)
            (func (export "rh_init") (result i32)
                ;; Undeclared slot must return -3
                (if (i32.eq
                        (call $ui_publish (i32.const 96) (i32.const {slot_undeclared_len}) (i32.const 512) (i32.const {panel_v2_len}))
                        (i32.const -3))
                    (then (drop (call $kv_set (i32.const 1536) (i32.const 13) (i32.const 1600) (i32.const 2)))))
                ;; Invalid UiSpec (empty control id) must return -2
                (if (i32.eq
                        (call $ui_publish (i32.const 0) (i32.const {slot_panel_len}) (i32.const 1280) (i32.const {bad_nodes_len}))
                        (i32.const -2))
                    (then (drop (call $kv_set (i32.const 1568) (i32.const 6) (i32.const 1600) (i32.const 2)))))
                ;; Publish 3 valid declared slots
                (drop (call $ui_publish (i32.const 0) (i32.const {slot_panel_len}) (i32.const 128) (i32.const {panel_v1_len})))
                (drop (call $ui_publish (i32.const 32) (i32.const {slot_dock_len}) (i32.const 768) (i32.const {dock_v1_len})))
                (drop (call $ui_publish (i32.const 64) (i32.const {slot_overlay_len}) (i32.const 1024) (i32.const {overlay_v1_len})))
                i32.const 0)
            (func (export "rh_on_ui_action") (param $ptr i32) (param $len i32) (result i32)
                (drop (call $kv_set (i32.const 1616) (i32.const 11) (local.get $ptr) (local.get $len)))
                ;; Update SettingsPluginPanel and clear OverlayBadge
                (drop (call $ui_publish (i32.const 0) (i32.const {slot_panel_len}) (i32.const 512) (i32.const {panel_v2_len})))
                (drop (call $ui_clear (i32.const 64) (i32.const {slot_overlay_len})))
                i32.const 0)
        )
        "#,
        slot_panel_lit = serde_json::to_string(slot_panel).unwrap(),
        slot_dock_lit = serde_json::to_string(slot_dock).unwrap(),
        slot_overlay_lit = serde_json::to_string(slot_overlay).unwrap(),
        slot_undeclared_lit = serde_json::to_string(slot_undeclared).unwrap(),
        panel_v1_lit = serde_json::to_string(panel_v1).unwrap(),
        panel_v2_lit = serde_json::to_string(panel_v2).unwrap(),
        dock_v1_lit = serde_json::to_string(dock_v1).unwrap(),
        overlay_v1_lit = serde_json::to_string(overlay_v1).unwrap(),
        bad_nodes_lit = serde_json::to_string(bad_nodes).unwrap(),
        slot_panel_len = slot_panel.len(),
        slot_dock_len = slot_dock.len(),
        slot_overlay_len = slot_overlay.len(),
        slot_undeclared_len = slot_undeclared.len(),
        panel_v1_len = panel_v1.len(),
        panel_v2_len = panel_v2.len(),
        dock_v1_len = dock_v1.len(),
        overlay_v1_len = overlay_v1.len(),
        bad_nodes_len = bad_nodes.len(),
    );
    let wasm = wat::parse_str(&wat_src).unwrap();

    let manifest = json!({
        "id": "community.decl-ui",
        "name": "Declarative UI Demo",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": {
            "mode": "declarative",
            "slots": ["SettingsPluginPanel", "VoiceDockAction", "OverlayBadge"]
        },
        "permissions": ["ui.slots", "storage.kv"]
    });
    let pkg = build_rhplugin(&manifest, &wasm, Some(&signer));
    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);
    pkg_mgr
        .verify_and_install(&pkg, &install_opts, None, Some(srv), false)
        .unwrap();

    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr,
        signer.trust_store_for_server(srv),
        false,
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();

    wait_until("declarative UI published", Duration::from_secs(5), || {
        host.plugin_snapshot("community.decl-ui")
            .map(|s| {
                s.state == PluginRuntimeState::Running
                    && s.ui_specs.contains_key(&PluginSlot::SettingsPluginPanel)
                    && s.ui_specs.contains_key(&PluginSlot::VoiceDockAction)
                    && s.ui_specs.contains_key(&PluginSlot::OverlayBadge)
            })
            .unwrap_or(false)
    });

    // Undeclared slot and invalid UiSpec were both rejected by the host
    assert_eq!(
        host.wasm_kv_get("community.decl-ui", "undeclared_rc"),
        Some(b"ok".to_vec())
    );
    assert_eq!(
        host.wasm_kv_get("community.decl-ui", "bad_rc"),
        Some(b"ok".to_vec())
    );
    assert!(host.ui_nodes_for_slot(PluginSlot::WorkspaceCustomTab).is_empty());

    // Simulate local PluginUiDrafts editing `note_in`
    let mut drafts = PluginUiDrafts::new();
    drafts.set_text(
        "community.decl-ui",
        PluginSlot::SettingsPluginPanel,
        "note_in",
        "draft value",
    );
    assert_eq!(
        drafts.get_text("community.decl-ui", PluginSlot::SettingsPluginPanel, "note_in"),
        Some("draft value")
    );

    // Send UI action click -> plugin updates SettingsPluginPanel (removing note_in) and clears OverlayBadge
    host.drain_events();
    host.send_ui_action(
        "community.decl-ui",
        PluginSlot::SettingsPluginPanel,
        "btn_go",
        "click",
        json!({"from": "test"}),
    );

    wait_until("ui action processed", Duration::from_secs(5), || {
        host.plugin_snapshot("community.decl-ui")
            .map(|s| {
                !s.ui_specs.contains_key(&PluginSlot::OverlayBadge)
                    && matches!(
                        s.ui_specs.get(&PluginSlot::SettingsPluginPanel).and_then(|v| v.first()),
                        Some(UiNode::Badge { text, .. }) if text == "Clicked!"
                    )
            })
            .unwrap_or(false)
    });

    let last_action = String::from_utf8(
        host.wasm_kv_get("community.decl-ui", "last_action")
            .unwrap(),
    )
    .unwrap();
    assert!(last_action.contains("btn_go"));
    assert!(last_action.contains("SettingsPluginPanel"));

    // Prune drafts against updated UiSpec -> stale draft removed cleanly
    let snap = host.plugin_snapshot("community.decl-ui").unwrap();
    drafts.prune_missing(
        "community.decl-ui",
        PluginSlot::SettingsPluginPanel,
        snap.ui_specs
            .get(&PluginSlot::SettingsPluginPanel)
            .unwrap(),
    );
    assert_eq!(
        drafts.get_text("community.decl-ui", PluginSlot::SettingsPluginPanel, "note_in"),
        None
    );

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fuel_exhaustion_isolates_crash_and_keeps_host_and_easytier_alive() {
    let dir = temp_plugins_dir("fuel-crash");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x33);
    let srv = "https://plugins.test.local";

    let slot_overlay = "OverlayBadge";
    let badge_json = r#"[{"type":"badge","text":"SPIN","tone":"warning"}]"#;
    let loop_wat = format!(
        r#"
        (module
            (import "rushhush" "ui_publish" (func $ui_publish (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{slot_overlay}")
            (data (i32.const 32) {badge_lit})
            (func (export "rh_alloc") (param i32) (result i32)
                i32.const 1024)
            (func (export "rh_init") (result i32)
                (call $ui_publish (i32.const 0) (i32.const {slot_len}) (i32.const 32) (i32.const {badge_len})))
            (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                (loop $inf
                    br $inf)
                i32.const 0)
        )
        "#,
        slot_len = slot_overlay.len(),
        badge_lit = serde_json::to_string(badge_json).unwrap(),
        badge_len = badge_json.len(),
    );
    let loop_wasm = wat::parse_str(&loop_wat).unwrap();
    let loop_manifest = json!({
        "id": "community.looper",
        "name": "Infinite Looper",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "declarative", "slots": ["OverlayBadge"] },
        "permissions": ["message.read", "ui.slots"],
        "capabilities": ["looper.cap"],
        "limits": {
            "maxMemoryMiB": 4,
            "maxFuelPerCall": 20000
        }
    });

    let healthy_wasm = wat::parse_str(
        r#"
        (module
            (import "rushhush" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "ok")
            (func (export "rh_alloc") (param i32) (result i32) i32.const 1024)
            (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                (drop (call $kv_set (i32.const 0) (i32.const 2) (i32.const 0) (i32.const 2)))
                i32.const 0)
        )
        "#,
    )
    .unwrap();
    let healthy_manifest = json!({
        "id": "community.healthy",
        "name": "Healthy Sibling",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" },
        "permissions": ["message.read", "storage.kv"]
    });

    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&loop_manifest, &loop_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&healthy_manifest, &healthy_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    // Host includes V1 `rushhush.easytier` + both V2 Wasm plugins!
    let host = PluginHost::with_descriptors_and_v2(
        vec![builtin_easytier_descriptor()],
        vec![],
        pkg_mgr,
        signer.trust_store_for_server(srv),
        false,
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();

    wait_until("all three plugins active", Duration::from_secs(5), || {
        host.plugin_snapshot("community.looper")
            .map(|s| {
                s.state == PluginRuntimeState::Running
                    && s.ui_specs.contains_key(&PluginSlot::OverlayBadge)
            })
            .unwrap_or(false)
            && host
                .plugin_snapshot("community.healthy")
                .map(|s| s.state == PluginRuntimeState::Running)
                .unwrap_or(false)
            && host
                .plugin_snapshot(EASYTIER_PLUGIN_ID)
                .map(|s| s.state == PluginRuntimeState::BuiltinActive)
                .unwrap_or(false)
    });
    assert!(host.has_capability("looper.cap"));
    assert!(host.has_capability(CAP_MESH_EASYTIER));
    assert!(host.has_capability(CAP_VOICE_OPUS));

    // Trigger infinite loop
    host.drain_events();
    let t0 = Instant::now();
    host.dispatch_wasm_event(
        WasmEventKind::MessageCreated,
        json!({"type": "message.created", "content": "spin"}),
    );

    wait_until("looper crashed by fuel circuit breaker", Duration::from_secs(5), || {
        matches!(
            host.plugin_snapshot("community.looper").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        )
    });
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "fuel circuit breaker should trip promptly"
    );

    let crashed_snap = host.plugin_snapshot("community.looper").unwrap();
    match &crashed_snap.state {
        PluginRuntimeState::Crashed(reason) => {
            assert!(
                reason.to_ascii_lowercase().contains("fuel"),
                "expected fuel reason, got {reason:?}"
            );
        }
        other => panic!("expected Crashed, got {other:?}"),
    }
    // Crashed plugin's UiSpec slots and capabilities are cleared
    assert!(crashed_snap.ui_specs.is_empty());
    assert!(!host.has_capability("looper.cap"));
    let events = host.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        HostEvent::PluginCrashed { plugin_id, .. } if plugin_id == "community.looper"
    )));

    // Sibling Wasm plugin AND V1 EasyTier remain 100% alive and functional!
    wait_until("healthy sibling handled event", Duration::from_secs(5), || {
        host.wasm_kv_get("community.healthy", "ok") == Some(b"ok".to_vec())
    });
    assert_eq!(
        host.plugin_snapshot("community.healthy").unwrap().state,
        PluginRuntimeState::Running
    );
    assert_eq!(
        host.plugin_snapshot(EASYTIER_PLUGIN_ID).unwrap().state,
        PluginRuntimeState::BuiltinActive
    );
    assert!(host.has_capability(CAP_MESH_EASYTIER));
    assert!(host.has_capability(CAP_GAME_LAN));
    assert!(host.has_capability(CAP_VOICE_OPUS));

    // Crashed plugin can be restarted cleanly with a fresh sandbox
    host.restart_plugin("community.looper");
    wait_until("looper recovered on restart", Duration::from_secs(5), || {
        host.plugin_snapshot("community.looper")
            .map(|s| {
                s.state == PluginRuntimeState::Running
                    && s.ui_specs.contains_key(&PluginSlot::OverlayBadge)
            })
            .unwrap_or(false)
    });

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn memory_overflow_and_unauthorized_imports_mark_crashed_cleanly() {
    let dir = temp_plugins_dir("sandbox-reject");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x44);
    let srv = "https://plugins.test.local";
    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);

    // 1. Declared memory exceeds manifest.limits.maxMemoryMiB (1 MiB = 16 pages, module asks 32 pages)
    let big_mem_wasm = wat::parse_str(r#"(module (memory (export "memory") 32))"#).unwrap();
    let big_mem_manifest = json!({
        "id": "community.bigmem",
        "name": "Big Mem",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" },
        "limits": { "maxMemoryMiB": 1 }
    });
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&big_mem_manifest, &big_mem_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    // 2. Runtime memory.grow past cap traps & marks Crashed
    let grow_wasm = wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "rh_alloc") (param i32) (result i32) i32.const 0)
            (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                (drop (memory.grow (i32.const 32)))
                i32.const 0)
        )
        "#,
    )
    .unwrap();
    let grow_manifest = json!({
        "id": "community.growmem",
        "name": "Grow Mem",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" },
        "permissions": ["message.read"],
        "limits": { "maxMemoryMiB": 1 }
    });
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&grow_manifest, &grow_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    // 3. Unauthorized WASI import rejected
    let wasi_wasm = wat::parse_str(
        r#"
        (module
            (import "wasi_snapshot_preview1" "proc_exit" (func (param i32)))
            (memory (export "memory") 1)
        )
        "#,
    )
    .unwrap();
    let wasi_manifest = json!({
        "id": "community.wasi-evil",
        "name": "WASI Evil",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" }
    });
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&wasi_manifest, &wasi_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr,
        signer.trust_store_for_server(srv),
        false,
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();

    wait_until("bigmem and wasi rejected as Crashed, growmem running", Duration::from_secs(5), || {
        matches!(
            host.plugin_snapshot("community.bigmem").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        ) && matches!(
            host.plugin_snapshot("community.wasi-evil").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        ) && host
            .plugin_snapshot("community.growmem")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });

    assert!(host
        .plugin_snapshot("community.bigmem")
        .unwrap()
        .error
        .unwrap()
        .to_ascii_lowercase()
        .contains("memory"));
    assert!(host
        .plugin_snapshot("community.wasi-evil")
        .unwrap()
        .error
        .unwrap()
        .to_ascii_lowercase()
        .contains("import denied"));

    // Trigger runtime grow overflow on growmem
    host.dispatch_wasm_event(
        WasmEventKind::MessageCreated,
        json!({"type": "message.created"}),
    );
    wait_until("growmem crashed on memory.grow overflow", Duration::from_secs(5), || {
        matches!(
            host.plugin_snapshot("community.growmem").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        )
    });
    assert!(host
        .plugin_snapshot("community.growmem")
        .unwrap()
        .error
        .unwrap()
        .to_ascii_lowercase()
        .contains("memory"));

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hot_lifecycle_upgrade_unload_tamper_detection_and_dev_mode_revocation() {
    let dir = temp_plugins_dir("hot-lifecycle");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x55);
    let srv = "https://plugins.test.local";

    // Start host with ONLY V1 EasyTier initially (no V2 plugins installed yet!)
    let host = PluginHost::with_descriptors_and_v2(
        vec![builtin_easytier_descriptor()],
        vec![],
        pkg_mgr.clone(),
        signer.trust_store_for_server(srv),
        false,
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();
    assert_eq!(
        host.plugin_snapshot(EASYTIER_PLUGIN_ID).unwrap().state,
        PluginRuntimeState::BuiltinActive
    );

    let make_ui_wasm = |label: &str| {
        let nodes = format!(r#"[{{"type":"badge","text":"{label}","tone":"primary"}}]"#);
        let src = format!(
            r#"
            (module
                (import "rushhush" "ui_publish" (func $ui_publish (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "OverlayBadge")
                (data (i32.const 32) {nodes_lit})
                (func (export "rh_init") (result i32)
                    (call $ui_publish (i32.const 0) (i32.const 12) (i32.const 32) (i32.const {nodes_len})))
            )
            "#,
            nodes_lit = serde_json::to_string(&nodes).unwrap(),
            nodes_len = nodes.len(),
        );
        wat::parse_str(&src).unwrap()
    };

    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);

    // 1. Hot-install v1.0.0 and load without restarting host
    let m_v1 = json!({
        "id": "community.hot",
        "name": "Hot Swap",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "declarative", "slots": ["OverlayBadge"] },
        "permissions": ["ui.slots"]
    });
    let rec_v1 = pkg_mgr
        .verify_and_install(
            &build_rhplugin(&m_v1, &make_ui_wasm("V1"), Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();
    host.load_wasm_plugin(&rec_v1.id, true).unwrap();

    wait_until("hot v1 running with V1 badge", Duration::from_secs(5), || {
        host.plugin_snapshot("community.hot")
            .map(|s| {
                s.state == PluginRuntimeState::Running
                    && matches!(
                        s.ui_specs.get(&PluginSlot::OverlayBadge).and_then(|v| v.first()),
                        Some(UiNode::Badge { text, .. }) if text == "V1"
                    )
            })
            .unwrap_or(false)
    });

    // 2. Hot disable & re-enable
    host.disable_plugin("community.hot");
    let dis = host.plugin_snapshot("community.hot").unwrap();
    assert_eq!(dis.state, PluginRuntimeState::Disabled);
    assert!(dis.ui_specs.is_empty());
    // V1 EasyTier unaffected
    assert_eq!(
        host.plugin_snapshot(EASYTIER_PLUGIN_ID).unwrap().state,
        PluginRuntimeState::BuiltinActive
    );

    host.enable_plugin("community.hot");
    wait_until("hot v1 re-enabled", Duration::from_secs(5), || {
        host.plugin_snapshot("community.hot")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });

    // 3. Hot upgrade to v2.0.0 without restart
    let m_v2 = json!({
        "id": "community.hot",
        "name": "Hot Swap",
        "version": "2.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "declarative", "slots": ["OverlayBadge"] },
        "permissions": ["ui.slots"]
    });
    let rec_v2 = pkg_mgr
        .verify_and_install(
            &build_rhplugin(&m_v2, &make_ui_wasm("V2"), Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();
    host.load_wasm_plugin(&rec_v2.id, true).unwrap();
    wait_until("hot v2 running with V2 badge", Duration::from_secs(5), || {
        host.plugin_snapshot("community.hot")
            .map(|s| {
                s.version == "2.0.0"
                    && s.state == PluginRuntimeState::Running
                    && matches!(
                        s.ui_specs.get(&PluginSlot::OverlayBadge).and_then(|v| v.first()),
                        Some(UiNode::Badge { text, .. }) if text == "V2"
                    )
            })
            .unwrap_or(false)
    });

    // 4. On-disk tampering detected on load-time re-verification!
    let wasm_disk = rec_v2.package_dir.join("plugin.wasm");
    fs::write(&wasm_disk, b"corrupted-bytes").unwrap();
    host.reload_plugin("community.hot");
    wait_until("tampered plugin blocked on reload", Duration::from_secs(5), || {
        matches!(
            host.plugin_snapshot("community.hot").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        )
    });
    assert!(host
        .plugin_snapshot("community.hot")
        .unwrap()
        .error
        .unwrap()
        .contains("PLUGIN_HASH_MISMATCH"));

    // 5. Hot unload + uninstall cleanly deletes directory (zero locked handles)
    assert!(host.unload_plugin("community.hot"));
    assert!(host.plugin_snapshot("community.hot").is_none());
    assert!(pkg_mgr.uninstall("community.hot").unwrap());
    assert!(!dir.join("community.hot").exists());

    // 6. Unsigned plugin allowed in dev_mode=true, immediately stopped when dev_mode turned OFF
    let m_unsigned = json!({
        "id": "community.unsigned",
        "name": "Unsigned Dev",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "declarative", "slots": ["OverlayBadge"] },
        "permissions": ["ui.slots"]
    });
    let dev_install_opts = VerifyOptions::desktop_default(BTreeMap::new(), BTreeSet::new(), true);
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&m_unsigned, &make_ui_wasm("DEV"), None),
            &dev_install_opts,
            None,
            None,
            false,
        )
        .unwrap();

    host.set_v2_security_context(signer.trust_store_for_server(srv), BTreeSet::new(), true);
    host.load_wasm_plugin("community.unsigned", true).unwrap();
    wait_until("unsigned plugin running in dev mode", Duration::from_secs(5), || {
        host.plugin_snapshot("community.unsigned")
            .map(|s| {
                s.state == PluginRuntimeState::Running
                    && s.signature_status == Some(SignatureStatus::Unsigned)
            })
            .unwrap_or(false)
    });

    // Turning dev_mode OFF immediately stops unsigned running plugin and clears its UI
    host.set_v2_security_context(signer.trust_store_for_server(srv), BTreeSet::new(), false);
    let stopped_unsigned = host.plugin_snapshot("community.unsigned").unwrap();
    assert!(matches!(stopped_unsigned.state, PluginRuntimeState::Crashed(_)));
    assert!(stopped_unsigned.ui_specs.is_empty());

    // Reloading unsigned plugin with dev_mode=false fails with PLUGIN_SIGNATURE_MISSING
    host.reload_plugin("community.unsigned");
    wait_until("unsigned rejected without dev mode", Duration::from_secs(5), || {
        host.plugin_snapshot("community.unsigned")
            .and_then(|s| s.error)
            .map(|e| e.contains("PLUGIN_SIGNATURE_MISSING"))
            .unwrap_or(false)
    });

    // V1 EasyTier still healthy after everything!
    assert_eq!(
        host.plugin_snapshot(EASYTIER_PLUGIN_ID).unwrap().state,
        PluginRuntimeState::BuiltinActive
    );

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn docs_fixture_signed_package_runs_on_desktop_wasmtime_host() {
    let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("plugin-v2");
    let key_val = strict_parse(&fs::read(fixture_dir.join("test-key.json")).unwrap()).unwrap();
    let pk_b64 = key_val["publicKey"].as_str().unwrap().to_string();
    let (pk_bytes, kid) = rushhush_core::plugin_trust::parse_public_key_b64(&pk_b64).unwrap();

    let pkg_dir = fixture_dir.join("signed-package");
    let files: Vec<(&str, Vec<u8>)> = ["hashes.json", "manifest.json", "plugin.wasm", "signature.json"]
        .into_iter()
        .map(|name| (name, fs::read(pkg_dir.join(name)).unwrap()))
        .collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(k, v)| (*k, v.as_slice())).collect();
    let archive = write_stored_zip(&refs);

    let dir = temp_plugins_dir("docs-fixture");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let srv = "https://official.test.local";

    let mut trusted = BTreeMap::new();
    trusted.insert(kid, pk_bytes);
    let mut install_opts = VerifyOptions::desktop_default(trusted, BTreeSet::new(), false);
    install_opts.host_version = "0.2.0".to_string();
    pkg_mgr
        .verify_and_install(&archive, &install_opts, None, Some(srv), false)
        .expect("install docs signed-package fixture");

    let mut trust = TrustStore::default();
    trust.confirm_server_key(srv, None, &pk_b64).unwrap();

    let limits = WasmHostLimits {
        host_version: "0.2.0".to_string(),
        ..WasmHostLimits::default()
    };
    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr,
        trust,
        false,
        limits,
    );
    host.start_enabled_plugins();

    wait_until("community.room-bot running", Duration::from_secs(5), || {
        host.plugin_snapshot("community.room-bot")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });

    let snap = host.plugin_snapshot("community.room-bot").unwrap();
    assert_eq!(snap.version, "0.1.0");
    assert_eq!(snap.kind, PluginKind::Wasm);
    assert_eq!(snap.ui_mode, PluginUiMode::Declarative);
    assert_eq!(snap.signature_status, Some(SignatureStatus::Verified));

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ui_action_falls_back_to_rh_on_event_and_key_revocation_overrides_dev_mode() {
    let dir = temp_plugins_dir("fallback-revoke");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x66);
    let srv = "https://plugins.test.local";

    // Plugin exports ONLY rh_on_event (no rh_on_ui_action) and records event kind + payload in KV.
    let btn_nodes = r#"[{"type":"button","id":"b1","label":"Hit"}]"#;
    let wasm = wat::parse_str(&format!(
        r#"
        (module
            (import "rushhush" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
            (import "rushhush" "ui_publish" (func $ui_publish (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "SettingsPluginPanel")
            (data (i32.const 32) {btn_lit})
            (data (i32.const 128) "ui_ev")
            (data (i32.const 144) "kind_ok")
            (func (export "rh_alloc") (param i32) (result i32) i32.const 512)
            (func (export "rh_init") (result i32)
                (call $ui_publish (i32.const 0) (i32.const 19) (i32.const 32) (i32.const {btn_len})))
            (func (export "rh_on_event") (param $kind i32) (param $ptr i32) (param $len i32) (result i32)
                (if (i32.eq (local.get $kind) (i32.const 4))
                    (then
                        (drop (call $kv_set (i32.const 128) (i32.const 5) (local.get $ptr) (local.get $len)))
                        (drop (call $kv_set (i32.const 144) (i32.const 7) (i32.const 144) (i32.const 7)))))
                i32.const 0)
        )
        "#,
        btn_lit = serde_json::to_string(btn_nodes).unwrap(),
        btn_len = btn_nodes.len(),
    ))
    .unwrap();

    let manifest = json!({
        "id": "community.ev-ui",
        "name": "Event Fallback UI",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "declarative", "slots": ["SettingsPluginPanel"] },
        "permissions": ["ui.slots", "storage.kv"]
    });
    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&manifest, &wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    let mut trust = signer.trust_store_for_server(srv);
    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr,
        trust.clone(),
        true, // even with dev_mode=true, revocation MUST win!
        WasmHostLimits::default(),
    );
    host.start_enabled_plugins();

    wait_until("ev-ui running", Duration::from_secs(5), || {
        host.plugin_snapshot("community.ev-ui")
            .map(|s| s.state == PluginRuntimeState::Running)
            .unwrap_or(false)
    });

    host.send_ui_action(
        "community.ev-ui",
        PluginSlot::SettingsPluginPanel,
        "b1",
        "click",
        json!(true),
    );
    wait_until("ui action routed to rh_on_event(EVENT_UI_ACTION)", Duration::from_secs(5), || {
        host.wasm_kv_get("community.ev-ui", "kind_ok") == Some(b"kind_ok".to_vec())
    });
    let ev_json = String::from_utf8(host.wasm_kv_get("community.ev-ui", "ui_ev").unwrap()).unwrap();
    assert!(ev_json.contains("\"type\":\"ui.action\""));
    assert!(ev_json.contains("\"controlId\":\"b1\""));

    // Unconfirming server key under dev_mode=true downgrades live status from Verified -> Untrusted
    assert!(trust.unconfirm_server_key(srv, &signer.key_id));
    host.set_v2_security_context(trust.clone(), BTreeSet::new(), true);
    let downgraded = host.plugin_snapshot("community.ev-ui").unwrap();
    assert_eq!(downgraded.state, PluginRuntimeState::Running);
    assert_eq!(downgraded.signature_status, Some(SignatureStatus::Untrusted));

    // Revoke signer's key -> even with dev_mode=true, running plugin is immediately stopped & rejected!
    trust.revoke_key(&signer.key_id).unwrap();
    host.set_v2_security_context(trust, BTreeSet::new(), true);
    let snap = host.plugin_snapshot("community.ev-ui").unwrap();
    assert!(matches!(snap.state, PluginRuntimeState::Crashed(_)));
    assert!(snap.ui_specs.is_empty());
    assert!(snap.error.unwrap().contains("PLUGIN_SIGNATURE_KEY_REVOKED"));

    host.reload_plugin("community.ev-ui");
    wait_until("revoked plugin still rejected on reload", Duration::from_secs(5), || {
        host.plugin_snapshot("community.ev-ui")
            .and_then(|s| s.error)
            .map(|e| e.contains("PLUGIN_SIGNATURE_KEY_REVOKED"))
            .unwrap_or(false)
    });

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_memory_cap_overrides_higher_manifest_limit_and_canvas_mode_publishes_draw_list() {
    let dir = temp_plugins_dir("host-mem-cap");
    let pkg_mgr = PluginPackageManager::new(dir.clone());
    let signer = TestSigner::deterministic(0x77);
    let srv = "https://plugins.test.local";

    // Module asks 32 pages (2 MiB), manifest claims maxMemoryMiB=128, but host cap is 1 MiB.
    let wasm = wat::parse_str(r#"(module (memory (export "memory") 32))"#).unwrap();
    let manifest = json!({
        "id": "community.hostcap",
        "name": "Host Cap Test",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "none" },
        "limits": { "maxMemoryMiB": 128 }
    });
    let install_opts = VerifyOptions::desktop_default(signer.trusted_map(), BTreeSet::new(), false);
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&manifest, &wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    // Phase 2C: ui.mode = "canvas" is now enabled and publishes 2D vector draw lists via `canvas_publish`.
    let slot = "WorkspaceCustomTab";
    let draw_list = r#"{"id":"latency_plot","width":320,"height":100,"commands":[{"op":"polyline","points":[{"x":0,"y":80},{"x":160,"y":30},{"x":320,"y":55}],"color":{"r":46,"g":204,"b":113},"strokeWidth":2.0},{"op":"circle","cx":160,"cy":30,"radius":4,"fill":{"r":255,"g":255,"b":255}}]}"#;
    let canvas_wat = format!(
        r#"
        (module
            (import "rushhush" "canvas_publish" (func $canvas_publish (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{slot}")
            (data (i32.const 64) {draw_lit})
            (func (export "rh_init") (result i32)
                (call $canvas_publish (i32.const 0) (i32.const {slot_len}) (i32.const 64) (i32.const {draw_len})))
        )
        "#,
        slot = slot,
        slot_len = slot.len(),
        draw_lit = serde_json::to_string(draw_list).unwrap(),
        draw_len = draw_list.len(),
    );
    let canvas_wasm = wat::parse_str(&canvas_wat).unwrap();
    let canvas_manifest = json!({
        "id": "community.canvas-live",
        "name": "Canvas Live",
        "version": "1.0.0",
        "apiVersion": 2,
        "kind": "wasm",
        "platforms": ["desktop"],
        "entrypoint": "plugin.wasm",
        "ui": { "mode": "canvas", "slots": ["WorkspaceCustomTab"] },
        "permissions": ["ui.slots"]
    });
    pkg_mgr
        .verify_and_install(
            &build_rhplugin(&canvas_manifest, &canvas_wasm, Some(&signer)),
            &install_opts,
            None,
            Some(srv),
            false,
        )
        .unwrap();

    let limits = WasmHostLimits {
        max_memory_mib: 1,
        ..WasmHostLimits::default()
    };
    let host = PluginHost::with_descriptors_and_v2(
        vec![],
        vec![],
        pkg_mgr,
        signer.trust_store_for_server(srv),
        false,
        limits,
    );
    host.start_enabled_plugins();

    wait_until("host cap rejected as Crashed and canvas plugin running", Duration::from_secs(5), || {
        matches!(
            host.plugin_snapshot("community.hostcap").map(|s| s.state),
            Some(PluginRuntimeState::Crashed(_))
        ) && matches!(
            host.plugin_snapshot("community.canvas-live").map(|s| s.state),
            Some(PluginRuntimeState::Running)
        )
    });
    assert!(host
        .plugin_snapshot("community.hostcap")
        .unwrap()
        .error
        .unwrap()
        .to_ascii_lowercase()
        .contains("memory"));

    let slot_nodes = host.ui_nodes_for_slot(PluginSlot::WorkspaceCustomTab);
    let (_, nodes) = slot_nodes
        .iter()
        .find(|(pid, _)| pid == "community.canvas-live")
        .expect("expected WorkspaceCustomTab canvas nodes");
    assert!(matches!(
        nodes.first(),
        Some(UiNode::Canvas { id, width: 320, height: 100, commands, .. })
        if id == "latency_plot" && commands.len() == 2
    ));

    host.disable_plugin("community.canvas-live");
    assert!(host.ui_nodes_for_slot(PluginSlot::WorkspaceCustomTab).is_empty());

    host.stop_all();
    let _ = fs::remove_dir_all(&dir);
}
