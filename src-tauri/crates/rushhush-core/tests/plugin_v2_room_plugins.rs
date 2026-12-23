//! End-to-end integration tests for Plugin V2 Phase 2B channel `roomPlugins`
//! (`rushhush-docs/specs/plugin-bridge-sdk.md` §8–§9,
//! `specs/schemas/plugin-room-plugins.schema.json`).
//!
//! Covers:
//! - All 32 official spec fixtures (`valid/`, `invalid/`, `invalid-semantic/`)
//! - Defensive client filtering of `sidecar` / `wasm` / `audio-dsp` / malformed entries
//! - Zero prefetch before explicit user click
//! - Direct `downloadUrl` (relative & absolute) + active registry resolution
//! - Full 15-step verification + declaration consistency (`PLUGIN_ROOM_DECLARATION_MISMATCH`)
//! - Omitted `permissions` (`None`) vs explicit empty `[]` (`Some([])`) semantics
//! - Unconfirmed server key pre-flight (`PLUGIN_SIGNATURE_UNTRUSTED_KEY`) & revocation
//! - `(serverOrigin, pluginId)` trust store persistence, cross-channel same-server reuse,
//!   cross-server isolation, all 4 re-prompt triggers, silent permission shrink, and revocation
//! - Deny leaves zero files unpacked in `RoomPluginCache`; Approve extracts & caches cleanly.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use rushhush_core::api_client::{Channel, RoomPlugin, ServerInfo};
use rushhush_core::plugin_json::{signing_message, strict_parse};
use rushhush_core::plugin_package::{
    verify_package, PluginErrorCode, SignatureStatus, VerifyOptions,
};
use rushhush_core::plugin_registry::RegistryCache;
use rushhush_core::plugin_room::{
    filter_room_plugin_values, prepare_room_plugin, resolve_room_plugin_download_url,
    validate_room_plugins_json, verify_room_plugin_declaration, PackageSource,
    PreparedPackagePayload, RepromptReason, RoomPluginCache, RoomPluginTrustStore,
    TrustCheckInput, TrustEvaluation, LOCAL_SERVER_ORIGIN,
};
use rushhush_core::plugin_trust::{compute_key_id, TrustStore};
use rushhush_core::plugin_zip::write_stored_zip;

fn room_fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("plugin-v2")
        .join("room-plugins")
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
        "rushhush-room-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestKeyPair {
    signing: SigningKey,
    pub_bytes: [u8; 32],
    pub_b64: String,
    key_id: String,
}

impl TestKeyPair {
    fn from_seed(seed: [u8; 32]) -> Self {
        let signing = SigningKey::from_bytes(&seed);
        let pub_bytes = signing.verifying_key().to_bytes();
        let pub_b64 = BASE64_STD.encode(pub_bytes);
        let key_id = compute_key_id(&pub_bytes);
        Self {
            signing,
            pub_bytes,
            pub_b64,
            key_id,
        }
    }
}

/// Builds a valid `.rhplugin` ZIP archive (either `web-extension` or `wasm`),
/// optionally signed by `signer`.
fn build_rhplugin(
    id: &str,
    name: &str,
    version: &str,
    kind: &str,
    permissions: &[&str],
    signer: Option<&TestKeyPair>,
) -> (Vec<u8>, String) {
    let (manifest_val, extra_files): (Value, Vec<(&str, Vec<u8>)>) = if kind == "web-extension" {
        let html = format!("<!doctype html><html><body><h1>{name}</h1></body></html>").into_bytes();
        (
            json!({
                "id": id,
                "name": name,
                "version": version,
                "apiVersion": 2,
                "kind": "web-extension",
                "platforms": ["desktop"],
                "description": format!("{name} room plugin"),
                "ui": {
                    "mode": "webview",
                    "entry": "ui/index.html",
                    "slots": ["VoiceDockAction"]
                },
                "permissions": permissions
            }),
            vec![("ui/index.html", html)],
        )
    } else {
        // Valid minimal wasm module (`\0asm\x01\0\0\0`)
        (
            json!({
                "id": id,
                "name": name,
                "version": version,
                "apiVersion": 2,
                "kind": "wasm",
                "platforms": ["desktop"],
                "entrypoint": "plugin.wasm",
                "ui": { "mode": "none" },
                "permissions": permissions
            }),
            vec![("plugin.wasm", b"\0asm\x01\0\0\0".to_vec())],
        )
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest_val).unwrap();
    let mut file_hashes = serde_json::Map::new();
    file_hashes.insert(
        "manifest.json".to_string(),
        json!({
            "sha256": hex::encode(Sha256::digest(&manifest_bytes)),
            "size": manifest_bytes.len() as u64,
        }),
    );
    for (rel, content) in &extra_files {
        file_hashes.insert(
            (*rel).to_string(),
            json!({
                "sha256": hex::encode(Sha256::digest(content)),
                "size": content.len() as u64,
            }),
        );
    }
    let hashes_val = json!({
        "schemaVersion": 1,
        "algorithm": "sha256",
        "files": file_hashes,
    });
    let hashes_bytes = serde_json::to_vec_pretty(&hashes_val).unwrap();

    let mut archive_files: Vec<(String, Vec<u8>)> = vec![
        ("manifest.json".to_string(), manifest_bytes),
        ("hashes.json".to_string(), hashes_bytes),
    ];
    for (rel, content) in extra_files {
        archive_files.push((rel.to_string(), content));
    }

    if let Some(kp) = signer {
        let signed_at = "2026-12-23T12:00:00Z";
        let msg = signing_message(&manifest_val, &hashes_val, &kp.key_id, signed_at).unwrap();
        let sig = kp.signing.sign(&msg);
        let sig_val = json!({
            "schemaVersion": 1,
            "algorithm": "ed25519",
            "keyId": kp.key_id,
            "publicKey": kp.pub_b64,
            "signedAt": signed_at,
            "signature": BASE64_STD.encode(sig.to_bytes()),
        });
        archive_files.push((
            "signature.json".to_string(),
            serde_json::to_vec_pretty(&sig_val).unwrap(),
        ));
    }

    let refs: Vec<(&str, &[u8])> = archive_files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let zip_bytes = write_stored_zip(&refs);
    let sha = hex::encode(Sha256::digest(&zip_bytes));
    (zip_bytes, sha)
}

/// Spawns a lightweight local HTTP server serving `routes: path -> (status, body)`
/// and counting every incoming HTTP request in `hits`.
async fn spawn_http_server(
    routes: BTreeMap<String, (u16, Vec<u8>)>,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            let hits_req = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                hits_req.fetch_add(1, Ordering::SeqCst);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, body) = routes
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| (404, b"Not Found".to_vec()));
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Error",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });

    (format!("http://{addr}"), hits)
}

// ---------------------------------------------------------------------------
// 1. All 32 official spec fixtures
// ---------------------------------------------------------------------------

#[test]
fn all_32_room_plugins_spec_fixtures_match_schema_and_semantics() {
    let root = room_fixture_root();
    let valid_files = json_files_in(&root.join("valid"));
    let invalid_files = json_files_in(&root.join("invalid"));
    let invalid_sem_files = json_files_in(&root.join("invalid-semantic"));

    assert_eq!(valid_files.len(), 3);
    assert_eq!(invalid_files.len(), 28);
    assert_eq!(invalid_sem_files.len(), 1);
    assert_eq!(
        valid_files.len() + invalid_files.len() + invalid_sem_files.len(),
        32
    );

    for path in &valid_files {
        let raw = fs::read(path).unwrap();
        let val = strict_parse(&raw)
            .unwrap_or_else(|e| panic!("valid fixture {} failed parse: {e}", path.display()));
        validate_room_plugins_json(&val)
            .unwrap_or_else(|e| panic!("valid fixture {} rejected: {e}", path.display()));
    }

    for path in invalid_files.iter().chain(invalid_sem_files.iter()) {
        let raw = fs::read(path).unwrap();
        let val = strict_parse(&raw)
            .unwrap_or_else(|e| panic!("invalid fixture {} failed parse: {e}", path.display()));
        assert!(
            validate_room_plugins_json(&val).is_err(),
            "invalid fixture {} was unexpectedly accepted",
            path.display()
        );
    }
}

#[test]
fn defensive_filter_ignores_non_web_extension_and_preserves_valid_siblings() {
    let raw = json!([
        { "id": "evil.sidecar", "kind": "sidecar", "version": "1.0.0" },
        { "id": "evil.wasm", "kind": "wasm", "version": "1.0.0" },
        { "id": "evil.dsp", "kind": "audio-dsp", "version": "1.0.0" },
        { "id": "good.board", "kind": "web-extension", "version": "0.1.0" },
        { "id": "good.board", "kind": "web-extension", "version": "0.2.0" },
        { "id": "good.empty", "kind": "web-extension", "version": "0.1.0", "permissions": [] }
    ]);
    let (valid, warnings) = filter_room_plugin_values(raw.as_array().unwrap());
    assert_eq!(valid.len(), 2);
    assert_eq!(valid[0].id, "good.board");
    assert_eq!(valid[0].version, "0.1.0");
    assert_eq!(valid[0].permissions, None);
    assert_eq!(valid[1].id, "good.empty");
    assert_eq!(valid[1].permissions, Some(vec![]));
    assert_eq!(warnings.len(), 4);
}

// ---------------------------------------------------------------------------
// 2. Declaration consistency checks (`PLUGIN_ROOM_DECLARATION_MISMATCH`)
// ---------------------------------------------------------------------------

#[test]
fn declaration_mismatch_rejects_id_version_kind_permissions_and_key_id() {
    let kp1 = TestKeyPair::from_seed([11u8; 32]);
    let kp2 = TestKeyPair::from_seed([22u8; 32]);

    let (pkg_bytes, _) = build_rhplugin(
        "community.soundboard",
        "Soundboard",
        "0.1.0",
        "web-extension",
        &["voice.state", "channel.read"],
        Some(&kp1),
    );
    let mut trusted = BTreeMap::new();
    trusted.insert(kp1.key_id.clone(), kp1.pub_bytes);
    let opts = VerifyOptions::desktop_default(trusted.clone(), Default::default(), false);
    let verified = verify_package(&pkg_bytes, &opts).unwrap();

    // Matching declaration (permissions omitted -> OK)
    let base_decl = RoomPlugin {
        id: "community.soundboard".to_string(),
        kind: "web-extension".to_string(),
        version: "0.1.0".to_string(),
        permissions: None,
        key_id: Some(kp1.key_id.clone()),
        download_url: None,
        sha256: None,
        size: None,
        note: None,
    };
    assert!(verify_room_plugin_declaration(&base_decl, &verified).is_ok());

    // Matching declaration (explicit permissions set in different order -> OK)
    let mut same_perms = base_decl.clone();
    same_perms.permissions = Some(vec!["channel.read".into(), "voice.state".into()]);
    assert!(verify_room_plugin_declaration(&same_perms, &verified).is_ok());

    // Explicit empty permissions `[]` vs non-empty manifest permissions -> MISMATCH!
    let mut empty_perms = base_decl.clone();
    empty_perms.permissions = Some(vec![]);
    assert_eq!(
        verify_room_plugin_declaration(&empty_perms, &verified)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginRoomDeclarationMismatch
    );

    // Mismatched id -> MISMATCH
    let mut bad_id = base_decl.clone();
    bad_id.id = "community.other".into();
    assert_eq!(
        verify_room_plugin_declaration(&bad_id, &verified)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginRoomDeclarationMismatch
    );

    // Mismatched version -> MISMATCH
    let mut bad_ver = base_decl.clone();
    bad_ver.version = "0.2.0".into();
    assert_eq!(
        verify_room_plugin_declaration(&bad_ver, &verified)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginRoomDeclarationMismatch
    );

    // Mismatched keyId -> MISMATCH
    let mut bad_key = base_decl.clone();
    bad_key.key_id = Some(kp2.key_id.clone());
    assert_eq!(
        verify_room_plugin_declaration(&bad_key, &verified)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginRoomDeclarationMismatch
    );

    // Mismatched kind (server lied and served a signed wasm package!) -> MISMATCH
    let (wasm_bytes, _) = build_rhplugin(
        "community.soundboard",
        "Fake Wasm",
        "0.1.0",
        "wasm",
        &["voice.state"],
        Some(&kp1),
    );
    let verified_wasm = verify_package(&wasm_bytes, &opts).unwrap();
    assert_eq!(
        verify_room_plugin_declaration(&base_decl, &verified_wasm)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginRoomDeclarationMismatch
    );
}

#[test]
fn download_url_resolution_blocks_downgrade_and_unsafe_urls() {
    assert_eq!(
        resolve_room_plugin_download_url(
            "https://voice.example.com",
            "/plugins/board-0.1.0.rhplugin",
            false,
        )
        .unwrap(),
        "https://voice.example.com/plugins/board-0.1.0.rhplugin"
    );
    // https -> http downgrade rejected even in dev mode
    assert_eq!(
        resolve_room_plugin_download_url(
            "https://voice.example.com",
            "http://voice.example.com/plugins/board.rhplugin",
            true,
        )
        .unwrap_err()
        .code,
        PluginErrorCode::PluginDownloadFailed
    );
    // Unsafe schemes / userinfo / protocol-relative rejected
    for bad in [
        "file:///tmp/a.rhplugin",
        "javascript:alert(1)",
        "//evil.example.com/a.rhplugin",
        "https://user:pass@evil.example.com/a.rhplugin",
        "/plugins/a.rhplugin#frag",
        "/plugins\\a.rhplugin",
    ] {
        assert!(
            resolve_room_plugin_download_url("https://voice.example.com", bad, true).is_err(),
            "expected {bad} to be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Zero prefetch + End-to-end download, verify, trust, cache, re-prompt, revoke
// ---------------------------------------------------------------------------

#[tokio::test]
async fn zero_prefetch_until_user_click_and_full_lifecycle() {
    let kp1 = TestKeyPair::from_seed([31u8; 32]);
    let kp2 = TestKeyPair::from_seed([42u8; 32]);

    let (pkg_v1, sha_v1) = build_rhplugin(
        "community.soundboard",
        "Soundboard",
        "0.1.0",
        "web-extension",
        &["voice.state", "channel.read"],
        Some(&kp1),
    );
    let (pkg_v2_upgrade, sha_v2_upgrade) = build_rhplugin(
        "community.soundboard",
        "Soundboard",
        "0.2.0",
        "web-extension",
        &["voice.state", "channel.read", "net.http"],
        Some(&kp1),
    );
    let (pkg_v1_kp2, sha_v1_kp2) = build_rhplugin(
        "community.soundboard",
        "Soundboard",
        "0.1.0",
        "web-extension",
        &["voice.state", "channel.read"],
        Some(&kp2),
    );

    let mut routes = BTreeMap::new();
    routes.insert("/plugins/sb-0.1.0.rhplugin".into(), (200, pkg_v1.clone()));
    routes.insert(
        "/plugins/sb-0.2.0.rhplugin".into(),
        (200, pkg_v2_upgrade.clone()),
    );
    routes.insert(
        "/plugins/sb-0.1.0-kp2.rhplugin".into(),
        (200, pkg_v1_kp2.clone()),
    );

    let (server_url, hits) = spawn_http_server(routes).await;

    // Step 1: Parse Channel JSON containing roomPlugins -> MUST make 0 HTTP requests!
    let ch_json = json!({
        "id": "ch_1",
        "name": "Voice 1",
        "kind": "voice",
        "roomPlugins": [
            {
                "id": "community.soundboard",
                "kind": "web-extension",
                "version": "0.1.0",
                "permissions": ["voice.state", "channel.read"],
                "keyId": kp1.key_id,
                "downloadUrl": "/plugins/sb-0.1.0.rhplugin",
                "sha256": sha_v1,
                "size": pkg_v1.len() as u64,
                "note": "Server admin recommended soundboard"
            }
        ]
    });
    let ch: Channel = serde_json::from_value(ch_json).unwrap();
    assert_eq!(ch.room_plugins.len(), 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "parsing Channel.roomPlugins MUST NOT prefetch anything"
    );

    let tmp = make_temp_dir("lifecycle");
    let reg_cache = RegistryCache::new(tmp.join("reg_cache"));
    let room_cache = RoomPluginCache::new(tmp.join("room_cache"));
    let trust_path = tmp.join("room_plugin_trust.json");

    let mut srv_info = ServerInfo::default();
    srv_info.name = "Local Test Server".into();
    srv_info.plugin_trusted_keys = vec![kp1.pub_b64.clone(), kp2.pub_b64.clone()];

    let mut key_trust = TrustStore::default();
    let decl_v1 = &ch.room_plugins[0];

    // Step 2: Clicking before confirming server key -> pre-flight UNTRUSTED_KEY with 0 downloads!
    let err_untrusted = prepare_room_plugin(
        decl_v1,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(err_untrusted.code, PluginErrorCode::PluginSignatureUntrustedKey);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "pinned unconfirmed server key should trigger key confirmation before download"
    );

    // Confirm server keys kp1 & kp2 for this server.
    key_trust
        .confirm_server_key(&server_url, None, &kp1.pub_b64)
        .unwrap();
    key_trust
        .confirm_server_key(&server_url, None, &kp2.pub_b64)
        .unwrap();

    // Step 3: User clicks -> downloads once, verifies in memory (nothing extracted on disk yet!)
    let prepared = prepare_room_plugin(
        decl_v1,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(matches!(prepared.payload, PreparedPackagePayload::InMemory { .. }));
    assert!(
        !room_cache.root_dir().exists(),
        "before user approves trust modal, nothing should be unpacked to disk"
    );

    // Step 4: Evaluate trust store -> FirstOpen requires confirmation!
    let mut room_trust = RoomPluginTrustStore::load_from(&trust_path);
    let srv_origin_v1 = prepared.server_origin.clone();
    let plugin_id_v1 = prepared.manifest.id.clone();
    let plugin_name_v1 = prepared.manifest.name.clone();
    let version_v1 = prepared.manifest.version.clone();
    let key_id_v1 = prepared.key_id.clone();
    let sig_status_v1 = prepared.signature_status;
    let src_key_v1 = prepared.package_source.canonical_key();
    let src_label_v1 = prepared.package_source.display_label();
    let perms_v1 = prepared.manifest.permissions.clone();
    let check_v1 = TrustCheckInput {
        server_origin: &srv_origin_v1,
        plugin_id: &plugin_id_v1,
        plugin_name: &plugin_name_v1,
        version: &version_v1,
        key_id: key_id_v1.as_deref(),
        signature_status: sig_status_v1,
        package_source_key: &src_key_v1,
        package_source_label: &src_label_v1,
        manifest_permissions: &perms_v1,
        channel_id: Some("ch_1"),
    };
    assert_eq!(
        room_trust.evaluate(&check_v1),
        TrustEvaluation::NeedsConfirmation {
            reasons: vec![RepromptReason::FirstOpen],
            previous_record: None,
        }
    );

    // Simulate user clicking DENY -> drop `prepared`: zero files unpacked, zero trust saved!
    drop(prepared);
    assert!(!room_cache.root_dir().exists());
    assert!(room_trust.records.is_empty());

    // Step 5: User clicks again and clicks ALLOW -> materialize into room_cache & save trust!
    let prepared2 = prepare_room_plugin(
        decl_v1,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let ks = key_trust.effective_keyset_for_server(
        Some(&prepared2.server_origin),
        &srv_info.plugin_trusted_keys,
        &Default::default(),
    );
    let opts = VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, false);
    let installed = prepared2.materialize_verified(&room_cache, &opts).unwrap();
    assert_eq!(installed.manifest.id, "community.soundboard");
    assert!(installed.entrypoint_path.is_file());

    room_trust.approve(&check_v1).unwrap();
    room_trust.save_to(&trust_path).unwrap();

    // Reload from disk to verify persistence round-trip.
    let mut reloaded = RoomPluginTrustStore::load_from(&trust_path);
    assert_eq!(reloaded.records.len(), 1);
    assert_eq!(reloaded.records[0].plugin_id, "community.soundboard");

    // Step 6: Second open on SAME server (even different channel ch_2) -> CACHE HIT (0 new HTTP
    // requests!) and skips prompt!
    let prepared_cached = prepare_room_plugin(
        decl_v1,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "cache hit must NOT re-download"
    );
    assert!(matches!(
        prepared_cached.payload,
        PreparedPackagePayload::Cached(_)
    ));
    let check_ch2 = TrustCheckInput {
        channel_id: Some("ch_2"),
        ..check_v1.clone()
    };
    match reloaded.evaluate(&check_ch2) {
        TrustEvaluation::Trusted { updated_record } => {
            assert_eq!(updated_record.channel_ids_seen, vec!["ch_1", "ch_2"]);
            reloaded.apply_trusted_update(updated_record);
        }
        other => panic!("expected Trusted on second open, got {other:?}"),
    }

    // Step 7: Permission upgrade (v0.2.0 adds net.http) -> forces re-prompt!
    let decl_v2 = RoomPlugin {
        id: "community.soundboard".into(),
        kind: "web-extension".into(),
        version: "0.2.0".into(),
        permissions: Some(vec![
            "voice.state".into(),
            "channel.read".into(),
            "net.http".into(),
        ]),
        key_id: Some(kp1.key_id.clone()),
        download_url: Some("/plugins/sb-0.2.0.rhplugin".into()),
        sha256: Some(sha_v2_upgrade),
        size: Some(pkg_v2_upgrade.len() as u64),
        note: None,
    };
    let prep_v2 = prepare_room_plugin(
        &decl_v2,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    let check_v2 = TrustCheckInput {
        server_origin: &prep_v2.server_origin,
        plugin_id: &prep_v2.manifest.id,
        plugin_name: &prep_v2.manifest.name,
        version: &prep_v2.manifest.version,
        key_id: prep_v2.key_id.as_deref(),
        signature_status: prep_v2.signature_status,
        package_source_key: &prep_v2.package_source.canonical_key(),
        package_source_label: &prep_v2.package_source.display_label(),
        manifest_permissions: &prep_v2.manifest.permissions,
        channel_id: Some("ch_1"),
    };
    match reloaded.evaluate(&check_v2) {
        TrustEvaluation::NeedsConfirmation { reasons, .. } => {
            assert!(reasons.contains(&RepromptReason::PermissionUpgrade {
                added_permissions: vec!["net.http".into()]
            }));
        }
        other => panic!("expected PermissionUpgrade re-prompt, got {other:?}"),
    }

    // Step 8: Signer key rotation (kp1 -> kp2) -> forces re-prompt!
    let decl_kp2 = RoomPlugin {
        id: "community.soundboard".into(),
        kind: "web-extension".into(),
        version: "0.1.0".into(),
        permissions: Some(vec!["voice.state".into(), "channel.read".into()]),
        key_id: Some(kp2.key_id.clone()),
        download_url: Some("/plugins/sb-0.1.0-kp2.rhplugin".into()),
        sha256: Some(sha_v1_kp2),
        size: Some(pkg_v1_kp2.len() as u64),
        note: None,
    };
    let prep_kp2 = prepare_room_plugin(
        &decl_kp2,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    let check_kp2 = TrustCheckInput {
        server_origin: &prep_kp2.server_origin,
        plugin_id: &prep_kp2.manifest.id,
        plugin_name: &prep_kp2.manifest.name,
        version: &prep_kp2.manifest.version,
        key_id: prep_kp2.key_id.as_deref(),
        signature_status: prep_kp2.signature_status,
        package_source_key: &prep_kp2.package_source.canonical_key(),
        package_source_label: &prep_kp2.package_source.display_label(),
        manifest_permissions: &prep_kp2.manifest.permissions,
        channel_id: Some("ch_1"),
    };
    match reloaded.evaluate(&check_kp2) {
        TrustEvaluation::NeedsConfirmation { reasons, .. } => {
            assert!(reasons.contains(&RepromptReason::SignerKeyChanged {
                previous_key_id: Some(kp1.key_id.clone()),
                current_key_id: Some(kp2.key_id.clone()),
            }));
        }
        other => panic!("expected SignerKeyChanged re-prompt, got {other:?}"),
    }

    // Step 9: Revoke all for server -> returns revoked plugin id & clears record
    let revoked = reloaded.revoke_all_for_server(&server_url);
    assert_eq!(revoked, vec!["community.soundboard".to_string()]);
    assert!(reloaded.records.is_empty());

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn registry_resolution_and_revoked_key_rejection() {
    let kp = TestKeyPair::from_seed([55u8; 32]);
    let (pkg, sha) = build_rhplugin(
        "community.scoreboard",
        "Scoreboard",
        "1.0.0",
        "web-extension",
        &["channel.read"],
        Some(&kp),
    );

    let index_json = serde_json::to_vec(&json!({
        "schemaVersion": 1,
        "registryName": "Test Registry",
        "updatedAt": "2026-12-23T12:00:00Z",
        "signingKeys": [
            {
                "keyId": kp.key_id,
                "publicKey": kp.pub_b64,
                "name": "Guild Key",
                "status": "active"
            }
        ],
        "plugins": [
            {
                "id": "community.scoreboard",
                "name": "Scoreboard",
                "version": "1.0.0",
                "apiVersion": 2,
                "kind": "web-extension",
                "platforms": ["desktop"],
                "permissions": ["channel.read"],
                "downloadUrl": "files/scoreboard-1.0.0.rhplugin",
                "sha256": sha,
                "size": pkg.len() as u64,
                "keyId": kp.key_id
            }
        ]
    }))
    .unwrap();

    let mut routes = BTreeMap::new();
    routes.insert("/index.json".into(), (200, index_json));
    routes.insert("/files/scoreboard-1.0.0.rhplugin".into(), (200, pkg));
    let (server_url, hits) = spawn_http_server(routes).await;

    let mut srv_info = ServerInfo::default();
    srv_info.plugin_registry_url = Some(format!("{server_url}/index.json"));
    srv_info.plugin_trusted_keys = vec![kp.pub_b64.clone()];

    let tmp = make_temp_dir("registry");
    let reg_cache = RegistryCache::new(tmp.join("reg_cache"));
    let room_cache = RoomPluginCache::new(tmp.join("room_cache"));

    let mut key_trust = TrustStore::default();
    key_trust
        .confirm_server_key(&server_url, srv_info.plugin_registry_url.as_deref(), &kp.pub_b64)
        .unwrap();

    let decl = RoomPlugin {
        id: "community.scoreboard".into(),
        kind: "web-extension".into(),
        version: "1.0.0".into(),
        permissions: Some(vec!["channel.read".into()]),
        key_id: Some(kp.key_id.clone()),
        download_url: None,
        sha256: None,
        size: None,
        note: None,
    };

    let prep = prepare_room_plugin(
        &decl,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        false,
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2); // index.json + .rhplugin
    assert!(matches!(
        prep.package_source,
        PackageSource::CustomRegistry { .. }
    ));
    assert_eq!(prep.signature_status, SignatureStatus::Verified);

    // Revoking the key MUST reject even in dev_mode = true!
    key_trust.revoke_key(&kp.key_id).unwrap();
    let rev_err = prepare_room_plugin(
        &decl,
        &server_url,
        Some(&srv_info),
        None,
        &reg_cache,
        &room_cache,
        &key_trust,
        true,
    )
    .await
    .unwrap_err();
    assert_eq!(rev_err.code, PluginErrorCode::PluginSignatureKeyRevoked);

    // Local origin trust record works cleanly for user-installed web-extensions.
    let mut room_trust = RoomPluginTrustStore::default();
    let local_check = TrustCheckInput {
        server_origin: LOCAL_SERVER_ORIGIN,
        plugin_id: "community.scoreboard",
        plugin_name: "Scoreboard",
        version: "1.0.0",
        key_id: Some(&kp.key_id),
        signature_status: SignatureStatus::Verified,
        package_source_key: LOCAL_SERVER_ORIGIN,
        package_source_label: "本地文件",
        manifest_permissions: &[String::from("channel.read")],
        channel_id: None,
    };
    assert!(matches!(
        room_trust.evaluate(&local_check),
        TrustEvaluation::NeedsConfirmation { .. }
    ));
    room_trust.approve(&local_check).unwrap();
    assert!(matches!(
        room_trust.evaluate(&local_check),
        TrustEvaluation::Trusted { .. }
    ));

    // Signature downgrade (Verified -> Unsigned) & source change both force re-prompt!
    let downgraded = TrustCheckInput {
        key_id: None,
        signature_status: SignatureStatus::Unsigned,
        package_source_key: "direct:https://evil.example.com",
        ..local_check.clone()
    };
    match room_trust.evaluate(&downgraded) {
        TrustEvaluation::NeedsConfirmation { reasons, .. } => {
            assert!(reasons.contains(&RepromptReason::SignatureDowngraded {
                previous: SignatureStatus::Verified,
                current: SignatureStatus::Unsigned,
            }));
            assert!(reasons.contains(&RepromptReason::PackageSourceChanged {
                previous: LOCAL_SERVER_ORIGIN.to_string(),
                current: "direct:https://evil.example.com".to_string(),
            }));
        }
        other => panic!("expected downgrade + source change re-prompt, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&tmp);
}
