//! End-to-end tests for RushHushPluginBridge (desktop#7 / specs/plugin-bridge-sdk.md):
//! - All 60 valid & invalid wire-message fixtures from `rushhush-docs`
//! - Step 13 rejection of `ipc.control` / `net.local_loopback` for `kind=web-extension`
//! - 10-step host enforcement pipeline (`BridgeSession`)
//! - Custom-protocol sandbox file resolver (`PluginProtocolHandler`)
//! - `net.fetch` SSRF, header, and payload enforcement
//! - `storage.kv` per-(serverOrigin, pluginId) isolation & quotas
//! - Frozen JS SDK + 37 `--rh-*` CSS variables init script generation

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use rushhush_core::api_client::{Attachment, ChatMessage, VoiceMemberState};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use rushhush_core::plugin_bridge::{
    build_host_dispatch_js, build_init_script, execute_net_fetch, is_blocked_ip,
    is_forbidden_net_header, is_same_plugin_origin, is_valid_dotted_quad_ipv4,
    parse_bridge_json, plugin_entry_wry_url, plugin_origin_for_platform, plugin_origin_host,
    sanitize_game_lan_channel_id, sanitize_virtual_ipv4, validate_bridge_message,
    validate_event_data_schema, validate_net_fetch_url, validate_voice_play_clip_result,
    BridgeAction, BridgeError, BridgeErrorCode, BridgeEventKind, BridgeIncomingOutcome,
    BridgeMethod, BridgeSession, BridgeSessionConfig, BridgeTheme, LaunchSource, MessageSummary,
    NetFetchRequest, PluginKvStore, PluginProtocolHandler, VoiceMember, VoiceState,
    GRAPHITE_DARK_THEME_VARS, MAX_PLAY_CLIP_BYTES, MAX_PLUGIN_TO_HOST_BYTES,
    PLAY_CLIP_COOLDOWN_MS, STRICT_CSP_HEADER,
};
use rushhush_core::plugin_package::{
    verify_package, FileHashEntry, PluginErrorCode, VerifyOptions,
};
use rushhush_core::plugin_zip::write_stored_zip;

fn bridge_fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("plugin-v2")
        .join("bridge-message")
}

fn json_files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read fixture dir {}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
}

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "rushhush-bridge-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_session(perms: &[&str], slots: &[&str], channel_id: Option<&str>) -> BridgeSession {
    let origin = plugin_origin_for_platform("community.soundboard", true);
    BridgeSession::new(BridgeSessionConfig {
        plugin_id: "community.soundboard".to_string(),
        plugin_version: "0.1.0".to_string(),
        plugin_name: "Soundboard".to_string(),
        expected_origin: origin,
        granted_permissions: perms.iter().map(|s| (*s).to_string()).collect(),
        declared_ui_slots: slots.iter().map(|s| (*s).to_string()).collect(),
        launch_source: LaunchSource::User,
        launch_slot: Some("VoiceDockAction".to_string()),
        host_version: "0.2.0".to_string(),
        locale: "zh-CN".to_string(),
        context_channel_id: channel_id.map(str::to_string),
    })
    .unwrap()
}

fn handshake(sess: &mut BridgeSession) -> Value {
    let url = format!("{}/ui/index.html", sess.expected_origin());
    let req = json!({
        "rhb": 1,
        "type": "request",
        "id": "hs-0",
        "method": "host.getContext",
        "params": {}
    })
    .to_string();
    match sess.handle_incoming(&url, &req) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            assert_eq!(responses.len(), 1);
            let parsed = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(parsed["ok"], true);
            assert!(validate_bridge_message(&parsed).is_ok());
            parsed["result"].clone()
        }
        other => panic!("expected handshake response, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1. All 60 normative wire-message fixtures from rushhush-docs
// ---------------------------------------------------------------------------

#[test]
fn all_60_bridge_message_fixtures_match_schema() {
    let root = bridge_fixture_root();
    let valid_files = json_files_in(&root.join("valid"));
    let invalid_files = json_files_in(&root.join("invalid"));
    assert!(
        valid_files.len() >= 19,
        "expected >= 19 valid fixtures, found {}",
        valid_files.len()
    );
    assert!(
        invalid_files.len() >= 41,
        "expected >= 41 invalid fixtures, found {}",
        invalid_files.len()
    );
    assert_eq!(valid_files.len() + invalid_files.len(), 60);

    for path in &valid_files {
        let raw = fs::read(path).unwrap();
        let val = parse_bridge_json(&raw)
            .unwrap_or_else(|e| panic!("valid fixture {} failed parse: {e}", path.display()));
        validate_bridge_message(&val)
            .unwrap_or_else(|e| panic!("valid fixture {} rejected: {e}", path.display()));
    }

    for path in &invalid_files {
        let raw = fs::read(path).unwrap();
        let res = parse_bridge_json(&raw).and_then(|v| validate_bridge_message(&v));
        assert!(
            res.is_err(),
            "invalid fixture {} was unexpectedly accepted",
            path.display()
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Step 13 semantic rejection of sidecar permissions on web-extension
// ---------------------------------------------------------------------------

#[test]
fn web_extension_manifest_rejects_ipc_control_and_local_loopback() {
    for forbidden in ["ipc.control", "net.local_loopback"] {
        let manifest_bytes = serde_json::to_vec(&json!({
            "id": "community.bad-webext",
            "name": "Bad WebExt",
            "version": "1.0.0",
            "apiVersion": 2,
            "kind": "web-extension",
            "platforms": ["desktop"],
            "ui": {
                "mode": "webview",
                "entry": "ui/index.html",
                "slots": ["StandaloneWindow"]
            },
            "permissions": [forbidden]
        }))
        .unwrap();
        let html_bytes = b"<!doctype html><html><body>hi</body></html>".to_vec();
        let hashes_bytes = serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "algorithm": "sha256",
            "files": {
                "manifest.json": {
                    "sha256": hex::encode(Sha256::digest(&manifest_bytes)),
                    "size": manifest_bytes.len()
                },
                "ui/index.html": {
                    "sha256": hex::encode(Sha256::digest(&html_bytes)),
                    "size": html_bytes.len()
                }
            }
        }))
        .unwrap();

        let pkg = write_stored_zip(&[
            ("manifest.json", &manifest_bytes),
            ("hashes.json", &hashes_bytes),
            ("ui/index.html", &html_bytes),
        ]);
        let opts = VerifyOptions::desktop_default(BTreeMap::new(), BTreeSet::new(), true);
        let err = verify_package(&pkg, &opts)
            .expect_err("web-extension requesting sidecar permission must be rejected");
        assert_eq!(
            err.code,
            PluginErrorCode::PluginManifestInvalid,
            "expected PLUGIN_MANIFEST_INVALID for {forbidden}, got {err}"
        );

        // BridgeSession::new must also refuse it as defense-in-depth.
        let sess_err = BridgeSession::new(BridgeSessionConfig {
            plugin_id: "community.bad-webext".into(),
            plugin_version: "1.0.0".into(),
            plugin_name: "Bad".into(),
            expected_origin: plugin_origin_for_platform("community.bad-webext", true),
            granted_permissions: vec![forbidden.into()],
            declared_ui_slots: vec![],
            launch_source: LaunchSource::User,
            launch_slot: None,
            host_version: "0.2.0".into(),
            locale: "zh-CN".into(),
            context_channel_id: None,
        })
        .err()
        .expect("BridgeSession must reject sidecar permissions");
        assert_eq!(sess_err.code, PluginErrorCode::PluginManifestInvalid);
    }
}

// ---------------------------------------------------------------------------
// 3. 10-step Host Enforcement Pipeline (`BridgeSession`)
// ---------------------------------------------------------------------------

#[test]
fn bridge_session_enforces_origin_handshake_permissions_params_and_cancel() {
    let mut sess = make_session(
        &["voice.state", "ui.slots", "storage.kv", "net.http"],
        &["VoiceDockAction"],
        Some("ch_100"),
    );
    let origin_url = format!("{}/ui/index.html", sess.expected_origin());

    // Step 4: calling before handshake returns PLUGIN_BRIDGE_NOT_READY.
    let pre = json!({ "rhb": 1, "type": "request", "id": "r1", "method": "voice.getState" }).to_string();
    match sess.handle_incoming(&origin_url, &pre) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["ok"], false);
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_NOT_READY");
            assert_eq!(v["error"]["retryable"], true);
        }
        other => panic!("expected NOT_READY, got {other:?}"),
    }

    // No non-closing events emitted before ready.
    assert!(sess
        .prepare_event(
            BridgeEventKind::VoiceSpeakingChanged,
            json!({ "channelId": "ch_100", "speakerIds": ["u1"] }),
            None
        )
        .is_none());

    // Handshake succeeds and returns HostContext with all 37 theme variables.
    let ctx = handshake(&mut sess);
    assert!(sess.is_ready());
    assert_eq!(ctx["bridgeVersion"], 1);
    assert_eq!(ctx["plugin"]["id"], "community.soundboard");
    assert_eq!(ctx["theme"]["name"], "graphite-dark");
    assert_eq!(ctx["theme"]["variables"].as_object().unwrap().len(), 37);

    // Step 2: duplicate JSON keys dropped; NaN/Infinity dropped; >2 MiB returns PAYLOAD_TOO_LARGE.
    assert_eq!(
        sess.handle_incoming(
            &origin_url,
            r#"{"rhb":1,"type":"request","id":"dup","id":"dup2","method":"voice.getState"}"#
        ),
        BridgeIncomingOutcome::Drop
    );
    assert_eq!(
        sess.handle_incoming(
            &origin_url,
            r#"{"rhb":1,"type":"request","id":"nan","method":"storage.set","params":{"key":"a","value":NaN}}"#
        ),
        BridgeIncomingOutcome::Drop
    );
    let huge = format!(
        "{{\"rhb\":1,\"type\":\"request\",\"id\":\"big-1\",\"method\":\"storage.set\",\"params\":{{\"key\":\"k\",\"value\":\"{}\"}}}}",
        "a".repeat(MAX_PLUGIN_TO_HOST_BYTES + 16)
    );
    match sess.handle_incoming(&origin_url, &huge) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["id"], "big-1");
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_PAYLOAD_TOO_LARGE");
        }
        other => panic!("expected PAYLOAD_TOO_LARGE, got {other:?}"),
    }

    // Step 3: wrong rhb dropped; plugin sending response/event rejected with BAD_MESSAGE.
    assert_eq!(
        sess.handle_incoming(
            &origin_url,
            r#"{"rhb":2,"type":"request","id":"r2","method":"voice.getState"}"#
        ),
        BridgeIncomingOutcome::Drop
    );
    match sess.handle_incoming(
        &origin_url,
        r#"{"rhb":1,"type":"response","id":"r3","ok":true,"result":{}}"#,
    ) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_BAD_MESSAGE");
        }
        other => panic!("expected BAD_MESSAGE, got {other:?}"),
    }

    // Step 5: unknown method / unexposed sidecar ipc.control -> UNKNOWN_METHOD.
    for unknown in ["ipc.control", "voice.setMuted", "fs.readFile"] {
        let req = json!({ "rhb": 1, "type": "request", "id": "unk-1", "method": unknown }).to_string();
        match sess.handle_incoming(&origin_url, &req) {
            BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
                let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
                assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_UNKNOWN_METHOD");
            }
            other => panic!("expected UNKNOWN_METHOD for {unknown}, got {other:?}"),
        }
    }

    // Step 6: permission denied (`message.send` was not granted).
    let send_req = json!({
        "rhb": 1, "type": "request", "id": "perm-1",
        "method": "message.send", "params": { "content": "hi" }
    })
    .to_string();
    match sess.handle_incoming(&origin_url, &send_req) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_PERMISSION_DENIED");
            assert_eq!(v["error"]["details"]["permission"], "message.send");
        }
        other => panic!("expected PERMISSION_DENIED, got {other:?}"),
    }

    // Step 7: undeclared ui slot -> INVALID_PARAMS; declared slot -> Execute.
    let bad_slot = json!({
        "rhb": 1, "type": "request", "id": "slot-bad",
        "method": "ui.updateSlot", "params": { "slot": "OverlayBadge", "badge": "1" }
    })
    .to_string();
    match sess.handle_incoming(&origin_url, &bad_slot) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_INVALID_PARAMS");
        }
        other => panic!("expected INVALID_PARAMS for undeclared slot, got {other:?}"),
    }

    // `window.setTitle` enforces plugin-name prefix (§4.2).
    let title_req = json!({
        "rhb": 1, "type": "request", "id": "t-1",
        "method": "window.setTitle", "params": { "title": "Settings" }
    })
    .to_string();
    match sess.handle_incoming(&origin_url, &title_req) {
        BridgeIncomingOutcome::Execute {
            action: BridgeAction::WindowSetTitle { prefixed_title, .. },
            ..
        } => {
            assert_eq!(prefixed_title, "Soundboard — Settings");
        }
        other => panic!("expected WindowSetTitle action, got {other:?}"),
    }
    assert!(sess.complete_request("t-1", Ok(json!({}))).is_some());

    // `bridge.cancel` cancels in-flight request & suppresses late completion.
    let fetch_req = json!({
        "rhb": 1, "type": "request", "id": "nf-1",
        "method": "net.fetch", "params": { "url": "https://api.example.com/v1/items" }
    })
    .to_string();
    assert!(matches!(
        sess.handle_incoming(&origin_url, &fetch_req),
        BridgeIncomingOutcome::Execute {
            method: BridgeMethod::NetFetch,
            ..
        }
    ));
    // Duplicate in-flight id rejected while nf-1 is pending.
    match sess.handle_incoming(&origin_url, &fetch_req) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_BAD_MESSAGE");
        }
        other => panic!("expected duplicate id BAD_MESSAGE, got {other:?}"),
    }
    let cancel_req = json!({
        "rhb": 1, "type": "request", "id": "c-1",
        "method": "bridge.cancel", "params": { "id": "nf-1" }
    })
    .to_string();
    match sess.handle_incoming(&origin_url, &cancel_req) {
        BridgeIncomingOutcome::ImmediateResponses {
            responses,
            cancelled_req_id,
        } => {
            assert_eq!(cancelled_req_id.as_deref(), Some("nf-1"));
            assert_eq!(responses.len(), 2);
            let r_cancelled = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(r_cancelled["id"], "nf-1");
            assert_eq!(r_cancelled["error"]["code"], "PLUGIN_BRIDGE_CANCELLED");
            let r_ok = parse_bridge_json(responses[1].as_bytes()).unwrap();
            assert_eq!(r_ok["id"], "c-1");
            assert_eq!(r_ok["ok"], true);
        }
        other => panic!("expected cancel responses, got {other:?}"),
    }
    assert!(sess.complete_request("nf-1", Ok(json!({}))).is_none());

    // Step 10: permitted event gets monotonic seq; unpermitted event is suppressed.
    let ev1 = sess
        .prepare_event(
            BridgeEventKind::VoiceSpeakingChanged,
            json!({ "channelId": "ch_100", "speakerIds": ["u_1"] }),
            None,
        )
        .expect("voice.state granted -> event allowed");
    let v_ev1 = parse_bridge_json(ev1.as_bytes()).unwrap();
    assert_eq!(v_ev1["seq"], 1);
    assert!(validate_bridge_message(&v_ev1).is_ok());

    assert!(sess
        .prepare_event(
            BridgeEventKind::ChannelCurrentChanged,
            json!({ "channel": null }),
            None
        )
        .is_none());

    // Step 1: Origin mismatch triggers immediate SecurityViolation + bridge.closing.
    match sess.handle_incoming("https://evil.example.com/pwn.html", &pre) {
        BridgeIncomingOutcome::SecurityViolation {
            closing_event_json, ..
        } => {
            let v = parse_bridge_json(closing_event_json.as_bytes()).unwrap();
            assert_eq!(v["event"], "bridge.closing");
            assert_eq!(v["data"]["reason"], "plugin_disabled");
            assert!(validate_bridge_message(&v).is_ok());
            assert!(sess.is_closing());
        }
        other => panic!("expected SecurityViolation, got {other:?}"),
    }

    // After closing, further incoming requests are dropped silently.
    assert_eq!(
        sess.handle_incoming(&origin_url, &pre),
        BridgeIncomingOutcome::Drop
    );
    assert!(!sess.audit_logs().is_empty());
}

#[test]
fn bridge_session_enforces_rate_limits_timeouts_and_message_channel_filter() {
    let mut sess = make_session(
        &["ui.slots", "message.read", "message.send", "net.http"],
        &["VoiceDockAction"],
        Some("ch_ctx"),
    );
    let url = format!("{}/ui/index.html", sess.expected_origin());
    handshake(&mut sess);

    let t0 = Instant::now();
    // ui.toast: 3 / 10s
    for i in 1..=3 {
        let req = json!({
            "rhb": 1, "type": "request", "id": format!("toast-{i}"),
            "method": "ui.toast", "params": { "message": "hello" }
        })
        .to_string();
        assert!(matches!(
            sess.handle_incoming_at(&url, &req, t0),
            BridgeIncomingOutcome::Execute { .. }
        ));
        sess.complete_request_at(&format!("toast-{i}"), Ok(json!({})), t0);
    }
    let req4 = json!({
        "rhb": 1, "type": "request", "id": "toast-4",
        "method": "ui.toast", "params": { "message": "fourth" }
    })
    .to_string();
    match sess.handle_incoming_at(&url, &req4, t0) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_RATE_LIMITED");
            assert!(v["error"]["details"]["retryAfterMs"].as_u64().unwrap() > 0);
        }
        other => panic!("expected RATE_LIMITED on 4th toast, got {other:?}"),
    }
    // After 10s window elapses, toast succeeds again.
    let t10 = t0 + Duration::from_secs(11);
    assert!(matches!(
        sess.handle_incoming_at(&url, &req4, t10),
        BridgeIncomingOutcome::Execute { .. }
    ));
    sess.complete_request_at("toast-4", Ok(json!({})), t10);

    // net.fetch: max 4 concurrent in-flight requests
    for i in 1..=4 {
        let req = json!({
            "rhb": 1, "type": "request", "id": format!("nf-{i}"),
            "method": "net.fetch", "params": { "url": "https://api.example.com/a", "timeoutMs": 2000 }
        })
        .to_string();
        assert!(matches!(
            sess.handle_incoming_at(&url, &req, t10),
            BridgeIncomingOutcome::Execute { .. }
        ));
    }
    let nf5 = json!({
        "rhb": 1, "type": "request", "id": "nf-5",
        "method": "net.fetch", "params": { "url": "https://api.example.com/a" }
    })
    .to_string();
    match sess.handle_incoming_at(&url, &nf5, t10) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_RATE_LIMITED");
        }
        other => panic!("expected RATE_LIMITED on 5th concurrent net.fetch, got {other:?}"),
    }

    // Timeout sweep after 3s expires all 4 pending net.fetch requests.
    let expired = sess.expire_timeouts_at(t10 + Duration::from_secs(3));
    assert_eq!(expired.len(), 4);
    for (_, resp_json) in expired {
        let v = parse_bridge_json(resp_json.as_bytes()).unwrap();
        assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_TIMEOUT");
        assert_eq!(v["error"]["retryable"], true);
    }

    // Message events filtered strictly to context channel + attachment URL stripped.
    let chat = ChatMessage {
        id: "msg_1".into(),
        channel_id: "ch_ctx".into(),
        author_id: "u_1".into(),
        author_display_name: "Alice".into(),
        content: "hi".into(),
        pinned: false,
        attachments: vec![Attachment {
            id: "att_1".into(),
            channel_id: "ch_ctx".into(),
            uploader_id: "u_1".into(),
            filename: "pic.png".into(),
            content_type: "image/png".into(),
            size: 1024,
            is_image: true,
            url: "https://cdn.example.com/secret?sig=xyz".into(),
            created_at: "2026-12-23T12:00:00Z".into(),
        }],
        created_at: "2026-12-23T12:00:00Z".into(),
    };
    let summary = MessageSummary::from(&chat);
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert!(summary_json["attachments"][0].get("url").is_none());

    // Wrong channel suppressed.
    assert!(sess
        .prepare_event(
            BridgeEventKind::MessageCreated,
            json!({ "message": summary_json }),
            Some("ch_other")
        )
        .is_none());
    // Matching context channel passes & satisfies strict wire schema.
    let ev = sess
        .prepare_event(
            BridgeEventKind::MessageCreated,
            json!({ "message": summary_json }),
            Some("ch_ctx"),
        )
        .expect("context channel message event must pass");
    let parsed_ev = parse_bridge_json(ev.as_bytes()).unwrap();
    assert!(validate_bridge_message(&parsed_ev).is_ok());
}

// ---------------------------------------------------------------------------
// 4. Custom-protocol sandbox resolver (`PluginProtocolHandler`)
// ---------------------------------------------------------------------------

#[test]
fn protocol_handler_blocks_metadata_traversal_and_enforces_csp_on_every_response() {
    let dir = make_temp_dir("proto");
    fs::create_dir_all(dir.join("ui")).unwrap();

    let manifest_bytes = b"{\"secret\":\"manifest\"}";
    let hashes_bytes = b"{\"secret\":\"hashes\"}";
    let sig_bytes = b"{\"secret\":\"signature\"}";
    let html_bytes = b"<!doctype html><h1>Hello</h1>";
    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
    let bin_bytes = b"\x00\x01\x02\x03";
    let unregistered_bytes = b"unregistered disk file";

    fs::write(dir.join("manifest.json"), manifest_bytes).unwrap();
    fs::write(dir.join("hashes.json"), hashes_bytes).unwrap();
    fs::write(dir.join("signature.json"), sig_bytes).unwrap();
    fs::write(dir.join("ui/index.html"), html_bytes).unwrap();
    fs::write(dir.join("ui/icon.svg"), svg_bytes).unwrap();
    fs::write(dir.join("ui/data.xyz"), bin_bytes).unwrap();
    fs::write(dir.join("ui/extra.txt"), unregistered_bytes).unwrap();

    let entry = |b: &[u8]| FileHashEntry {
        sha256: hex::encode(Sha256::digest(b)),
        size: b.len() as u64,
    };
    let mut files = BTreeMap::new();
    files.insert("manifest.json".to_string(), entry(manifest_bytes));
    files.insert("ui/index.html".to_string(), entry(html_bytes));
    files.insert("ui/icon.svg".to_string(), entry(svg_bytes));
    files.insert("ui/data.xyz".to_string(), entry(bin_bytes));

    let pid = "community.soundboard";
    let h = plugin_origin_host(pid);
    let handler = PluginProtocolHandler::new(pid, dir.clone(), files).unwrap();

    let assert_sec_headers = |resp: &rushhush_core::plugin_bridge::ProtocolResponse| {
        assert_eq!(resp.header("Content-Security-Policy"), Some(STRICT_CSP_HEADER));
        assert_eq!(resp.header("X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(resp.header("Cross-Origin-Opener-Policy"), Some("same-origin"));
        assert_eq!(resp.header("Referrer-Policy"), Some("no-referrer"));
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
    };

    // Valid GET (both Unix `rhplugin://<h>/...` and Windows `https://rhplugin.<h>/...` + query string).
    let r_unix = handler.handle_request("GET", &format!("rhplugin://{h}/ui/index.html?v=1"));
    assert_eq!(r_unix.status, 200);
    assert_eq!(r_unix.header("Content-Type"), Some("text/html; charset=utf-8"));
    assert_eq!(r_unix.body, html_bytes);
    assert_sec_headers(&r_unix);

    let r_win = handler.handle_request("GET", &format!("https://rhplugin.{h}/ui/icon.svg"));
    assert_eq!(r_win.status, 200);
    assert_eq!(r_win.header("Content-Type"), Some("image/svg+xml"));
    assert_sec_headers(&r_win);

    // Unknown extension falls back to application/octet-stream.
    let r_bin = handler.handle_request("GET", &format!("rhplugin://{h}/ui/data.xyz"));
    assert_eq!(r_bin.status, 200);
    assert_eq!(r_bin.header("Content-Type"), Some("application/octet-stream"));
    assert_sec_headers(&r_bin);

    // HEAD returns empty body with headers.
    let r_head = handler.handle_request("HEAD", &format!("rhplugin://{h}/ui/index.html"));
    assert_eq!(r_head.status, 200);
    assert!(r_head.body.is_empty());
    assert_sec_headers(&r_head);

    // Non-GET/HEAD -> 405 WITH CSP & security headers.
    let r_post = handler.handle_request("POST", &format!("rhplugin://{h}/ui/index.html"));
    assert_eq!(r_post.status, 405);
    assert_sec_headers(&r_post);

    // Blocked metadata, traversal, percent-encoding tricks, unregistered files,
    // directory listing, and foreign plugin host MUST ALL return 404 WITH CSP!
    let other_h = plugin_origin_host("community.other");
    for blocked_uri in [
        format!("rhplugin://{h}/manifest.json"),
        format!("rhplugin://{h}/MANIFEST.JSON"),
        format!("rhplugin://{h}/%6d%61%6e%69%66%65%73%74.json"),
        format!("rhplugin://{h}/hashes.json"),
        format!("rhplugin://{h}/signature.json"),
        format!("https://rhplugin.{h}/manifest.json"),
        format!("https://rhplugin.{h}/hashes.json"),
        format!("https://rhplugin.{h}/signature.json"),
        format!("rhplugin://{h}/../secret.txt"),
        format!("rhplugin://{h}/ui/../manifest.json"),
        format!("rhplugin://{h}/ui/%2e%2e/manifest.json"),
        format!("rhplugin://{h}/ui/..%2fmanifest.json"),
        format!("rhplugin://{h}/ui/index.html%00.png"),
        format!("rhplugin://{h}/ui/extra.txt"),
        format!("rhplugin://{h}/"),
        format!("rhplugin://{h}/ui/"),
        format!("rhplugin://{other_h}/ui/index.html"),
        format!("https://rhplugin.{other_h}/ui/index.html"),
        "https://evil.example.com/ui/index.html".to_string(),
    ] {
        let resp = handler.handle_request("GET", &blocked_uri);
        assert_eq!(
            resp.status, 404,
            "URI {blocked_uri} should return 404, got {}",
            resp.status
        );
        assert_sec_headers(&resp);
    }

    // TOCTOU tampering detection: modifying a file on disk after verification -> 404.
    fs::write(dir.join("ui/index.html"), b"<!doctype html><h1>PWNED</h1>").unwrap();
    let r_tampered = handler.handle_request("GET", &format!("rhplugin://{h}/ui/index.html"));
    assert_eq!(r_tampered.status, 404);
    assert_sec_headers(&r_tampered);

    // Verify origin helpers match spec §2.2.
    assert!(h.starts_with('p') && h.len() == 33);
    assert_eq!(
        plugin_origin_for_platform(pid, false),
        format!("rhplugin://{h}")
    );
    assert_eq!(
        plugin_origin_for_platform(pid, true),
        format!("https://rhplugin.{h}")
    );
    assert_eq!(
        plugin_entry_wry_url(pid, "ui/index.html"),
        format!("rhplugin://{h}/ui/index.html")
    );
    assert!(is_same_plugin_origin(
        &format!("https://rhplugin.{h}/ui/index.html?x=1"),
        &format!("https://rhplugin.{h}")
    ));
    assert!(!is_same_plugin_origin(
        &format!("http://rhplugin.{h}/ui/index.html"),
        &format!("https://rhplugin.{h}")
    ));

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 5. `net.fetch` SSRF, URL, and forbidden header enforcement
// ---------------------------------------------------------------------------

#[tokio::test]
async fn net_fetch_ssrf_and_policy_rejections() {
    // Blocked private / loopback / link-local / CGNAT / multicast / IPv6 ULA / mapped IPv4.
    let blocked_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(127, 255, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fd12:3456::1".parse().unwrap()),
        IpAddr::V6("ff02::1".parse().unwrap()),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
        IpAddr::V6("64:ff9b::10.0.0.1".parse().unwrap()),
    ];
    for &ip in blocked_ips {
        assert!(is_blocked_ip(ip), "expected IP {ip} to be blocked");
    }

    for &public_ip in &[
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V6("2606:4700:4700::1111".parse().unwrap()),
    ] {
        assert!(!is_blocked_ip(public_ip), "expected public IP {public_ip} allowed");
    }

    // URL policy rejections.
    for bad_url in [
        "http://api.example.com/",
        "file:///etc/passwd",
        "https://user:pass@api.example.com/v1",
        "https://api.example.com/v1#frag",
        "https://api.example.com\\@evil.com/",
        "https://localhost/api",
        "https://sub.localhost/api",
        "https://127.0.0.1/api",
        "https://2130706433/api",
        "https://0x7f000001/api",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.5/internal",
        "https://[::1]/secret",
        "https://[::ffff:127.0.0.1]/secret",
    ] {
        let err = validate_net_fetch_url(bad_url)
            .expect_err(&format!("URL {bad_url} should be blocked"));
        assert_eq!(err.code, BridgeErrorCode::NetBlocked);
    }

    // Forbidden headers.
    for bad_hdr in [
        "Host",
        "Cookie",
        "Cookie2",
        "Origin",
        "Referer",
        "Connection",
        "Content-Length",
        "Transfer-Encoding",
        "TE",
        "Upgrade",
        "Expect",
        "Keep-Alive",
        "Proxy-Authorization",
        "Sec-Fetch-Mode",
    ] {
        assert!(
            is_forbidden_net_header(bad_hdr),
            "header {bad_hdr} must be forbidden"
        );
    }
    assert!(!is_forbidden_net_header("Content-Type"));
    assert!(!is_forbidden_net_header("X-Api-Key"));

    // BridgeSession returns PLUGIN_BRIDGE_NET_BLOCKED on forbidden headers & http URLs.
    let mut sess = make_session(&["net.http"], &[], None);
    let url = format!("{}/ui/index.html", sess.expected_origin());
    handshake(&mut sess);
    for (id, params) in [
        ("b1", json!({ "url": "http://api.example.com/" })),
        (
            "b2",
            json!({ "url": "https://api.example.com/", "headers": { "Cookie": "sid=1" } }),
        ),
        (
            "b3",
            json!({ "url": "https://api.example.com/", "headers": { "Sec-Fetch-Site": "none" } }),
        ),
    ] {
        let req = json!({ "rhb": 1, "type": "request", "id": id, "method": "net.fetch", "params": params }).to_string();
        match sess.handle_incoming(&url, &req) {
            BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
                let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
                assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_NET_BLOCKED");
            }
            other => panic!("expected NET_BLOCKED for {id}, got {other:?}"),
        }
    }

    // Async execute_net_fetch blocks loopback/metadata immediately with PLUGIN_BRIDGE_NET_BLOCKED.
    let req = NetFetchRequest {
        url: "https://169.254.169.254/latest/meta-data/".into(),
        method: "GET".into(),
        headers: vec![],
        body: None,
        timeout_ms: 2000,
    };
    let err: BridgeError = execute_net_fetch(&req, "community.demo", "0.1.0")
        .await
        .expect_err("SSRF to metadata IP must fail");
    assert_eq!(err.code, BridgeErrorCode::NetBlocked);
}

// ---------------------------------------------------------------------------
// 6. `storage.kv` isolation & quota enforcement
// ---------------------------------------------------------------------------

#[test]
fn storage_kv_isolates_namespaces_and_enforces_quotas() {
    let dir = make_temp_dir("kv");
    let store = PluginKvStore::new(dir.clone());

    let srv_a = "https://a.example.com:443";
    let srv_b = "https://b.example.com";
    let p1 = "community.soundboard";
    let p2 = "community.whiteboard";

    assert_eq!(store.get(srv_a, p1, "missing").unwrap(), Value::Null);
    store
        .set(srv_a, p1, "audio:gain", json!({ "gain": 0.75, "muted": false }))
        .unwrap();
    store.set(srv_a, p1, "audio:bank", json!("default")).unwrap();
    store.set(srv_a, p1, "ui:compact", json!(true)).unwrap();

    // Exact roundtrip including floats.
    assert_eq!(
        store.get(srv_a, p1, "audio:gain").unwrap(),
        json!({ "gain": 0.75, "muted": false })
    );
    // Lexicographic prefix keys.
    assert_eq!(
        store.keys(srv_a, p1, Some("audio:")).unwrap(),
        vec!["audio:bank".to_string(), "audio:gain".to_string()]
    );
    assert_eq!(
        store.keys(srv_a, p1, None).unwrap(),
        vec![
            "audio:bank".to_string(),
            "audio:gain".to_string(),
            "ui:compact".to_string()
        ]
    );

    // Different server origin is isolated.
    assert_eq!(store.get(srv_b, p1, "audio:gain").unwrap(), Value::Null);
    store.set(srv_b, p1, "audio:gain", json!(0.25)).unwrap();
    assert_eq!(store.get(srv_b, p1, "audio:gain").unwrap(), json!(0.25));
    assert_eq!(
        store.get(srv_a, p1, "audio:gain").unwrap(),
        json!({ "gain": 0.75, "muted": false })
    );

    // Different plugin on same server is isolated.
    assert_eq!(store.get(srv_a, p2, "audio:gain").unwrap(), Value::Null);
    store.set(srv_a, p2, "board:page", json!(1)).unwrap();

    // Delete works and is idempotent.
    store.delete(srv_a, p1, "ui:compact").unwrap();
    store.delete(srv_a, p1, "nonexistent").unwrap();
    assert_eq!(store.get(srv_a, p1, "ui:compact").unwrap(), Value::Null);

    // 64 KiB single-value quota enforced.
    let big_val = json!("x".repeat(65 * 1024));
    let err = store.set(srv_a, p1, "too_big", big_val).unwrap_err();
    assert_eq!(err.code, BridgeErrorCode::StorageQuota);

    // Uninstall wipes ALL server namespaces for p1, leaving p2 untouched.
    let removed = store.delete_plugin_all_namespaces(p1);
    assert_eq!(removed, 2);
    assert_eq!(store.get(srv_a, p1, "audio:gain").unwrap(), Value::Null);
    assert_eq!(store.get(srv_b, p1, "audio:gain").unwrap(), Value::Null);
    assert_eq!(store.get(srv_a, p2, "board:page").unwrap(), json!(1));

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 7. 37 `--rh-*` CSS Variables & Frozen JS SDK init script
// ---------------------------------------------------------------------------

#[test]
fn init_script_injects_all_37_theme_vars_and_frozen_sdk() {
    let theme = BridgeTheme::graphite_dark();
    assert_eq!(theme.variables.len(), 37);
    assert_eq!(GRAPHITE_DARK_THEME_VARS.len(), 37);

    let theme_val = serde_json::to_value(&theme).unwrap();
    validate_event_data_schema(BridgeEventKind::ThemeChanged, &theme_val)
        .expect("graphite-dark theme must satisfy theme.changed schema");

    let script = build_init_script("__rhb_recv_test", &theme);
    for (k, v) in GRAPHITE_DARK_THEME_VARS {
        assert!(script.contains(k), "init script missing CSS variable {k}");
        assert!(
            script.contains(&serde_json::to_string(v).unwrap()),
            "init script missing value for {k}"
        );
    }
    assert!(script.contains("data-rh-theme"));
    assert!(script.contains("colorScheme = \"dark\""));
    assert!(script.contains("Object.freeze"));
    assert!(script.contains("configurable: false"));
    assert!(script.contains("RushHushPluginBridge"));
    assert!(script.contains("RushHushBridgeError"));
    assert!(script.contains("getUserMedia"));
    assert!(script.contains("getDisplayMedia"));

    // Host dispatch JS safely escapes quotes, newlines, and line separators.
    let dispatch = build_host_dispatch_js(
        "__rhb_recv_test",
        "{\"a\":\"line1\nline2\\u2028</script>\"}",
    );
    assert!(dispatch.starts_with("window[\"__rhb_recv_test\"]&&window[\"__rhb_recv_test\"]("));
    assert!(!dispatch.contains('\n'));
}

#[test]
fn install_load_verified_and_protocol_serve_web_extension_end_to_end() {
    use rushhush_core::plugin_package::PluginPackageManager;

    let plugins_dir = make_temp_dir("webext-e2e");
    let mgr = PluginPackageManager::new(plugins_dir.clone());

    let manifest_bytes = serde_json::to_vec(&json!({
        "id": "community.mini-board",
        "name": "Mini Board",
        "version": "0.1.0",
        "apiVersion": 2,
        "kind": "web-extension",
        "platforms": ["desktop"],
        "ui": {
            "mode": "webview",
            "entry": "ui/index.html",
            "slots": ["StandaloneWindow", "VoiceDockAction"]
        },
        "permissions": ["voice.state", "storage.kv", "ui.slots"]
    }))
    .unwrap();
    let html_bytes = b"<!doctype html><html><body>Mini Board</body></html>".to_vec();
    let js_bytes = b"window.RushHushPluginBridge.ready();".to_vec();
    let hashes_bytes = serde_json::to_vec(&json!({
        "schemaVersion": 1,
        "algorithm": "sha256",
        "files": {
            "manifest.json": {
                "sha256": hex::encode(Sha256::digest(&manifest_bytes)),
                "size": manifest_bytes.len()
            },
            "ui/index.html": {
                "sha256": hex::encode(Sha256::digest(&html_bytes)),
                "size": html_bytes.len()
            },
            "ui/app.js": {
                "sha256": hex::encode(Sha256::digest(&js_bytes)),
                "size": js_bytes.len()
            }
        }
    }))
    .unwrap();
    let pkg = write_stored_zip(&[
        ("manifest.json", &manifest_bytes),
        ("hashes.json", &hashes_bytes),
        ("ui/index.html", &html_bytes),
        ("ui/app.js", &js_bytes),
    ]);

    let opts = VerifyOptions::desktop_default(BTreeMap::new(), BTreeSet::new(), true);
    let installed = mgr
        .verify_and_install(&pkg, &opts, None, None, true)
        .expect("valid web-extension package must install in dev mode");
    let verified = mgr
        .load_verified_package(&installed.id, &opts)
        .expect("load_verified_package must succeed");
    let handler = PluginProtocolHandler::from_verified_package(&verified)
        .expect("protocol handler must construct from verified web-extension");
    let h = plugin_origin_host(&installed.id);

    let ok_html = handler.handle_request("GET", &format!("https://rhplugin.{h}/ui/index.html"));
    assert_eq!(ok_html.status, 200);
    assert_eq!(ok_html.body, html_bytes);
    assert_eq!(ok_html.header("Content-Security-Policy"), Some(STRICT_CSP_HEADER));

    let blocked_manifest =
        handler.handle_request("GET", &format!("https://rhplugin.{h}/manifest.json"));
    assert_eq!(blocked_manifest.status, 404);
    assert_eq!(
        blocked_manifest.header("Content-Security-Policy"),
        Some(STRICT_CSP_HEADER)
    );

    // Tampering with ui/app.js on disk triggers PLUGIN_HASH_MISMATCH at load time!
    fs::write(verified.package_dir.join("ui/app.js"), b"alert('tampered')").unwrap();
    let err = mgr
        .load_verified_package(&installed.id, &opts)
        .expect_err("tampered web-extension must fail load-time re-verification");
    assert_eq!(err.code, PluginErrorCode::PluginHashMismatch);

    let _ = fs::remove_dir_all(&plugins_dir);
}

// ---------------------------------------------------------------------------
// 9. Game LAN optional read-only fields on VoiceMember (desktop#18)
// ---------------------------------------------------------------------------

#[test]
fn voice_member_gamelan_sanitizes_cidr_and_drops_invalid_values() {
    assert!(is_valid_dotted_quad_ipv4("10.144.12.5"));
    assert!(is_valid_dotted_quad_ipv4("0.0.0.0"));
    assert!(is_valid_dotted_quad_ipv4("255.255.255.255"));
    assert!(!is_valid_dotted_quad_ipv4("10.144.12.999"));
    assert!(!is_valid_dotted_quad_ipv4("10.144.12.5/24"));
    assert!(!is_valid_dotted_quad_ipv4("10.01.12.5"));
    assert!(!is_valid_dotted_quad_ipv4("10.144.12"));
    assert!(!is_valid_dotted_quad_ipv4("10.144.12.5.1"));
    assert!(!is_valid_dotted_quad_ipv4("::1"));

    assert_eq!(
        sanitize_virtual_ipv4(Some("10.144.20.2/24")).as_deref(),
        Some("10.144.20.2")
    );
    assert_eq!(
        sanitize_virtual_ipv4(Some("  10.144.12.5/32 ")).as_deref(),
        Some("10.144.12.5")
    );
    assert_eq!(
        sanitize_virtual_ipv4(Some("10.144.12.5")).as_deref(),
        Some("10.144.12.5")
    );
    assert_eq!(sanitize_virtual_ipv4(Some("10.144.20.2/33")), None);
    assert_eq!(sanitize_virtual_ipv4(Some("10.144.20.2/bad")), None);
    assert_eq!(sanitize_virtual_ipv4(Some("10.144.12.999/24")), None);
    assert_eq!(sanitize_virtual_ipv4(Some("not-an-ip")), None);
    assert_eq!(sanitize_virtual_ipv4(Some("")), None);
    assert_eq!(sanitize_virtual_ipv4(None), None);

    assert_eq!(
        sanitize_game_lan_channel_id(Some("ch_01J0000000000000000000000G")).as_deref(),
        Some("ch_01J0000000000000000000000G")
    );
    assert_eq!(sanitize_game_lan_channel_id(Some("bad channel!")), None);
    assert_eq!(sanitize_game_lan_channel_id(Some("")), None);
    let too_long = "a".repeat(65);
    assert_eq!(sanitize_game_lan_channel_id(Some(&too_long)), None);

    let members = vec![
        VoiceMemberState {
            user_id: "u_alice".into(),
            display_name: "Alice".into(),
            muted: false,
            deafened: false,
            server_muted: false,
            game_lan_active: true,
            virtual_ipv4: Some("10.144.20.2/24".into()),
            game_lan_channel_id: Some("ch_lan_1".into()),
            ..Default::default()
        },
        VoiceMemberState {
            user_id: "u_bob".into(),
            display_name: "Bob".into(),
            muted: true,
            deafened: false,
            server_muted: false,
            game_lan_active: false,
            virtual_ipv4: Some("10.144.20.999".into()),
            game_lan_channel_id: Some("bad channel!".into()),
            ..Default::default()
        },
    ];
    let vs = VoiceState::from_desktop_state(
        Some("ch_voice_1"),
        "p2p_direct",
        Some("u_alice"),
        &members,
        &["u_alice".into()],
    );
    let wire = vs.to_wire_value();
    validate_event_data_schema(BridgeEventKind::VoiceStateChanged, &wire)
        .expect("sanitized voice.stateChanged payload must satisfy schema");

    assert_eq!(wire["self"]["gameLanActive"], json!(true));
    assert_eq!(wire["self"]["virtualIpv4"], json!("10.144.20.2"));
    assert_eq!(wire["self"]["gameLanChannelId"], json!("ch_lan_1"));

    let bob_obj = wire["members"][1].as_object().unwrap();
    assert_eq!(bob_obj.get("gameLanActive"), Some(&json!(false)));
    assert!(!bob_obj.contains_key("virtualIpv4"));
    assert!(!bob_obj.contains_key("gameLanChannelId"));

    // Explicit None omits all three optional fields for backwards compatibility.
    let legacy = VoiceMember {
        user_id: "u_old".into(),
        display_name: "Old".into(),
        muted: false,
        deafened: false,
        server_muted: false,
        speaking: false,
        game_lan_active: None,
        virtual_ipv4: None,
        game_lan_channel_id: None,
    };
    let legacy_val = serde_json::to_value(&legacy).unwrap();
    let legacy_obj = legacy_val.as_object().unwrap();
    assert!(!legacy_obj.contains_key("gameLanActive"));
    assert!(!legacy_obj.contains_key("virtualIpv4"));
    assert!(!legacy_obj.contains_key("gameLanChannelId"));

    // has_game_lan_diff detects Game LAN updates independently of speaking flicker.
    let mut vs_speaking = vs.clone();
    vs_speaking.members[0].speaking = false;
    vs_speaking.self_member.as_mut().unwrap().speaking = false;
    assert!(!vs.has_game_lan_diff(&vs_speaking));

    let mut vs_ip_changed = vs.clone();
    vs_ip_changed.members[0].virtual_ipv4 = Some("10.144.20.9".into());
    assert!(vs.has_game_lan_diff(&vs_ip_changed));
}

#[test]
fn voice_state_changed_gamelan_matches_docs_valid_and_invalid_fixtures() {
    // Matches rushhush-docs specs/fixtures/plugin-v2/bridge-message/valid/event-voice-stateChanged-gamelan.json
    let valid_fixture = json!({
        "rhb": 1,
        "type": "event",
        "event": "voice.stateChanged",
        "seq": 14,
        "data": {
            "inVoice": true,
            "channelId": "ch_01J0000000000000000000000C",
            "activeTransport": "p2p_direct",
            "self": {
                "userId": "u_01J0000000000000000000000A",
                "displayName": "Alice",
                "muted": false,
                "deafened": false,
                "serverMuted": false,
                "speaking": true,
                "gameLanActive": true,
                "virtualIpv4": "10.144.12.5",
                "gameLanChannelId": "ch_01J0000000000000000000000G"
            },
            "members": [
                {
                    "userId": "u_01J0000000000000000000000A",
                    "displayName": "Alice",
                    "muted": false,
                    "deafened": false,
                    "serverMuted": false,
                    "speaking": true,
                    "gameLanActive": true,
                    "virtualIpv4": "10.144.12.5",
                    "gameLanChannelId": "ch_01J0000000000000000000000G"
                },
                {
                    "userId": "u_01J0000000000000000000000B",
                    "displayName": "Bob",
                    "muted": true,
                    "deafened": false,
                    "serverMuted": false,
                    "speaking": false,
                    "gameLanActive": false,
                    "virtualIpv4": null,
                    "gameLanChannelId": null
                }
            ]
        }
    });
    validate_bridge_message(&valid_fixture)
        .expect("event-voice-stateChanged-gamelan.json fixture must validate");

    // Verify VoiceState::from_desktop_state serializes Alice's fields identically to the fixture.
    let vs = VoiceState::from_desktop_state(
        Some("ch_01J0000000000000000000000C"),
        "p2p_direct",
        Some("u_01J0000000000000000000000A"),
        &[
            VoiceMemberState {
                user_id: "u_01J0000000000000000000000A".into(),
                display_name: "Alice".into(),
                muted: false,
                deafened: false,
                server_muted: false,
                game_lan_active: true,
                virtual_ipv4: Some("10.144.12.5/24".into()),
                game_lan_channel_id: Some("ch_01J0000000000000000000000G".into()),
                ..Default::default()
            },
            VoiceMemberState {
                user_id: "u_01J0000000000000000000000B".into(),
                display_name: "Bob".into(),
                muted: true,
                deafened: false,
                server_muted: false,
                game_lan_active: false,
                virtual_ipv4: None,
                game_lan_channel_id: None,
                ..Default::default()
            },
        ],
        &["u_01J0000000000000000000000A".into()],
    );
    let serialized = vs.to_wire_value();
    assert_eq!(serialized["self"], valid_fixture["data"]["self"]);
    assert_eq!(serialized["members"][0], valid_fixture["data"]["members"][0]);
    validate_event_data_schema(BridgeEventKind::VoiceStateChanged, &serialized)
        .expect("serialized VoiceState must validate");

    // Deserializing fixture with explicit nulls works cleanly.
    let bob: VoiceMember = serde_json::from_value(valid_fixture["data"]["members"][1].clone())
        .expect("Bob with null optional fields must deserialize");
    assert_eq!(bob.game_lan_active, Some(false));
    assert_eq!(bob.virtual_ipv4, None);
    assert_eq!(bob.game_lan_channel_id, None);

    // Invalid fixtures from rushhush-docs must all be rejected.
    let invalid_cases = [
        json!({
            "rhb": 1, "type": "event", "event": "voice.stateChanged", "seq": 15,
            "data": {
                "inVoice": true, "channelId": "ch_1", "activeTransport": "sfu",
                "self": {
                    "userId": "u_1", "displayName": "Alice",
                    "muted": false, "deafened": false, "serverMuted": false, "speaking": false,
                    "gameLanActive": true, "virtualIpv4": "10.144.12.999", "gameLanChannelId": "ch_1"
                },
                "members": []
            }
        }),
        json!({
            "rhb": 1, "type": "event", "event": "voice.stateChanged", "seq": 16,
            "data": {
                "inVoice": true, "channelId": "ch_1", "activeTransport": "sfu",
                "self": {
                    "userId": "u_1", "displayName": "Alice",
                    "muted": false, "deafened": false, "serverMuted": false, "speaking": false,
                    "gameLanActive": true, "virtualIpv4": "10.144.12.5/24", "gameLanChannelId": "ch_1"
                },
                "members": []
            }
        }),
        json!({
            "rhb": 1, "type": "event", "event": "voice.stateChanged", "seq": 17,
            "data": {
                "inVoice": true, "channelId": "ch_1", "activeTransport": "sfu",
                "self": {
                    "userId": "u_1", "displayName": "Alice",
                    "muted": false, "deafened": false, "serverMuted": false, "speaking": false,
                    "gameLanActive": "true", "virtualIpv4": null, "gameLanChannelId": null
                },
                "members": []
            }
        }),
        json!({
            "rhb": 1, "type": "event", "event": "voice.stateChanged", "seq": 18,
            "data": {
                "inVoice": true, "channelId": "ch_1", "activeTransport": "sfu",
                "self": {
                    "userId": "u_1", "displayName": "Alice",
                    "muted": false, "deafened": false, "serverMuted": false, "speaking": false,
                    "gameLanActive": true, "virtualIpv4": "10.144.12.5", "gameLanChannelId": "bad channel!"
                },
                "members": []
            }
        }),
    ];
    for (i, case) in invalid_cases.iter().enumerate() {
        assert!(
            validate_bridge_message(case).is_err(),
            "invalid gamelan case {i} was unexpectedly accepted"
        );
    }
}

// ---------------------------------------------------------------------------
// 10. `voice.playClip` short-audio PCM16LE injection (desktop#19)
// ---------------------------------------------------------------------------

#[test]
fn voice_play_clip_permission_validation_and_cooldown() {
    let sample_mono = [0i16; 480]; // 10 ms @ 48 kHz mono
    let mono_bytes: Vec<u8> = sample_mono.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mono_b64 = BASE64_STD.encode(&mono_bytes);

    let sample_stereo = [1000i16, -1000i16, 2000i16, -2000i16]; // 2 stereo frames
    let stereo_bytes: Vec<u8> = sample_stereo.iter().flat_map(|s| s.to_le_bytes()).collect();
    let stereo_b64 = BASE64_STD.encode(&stereo_bytes);

    // Permission denied when `voice.state` is not granted.
    let mut no_perm = make_session(&["channel.read"], &[], Some("ch_100"));
    let url = format!("{}/ui/index.html", no_perm.expected_origin());
    handshake(&mut no_perm);
    let req_valid = json!({
        "rhb": 1, "type": "request", "id": "pc-np",
        "method": "voice.playClip",
        "params": {
            "pcm16Base64": mono_b64,
            "sampleRate": 48000,
            "channels": 1,
            "gain": 0.8,
            "clipId": "horn.v1_01-a"
        }
    })
    .to_string();
    match no_perm.handle_incoming(&url, &req_valid) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["error"]["code"], "PLUGIN_BRIDGE_PERMISSION_DENIED");
            assert_eq!(v["error"]["details"]["permission"], "voice.state");
        }
        other => panic!("expected PERMISSION_DENIED, got {other:?}"),
    }

    // Valid mono & stereo requests pass schema validation and emit BridgeAction::VoicePlayClip.
    let mut sess = make_session(&["voice.state"], &[], Some("ch_100"));
    let url = format!("{}/ui/index.html", sess.expected_origin());
    handshake(&mut sess);

    let t0 = Instant::now();
    // If host rejects (e.g. allow_plugin_audio_inject == false or !inVoice), cooldown does NOT start.
    match sess.handle_incoming_at(&url, &req_valid, t0) {
        BridgeIncomingOutcome::Execute {
            req_id,
            method,
            action:
                BridgeAction::VoicePlayClip {
                    pcm16_le,
                    channels,
                    gain,
                    clip_id,
                    duration_ms,
                },
            ..
        } => {
            assert_eq!(req_id, "pc-np");
            assert_eq!(method, BridgeMethod::VoicePlayClip);
            assert_eq!(pcm16_le, mono_bytes);
            assert_eq!(channels, 1);
            assert!((gain - 0.8).abs() < 1e-6);
            assert_eq!(clip_id.as_deref(), Some("horn.v1_01-a"));
            assert_eq!(duration_ms, 10);
        }
        other => panic!("expected VoicePlayClip execute, got {other:?}"),
    }
    let disabled_result = json!({ "accepted": false, "durationMs": 10 });
    validate_voice_play_clip_result(&disabled_result).unwrap();
    assert!(sess
        .complete_request_at("pc-np", Ok(disabled_result), t0)
        .is_some());

    // Immediately retrying after opt-in disabled rejection is allowed; stereo accepted.
    let req_stereo = json!({
        "rhb": 1, "type": "request", "id": "pc-st",
        "method": "voice.playClip",
        "params": {
            "pcm16Base64": stereo_b64,
            "sampleRate": 48000,
            "channels": 2
        }
    })
    .to_string();
    assert!(validate_bridge_message(&parse_bridge_json(req_stereo.as_bytes()).unwrap()).is_ok());
    let t1 = t0 + Duration::from_millis(50);
    match sess.handle_incoming_at(&url, &req_stereo, t1) {
        BridgeIncomingOutcome::Execute {
            action:
                BridgeAction::VoicePlayClip {
                    pcm16_le,
                    channels,
                    gain,
                    clip_id,
                    duration_ms,
                },
            ..
        } => {
            assert_eq!(pcm16_le, stereo_bytes);
            assert_eq!(channels, 2);
            assert!((gain - 1.0).abs() < 1e-6);
            assert_eq!(clip_id, None);
            assert_eq!(duration_ms, 1);
        }
        other => panic!("expected stereo VoicePlayClip execute, got {other:?}"),
    }
    let accepted_result = json!({
        "accepted": true,
        "durationMs": 1,
        "cooldownMs": PLAY_CLIP_COOLDOWN_MS,
    });
    validate_voice_play_clip_result(&accepted_result).unwrap();
    assert!(sess
        .complete_request_at("pc-st", Ok(accepted_result), t1)
        .is_some());

    // Cooldown enforced for 1500ms after accepted clip: returns ok:true, accepted:false, cooldownMs > 0.
    let t_cd = t1 + Duration::from_millis(500);
    let req_cd = json!({
        "rhb": 1, "type": "request", "id": "pc-cd",
        "method": "voice.playClip",
        "params": {
            "pcm16Base64": mono_b64,
            "sampleRate": 48000,
            "channels": 1
        }
    })
    .to_string();
    match sess.handle_incoming_at(&url, &req_cd, t_cd) {
        BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
            let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
            assert_eq!(v["ok"], true);
            validate_voice_play_clip_result(&v["result"]).unwrap();
            assert_eq!(v["result"]["accepted"], false);
            assert_eq!(v["result"]["durationMs"], 10);
            assert_eq!(v["result"]["cooldownMs"], 1000);
        }
        other => panic!("expected cooldown response, got {other:?}"),
    }

    // After 1500ms cooldown elapses, request executes again.
    let t_after = t1 + Duration::from_millis(PLAY_CLIP_COOLDOWN_MS);
    assert!(matches!(
        sess.handle_incoming_at(&url, &req_cd, t_after),
        BridgeIncomingOutcome::Execute {
            method: BridgeMethod::VoicePlayClip,
            ..
        }
    ));
    let _ = sess.complete_request_at("pc-cd", Ok(json!({ "accepted": false, "durationMs": 10 })), t_after);

    // Invalid params rejected with PLUGIN_BRIDGE_INVALID_PARAMS.
    let oversized_b64 = BASE64_STD.encode(vec![0u8; MAX_PLAY_CLIP_BYTES + 2]);
    let over_5s_mono_b64 = BASE64_STD.encode(vec![0u8; (240_000 + 1) * 2]);
    let misaligned_stereo_b64 = BASE64_STD.encode(vec![0u8; 6]); // not divisible by 4
    let unpadded_b64 = BASE64_STD.encode([1u8, 2u8]).trim_end_matches('=').to_string();

    let bad_params: Vec<(&str, Value)> = vec![
        ("bad-sr", json!({ "pcm16Base64": mono_b64, "sampleRate": 44100, "channels": 1 })),
        ("bad-ch", json!({ "pcm16Base64": mono_b64, "sampleRate": 48000, "channels": 3 })),
        ("gain-hi", json!({ "pcm16Base64": mono_b64, "sampleRate": 48000, "channels": 1, "gain": 1.5 })),
        ("gain-lo", json!({ "pcm16Base64": mono_b64, "sampleRate": 48000, "channels": 1, "gain": -0.1 })),
        ("extra", json!({ "pcm16Base64": mono_b64, "sampleRate": 48000, "channels": 1, "loop": true })),
        ("bad-clip-id", json!({ "pcm16Base64": mono_b64, "sampleRate": 48000, "channels": 1, "clipId": "bad id!" })),
        ("unpadded", json!({ "pcm16Base64": unpadded_b64, "sampleRate": 48000, "channels": 1 })),
        ("oversized", json!({ "pcm16Base64": oversized_b64, "sampleRate": 48000, "channels": 1 })),
        ("over-5s", json!({ "pcm16Base64": over_5s_mono_b64, "sampleRate": 48000, "channels": 1 })),
        ("misaligned", json!({ "pcm16Base64": misaligned_stereo_b64, "sampleRate": 48000, "channels": 2 })),
    ];
    let mut sess_bad = make_session(&["voice.state"], &[], Some("ch_100"));
    let url_bad = format!("{}/ui/index.html", sess_bad.expected_origin());
    handshake(&mut sess_bad);
    for (label, params) in bad_params {
        let req = json!({
            "rhb": 1, "type": "request", "id": format!("bad-{label}"),
            "method": "voice.playClip", "params": params
        })
        .to_string();
        match sess_bad.handle_incoming(&url_bad, &req) {
            BridgeIncomingOutcome::ImmediateResponses { responses, .. } => {
                let v = parse_bridge_json(responses[0].as_bytes()).unwrap();
                assert_eq!(
                    v["error"]["code"], "PLUGIN_BRIDGE_INVALID_PARAMS",
                    "case {label} returned unexpected error: {v}"
                );
            }
            other => panic!("case {label} should fail with INVALID_PARAMS, got {other:?}"),
        }
    }

    // Init script exposes frozen `voice.playClip` helper.
    let script = build_init_script("__rhb_recv_pc", &BridgeTheme::graphite_dark());
    assert!(script.contains("playClip: function(p)"));
}
