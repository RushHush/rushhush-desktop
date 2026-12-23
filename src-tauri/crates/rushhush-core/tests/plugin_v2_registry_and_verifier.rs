//! End-to-end tests for Plugin V2 package verification, schema validation,
//! Ed25519 signatures, registry URL rules, isolated caching, redirects, and
//! atomic install / load-time re-verification.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use rushhush_core::api_client::ServerInfo;
use rushhush_core::plugin_json::{signing_message, strict_parse};
use rushhush_core::plugin_manifest::{load_plugin_descriptor, PluginSource};
use rushhush_core::plugin_package::{
    normalize_manifest_value, validate_and_normalize_manifest_v1, validate_and_parse_hashes,
    validate_and_parse_manifest_v2, validate_and_parse_signature, verify_package, IndexEntryCheck,
    PluginErrorCode, PluginPackageManager, SignatureStatus, VerifyOptions,
};
use rushhush_core::plugin_registry::{
    download_plugin_package, fetch_registry_index, parse_and_validate_index, resolve_registry,
    RegistryCache, DEFAULT_OFFICIAL_REGISTRY_URL,
};
use rushhush_core::plugin_trust::{
    official_trusted_keys, parse_public_key_b64, TrustStore, SPEC_TEST_KEY_ID,
};
use rushhush_core::plugin_zip::{write_stored_zip, write_zip_with_attrs};

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join("plugin-v2")
}

fn load_test_key() -> ([u8; 32], String, String) {
    let raw = fs::read(fixture_root().join("test-key.json")).expect("read test-key.json");
    let v = strict_parse(&raw).expect("parse test-key.json");
    let pk_b64 = v["publicKey"].as_str().unwrap().to_string();
    let kid = v["keyId"].as_str().unwrap().to_string();
    let (bytes, derived) = parse_public_key_b64(&pk_b64).unwrap();
    assert_eq!(derived, kid);
    assert_eq!(kid, SPEC_TEST_KEY_ID);
    (bytes, pk_b64, kid)
}

fn load_signed_package_files() -> BTreeMap<String, Vec<u8>> {
    let dir = fixture_root().join("signed-package");
    let mut map = BTreeMap::new();
    for name in ["manifest.json", "hashes.json", "signature.json", "plugin.wasm"] {
        map.insert(
            name.to_string(),
            fs::read(dir.join(name)).expect("read signed-package member"),
        );
    }
    map
}

fn build_package_from_map(
    extra: &[(&str, &[u8])],
    drop: &[&str],
) -> Vec<u8> {
    let mut files = load_signed_package_files();
    for (k, v) in extra {
        files.insert((*k).to_string(), v.to_vec());
    }
    for d in drop {
        files.remove(*d);
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    write_stored_zip(&refs)
}

fn json_files_in(dir: &Path) -> Vec<PathBuf> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
}

#[test]
fn all_82_spec_fixtures_match_schema_and_semantic_rules() {
    let root = fixture_root();
    let mut checked = 0usize;

    let check_group = |folder: &str,
                       validator: &dyn Fn(&Value) -> Result<(), String>,
                       checked: &mut usize| {
        for path in json_files_in(&root.join(folder).join("valid")) {
            let raw = fs::read(&path).unwrap();
            let val = strict_parse(&raw)
                .unwrap_or_else(|e| panic!("valid fixture {} failed strict_parse: {e}", path.display()));
            validator(&val)
                .unwrap_or_else(|e| panic!("valid fixture {} rejected: {e}", path.display()));
            *checked += 1;
        }
        for path in json_files_in(&root.join(folder).join("invalid")) {
            let raw = fs::read(&path).unwrap();
            let res = strict_parse(&raw).and_then(|val| validator(&val));
            assert!(
                res.is_err(),
                "invalid fixture {} was unexpectedly accepted",
                path.display()
            );
            *checked += 1;
        }
    };

    check_group(
        "manifest-v2",
        &|v| validate_and_parse_manifest_v2(v).map(|_| ()),
        &mut checked,
    );
    check_group(
        "manifest-v1",
        &|v| validate_and_normalize_manifest_v1(v).map(|_| ()),
        &mut checked,
    );
    check_group(
        "hashes",
        &|v| validate_and_parse_hashes(v).map(|_| ()),
        &mut checked,
    );
    check_group(
        "signature",
        &|v| validate_and_parse_signature(v).map(|_| ()),
        &mut checked,
    );

    // registry-index: valid, invalid, invalid-semantic
    for path in json_files_in(&root.join("registry-index").join("valid")) {
        let raw = fs::read(&path).unwrap();
        parse_and_validate_index(&raw)
            .unwrap_or_else(|e| panic!("valid index {} rejected: {e}", path.display()));
        checked += 1;
    }
    for kind in ["invalid", "invalid-semantic"] {
        for path in json_files_in(&root.join("registry-index").join(kind)) {
            let raw = fs::read(&path).unwrap();
            let res = parse_and_validate_index(&raw);
            assert!(
                res.is_err(),
                "index fixture {} ({kind}) was unexpectedly accepted",
                path.display()
            );
            if path.file_name().and_then(|s| s.to_str()) == Some("schema-version-2.json") {
                assert_eq!(
                    res.unwrap_err().code,
                    PluginErrorCode::PluginRegistrySchemaUnsupported
                );
            } else {
                assert_eq!(
                    res.unwrap_err().code,
                    PluginErrorCode::PluginRegistryIndexInvalid,
                    "fixture {} returned wrong error code",
                    path.display()
                );
            }
            checked += 1;
        }
    }

    assert!(checked >= 82, "expected >= 82 fixtures checked, got {checked}");
}

#[test]
fn signed_package_matches_signing_input_and_test_key_never_official() {
    let (pub_bytes, _pk_b64, kid) = load_test_key();
    assert!(!official_trusted_keys().contains_key(&kid));

    let pkg_dir = fixture_root().join("signed-package");
    let manifest = strict_parse(&fs::read(pkg_dir.join("manifest.json")).unwrap()).unwrap();
    let hashes = strict_parse(&fs::read(pkg_dir.join("hashes.json")).unwrap()).unwrap();
    let sig = strict_parse(&fs::read(pkg_dir.join("signature.json")).unwrap()).unwrap();

    let msg = signing_message(
        &manifest,
        &hashes,
        sig["keyId"].as_str().unwrap(),
        sig["signedAt"].as_str().unwrap(),
    )
    .unwrap();
    let expected_input = fs::read(pkg_dir.join("signing-input.json")).unwrap();
    let mut got_input = msg[b"RushHush-Plugin-Signature-v1\n".len()..].to_vec();
    got_input.push(b'\n');
    assert_eq!(got_input, expected_input);

    // Deterministic ZIP matches official-sample.json sha256 and size!
    let pkg = build_package_from_map(&[], &[]);
    let idx = parse_and_validate_index(
        &fs::read(fixture_root().join("registry-index/valid/official-sample.json")).unwrap(),
    )
    .unwrap();
    let bot = idx
        .plugins
        .iter()
        .find(|p| p.id == "community.room-bot")
        .unwrap();
    assert_eq!(pkg.len() as u64, bot.size);
    assert_eq!(hex::encode(Sha256::digest(&pkg)), bot.sha256);

    // Verifies cleanly with test key
    let mut trusted = BTreeMap::new();
    trusted.insert(kid.clone(), pub_bytes);
    let opts = VerifyOptions {
        host: "desktop".into(),
        host_version: "0.2.0".into(),
        target: None,
        trusted_keys: trusted,
        revoked_keys: BTreeSet::new(),
        dev_mode: false,
        index_entry: Some(bot.to_index_check()),
    };
    let verified = verify_package(&pkg, &opts).unwrap();
    assert_eq!(verified.signature_status, SignatureStatus::Verified);
    assert_eq!(verified.key_id.as_deref(), Some(kid.as_str()));
    assert_eq!(verified.manifest.id, "community.room-bot");
}

#[test]
fn v1_to_v2_normalization_matches_spec() {
    let raw = fs::read(fixture_root().join("manifest-v1/valid/rushhush.easytier.json")).unwrap();
    let v1 = strict_parse(&raw).unwrap();
    let norm_val = normalize_manifest_value(&v1);
    let parsed = validate_and_parse_manifest_v2(&norm_val).unwrap();
    assert_eq!(parsed.id, "rushhush.easytier");
    assert_eq!(parsed.api_version, 2);
    assert_eq!(parsed.platforms, vec![rushhush_core::plugin_package::PluginPlatform::Desktop]);
    assert!(norm_val.get("x-legacy-sha256").is_some());

    let minimal = json!({
        "id": "legacy.tool",
        "name": "L",
        "version": "1.0",
        "apiVersion": 1,
        "entrypoints": { "linux-x86_64": "t" }
    });
    let nm = validate_and_normalize_manifest_v1(&minimal).unwrap();
    assert_eq!(nm.ui.mode, rushhush_core::plugin_package::PluginUiMode::None);
    assert_eq!(nm.kind, rushhush_core::plugin_package::PluginKind::Sidecar);
}

#[test]
fn verifier_vectors_return_exact_normative_error_codes() {
    let (pub_bytes, _pk_b64, kid) = load_test_key();
    let good = build_package_from_map(&[], &[]);
    let idx = parse_and_validate_index(
        &fs::read(fixture_root().join("registry-index/valid/official-sample.json")).unwrap(),
    )
    .unwrap();
    let entry: IndexEntryCheck = idx
        .plugins
        .iter()
        .find(|p| p.id == "community.room-bot")
        .unwrap()
        .to_index_check();

    let base_opts = || {
        let mut trusted = BTreeMap::new();
        trusted.insert(kid.clone(), pub_bytes);
        VerifyOptions {
            host: "desktop".into(),
            host_version: "0.2.0".into(),
            target: None,
            trusted_keys: trusted,
            revoked_keys: BTreeSet::new(),
            dev_mode: false,
            index_entry: None,
        }
    };

    let expect_err = |label: &str, data: &[u8], opts: VerifyOptions, want: PluginErrorCode| {
        let err = verify_package(data, &opts)
            .expect_err(&format!("vector [{label}] should fail with {want}"));
        assert_eq!(
            err.code, want,
            "vector [{label}] got {} ({}), want {want}",
            err.code, err.detail
        );
    };

    // Valid cases
    assert_eq!(
        verify_package(&good, &base_opts()).unwrap().signature_status,
        SignatureStatus::Verified
    );
    let mut with_idx = base_opts();
    with_idx.index_entry = Some(entry.clone());
    assert!(verify_package(&good, &with_idx).is_ok());
    let mut server_opts = base_opts();
    server_opts.host = "server".into();
    assert!(verify_package(&good, &server_opts).is_ok());

    // Tampered payload
    expect_err(
        "tampered-payload",
        &build_package_from_map(&[("plugin.wasm", b"\x00asm\x01\x00\x00\x00\x00")], &[]),
        base_opts(),
        PluginErrorCode::PluginHashMismatch,
    );
    // Extra & missing files
    expect_err(
        "extra-file",
        &build_package_from_map(&[("evil.bin", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginFileSetMismatch,
    );
    expect_err(
        "missing-file",
        &build_package_from_map(&[], &["plugin.wasm"]),
        base_opts(),
        PluginErrorCode::PluginFileSetMismatch,
    );
    // Tampered manifest
    let raw_manifest = fs::read(fixture_root().join("signed-package/manifest.json")).unwrap();
    let tampered_manifest = String::from_utf8(raw_manifest.clone())
        .unwrap()
        .replacen("\"0.1.0\"", "\"9.9.9\"", 1)
        .into_bytes();
    expect_err(
        "tampered-manifest",
        &build_package_from_map(&[("manifest.json", &tampered_manifest)], &[]),
        base_opts(),
        PluginErrorCode::PluginSignatureInvalid,
    );

    // Unsigned: rejected normally, allowed in dev mode with Unsigned status
    let unsigned_pkg = build_package_from_map(&[], &["signature.json"]);
    expect_err(
        "unsigned",
        &unsigned_pkg,
        base_opts(),
        PluginErrorCode::PluginSignatureMissing,
    );
    let mut dev_opts = base_opts();
    dev_opts.dev_mode = true;
    assert_eq!(
        verify_package(&unsigned_pkg, &dev_opts)
            .unwrap()
            .signature_status,
        SignatureStatus::Unsigned
    );

    // Untrusted key: rejected normally, allowed in dev mode with Untrusted status
    let mut untrusted_opts = base_opts();
    untrusted_opts.trusted_keys.clear();
    expect_err(
        "untrusted-key",
        &good,
        untrusted_opts.clone(),
        PluginErrorCode::PluginSignatureUntrustedKey,
    );
    untrusted_opts.dev_mode = true;
    assert_eq!(
        verify_package(&good, &untrusted_opts)
            .unwrap()
            .signature_status,
        SignatureStatus::Untrusted
    );

    // Revoked key: ALWAYS rejected, even in dev mode!
    let mut revoked_opts = base_opts();
    revoked_opts.revoked_keys.insert(kid.clone());
    expect_err(
        "revoked-key",
        &good,
        revoked_opts.clone(),
        PluginErrorCode::PluginSignatureKeyRevoked,
    );
    revoked_opts.dev_mode = true;
    expect_err(
        "revoked-key-dev",
        &good,
        revoked_opts,
        PluginErrorCode::PluginSignatureKeyRevoked,
    );

    // Malleable signature (S + L): rejected by verify_strict!
    // Ed25519 group order L = 2^252 + 27742317777372353535851937790883648493
    let l_le: [u8; 32] = [
        0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde,
        0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x10,
    ];
    let mut sig_val = strict_parse(
        &fs::read(fixture_root().join("signed-package/signature.json")).unwrap(),
    )
    .unwrap();
    let mut raw_sig = BASE64_STD
        .decode(sig_val["signature"].as_str().unwrap())
        .unwrap();
    let mut carry = 0u16;
    for i in 0..32 {
        let sum = raw_sig[32 + i] as u16 + l_le[i] as u16 + carry;
        raw_sig[32 + i] = (sum & 0xff) as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0, "S + L should fit in 32 bytes for fixture signature");
    sig_val["signature"] = Value::String(BASE64_STD.encode(&raw_sig));
    let mall_bytes = serde_json::to_vec(&sig_val).unwrap();
    expect_err(
        "malleable-signature",
        &build_package_from_map(&[("signature.json", &mall_bytes)], &[]),
        base_opts(),
        PluginErrorCode::PluginSignatureInvalid,
    );

    // keyId mismatch
    let mut mismatch_sig = strict_parse(
        &fs::read(fixture_root().join("signed-package/signature.json")).unwrap(),
    )
    .unwrap();
    mismatch_sig["keyId"] = Value::String(format!("sha256:{}", "0".repeat(64)));
    let mismatch_bytes = serde_json::to_vec(&mismatch_sig).unwrap();
    expect_err(
        "keyid-mismatch",
        &build_package_from_map(&[("signature.json", &mismatch_bytes)], &[]),
        base_opts(),
        PluginErrorCode::PluginSignatureInvalid,
    );

    // Unsafe paths: zip-slip, absolute, backslash, drive letter, case collision, symlink
    expect_err(
        "zip-slip",
        &build_package_from_map(&[("../evil.txt", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );
    expect_err(
        "absolute-path",
        &build_package_from_map(&[("/etc/passwd", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );
    expect_err(
        "backslash-path",
        &build_package_from_map(&[("a\\b.txt", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );
    expect_err(
        "drive-letter",
        &build_package_from_map(&[("C:evil.txt", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );
    expect_err(
        "case-collision",
        &build_package_from_map(&[("Plugin.wasm", b"x")], &[]),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );
    let mut files_with_link: Vec<(Vec<u8>, Vec<u8>, u32, u16)> = load_signed_package_files()
        .into_iter()
        .map(|(k, v)| (k.into_bytes(), v, 0o100644u32 << 16, 0u16))
        .collect();
    files_with_link.push((b"link".to_vec(), b"/etc/passwd".to_vec(), 0o120777u32 << 16, 0u16));
    expect_err(
        "symlink-entry",
        &write_zip_with_attrs(&files_with_link),
        base_opts(),
        PluginErrorCode::PluginPackageUnsafePath,
    );

    // Compression bomb (> 100:1 ratio on >= 1 MiB)
    let mut bomb_files: Vec<(Vec<u8>, Vec<u8>, u32, u16)> = load_signed_package_files()
        .into_iter()
        .map(|(k, v)| (k.into_bytes(), v, 0o100644u32 << 16, 0u16))
        .collect();
    bomb_files.push((b"bomb.bin".to_vec(), vec![0u8; 2 * 1024 * 1024], 0o100644u32 << 16, 8u16));
    expect_err(
        "zip-bomb-ratio",
        &write_zip_with_attrs(&bomb_files),
        base_opts(),
        PluginErrorCode::PluginPackageTooLarge,
    );

    // Lying ZIP central-directory uncompressed_size (forged smaller than real stream)
    let mut lying_zip = build_package_from_map(&[], &[]);
    // Patch plugin.wasm's CDH uncompressed_size (offset 24 from PK\x01\x02) from 8 down to 4
    let mut off = 0usize;
    while let Some(pos) = lying_zip[off..].windows(4).position(|w| w == b"PK\x01\x02") {
        let cd = off + pos;
        let name_len = u16::from_le_bytes([lying_zip[cd + 28], lying_zip[cd + 29]]) as usize;
        let name = &lying_zip[cd + 46..cd + 46 + name_len];
        if name == b"plugin.wasm" {
            lying_zip[cd + 24..cd + 28].copy_from_slice(&4u32.to_le_bytes());
            break;
        }
        off = cd + 4;
    }
    expect_err(
        "lying-cd-uncompressed-size",
        &lying_zip,
        base_opts(),
        PluginErrorCode::PluginPackageInvalid,
    );

    // Invalid ZIP, encrypted entry, unsupported compression & missing required files
    expect_err("not-a-zip", b"PK nope", base_opts(), PluginErrorCode::PluginPackageInvalid);
    let mut enc_zip = build_package_from_map(&[], &[]);
    // Set bit 0 (encrypted) in first central directory header flags (offset 8 from PK\x01\x02)
    if let Some(pos) = enc_zip.windows(4).position(|w| w == b"PK\x01\x02") {
        enc_zip[pos + 8] |= 0x01;
    }
    expect_err("encrypted-entry", &enc_zip, base_opts(), PluginErrorCode::PluginPackageInvalid);
    let mut bad_method_files: Vec<(Vec<u8>, Vec<u8>, u32, u16)> = load_signed_package_files()
        .into_iter()
        .map(|(k, v)| (k.into_bytes(), v, 0o100644u32 << 16, 0u16))
        .collect();
    bad_method_files[0].3 = 9; // Deflate64 (unsupported)
    expect_err(
        "unsupported-compression",
        &write_zip_with_attrs(&bad_method_files),
        base_opts(),
        PluginErrorCode::PluginPackageInvalid,
    );
    expect_err(
        "no-manifest",
        &build_package_from_map(&[], &["manifest.json"]),
        base_opts(),
        PluginErrorCode::PluginPackageInvalid,
    );
    expect_err(
        "no-hashes",
        &build_package_from_map(&[], &["hashes.json"]),
        base_opts(),
        PluginErrorCode::PluginPackageInvalid,
    );

    // Host platform & version checks
    let mut web_opts = base_opts();
    web_opts.host = "web".into();
    expect_err(
        "web-host",
        &good,
        web_opts,
        PluginErrorCode::PluginPlatformUnsupported,
    );
    let mut old_opts = base_opts();
    old_opts.host_version = "0.1.9".into();
    expect_err(
        "host-too-old",
        &good,
        old_opts,
        PluginErrorCode::PluginVersionIncompatible,
    );

    // Index cross-checks
    let mut bad_sha_opts = base_opts();
    let mut bad_sha = entry.clone();
    bad_sha.sha256 = "0".repeat(64);
    bad_sha_opts.index_entry = Some(bad_sha);
    expect_err(
        "index-sha-mismatch",
        &good,
        bad_sha_opts,
        PluginErrorCode::PluginHashMismatch,
    );

    let mut bad_id_opts = base_opts();
    let mut bad_id = entry.clone();
    bad_id.id = "community.other".into();
    bad_id_opts.index_entry = Some(bad_id);
    expect_err(
        "index-id-mismatch",
        &good,
        bad_id_opts,
        PluginErrorCode::PluginIndexMismatch,
    );

    let mut bad_perm_opts = base_opts();
    let mut bad_perm = entry.clone();
    bad_perm.permissions = Some(vec!["net.http".into()]);
    bad_perm_opts.index_entry = Some(bad_perm);
    expect_err(
        "index-perm-mismatch",
        &good,
        bad_perm_opts,
        PluginErrorCode::PluginIndexMismatch,
    );

    // Float in manifest vs unsupported apiVersion
    let v2f = String::from_utf8(raw_manifest.clone())
        .unwrap()
        .replacen("\"apiVersion\": 2", "\"apiVersion\": 2.0", 1)
        .into_bytes();
    let v3 = String::from_utf8(raw_manifest)
        .unwrap()
        .replacen("\"apiVersion\": 2", "\"apiVersion\": 3", 1)
        .into_bytes();
    expect_err(
        "float-in-manifest",
        &build_package_from_map(&[("manifest.json", &v2f)], &[]),
        base_opts(),
        PluginErrorCode::PluginManifestInvalid,
    );
    expect_err(
        "api-version-3",
        &build_package_from_map(&[("manifest.json", &v3)], &[]),
        base_opts(),
        PluginErrorCode::PluginApiVersionUnsupported,
    );
}

#[test]
fn install_reverify_tamper_uninstall_and_v1_coexistence() {
    let (pub_bytes, _pk_b64, kid) = load_test_key();
    let good = build_package_from_map(&[], &[]);
    let unsigned = build_package_from_map(&[], &["signature.json"]);

    let temp_root = std::env::temp_dir().join(format!(
        "rushhush-pkg-mgr-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temp_root);
    let mgr = PluginPackageManager::new(temp_root.clone());

    // Place a legacy V1 directory plugin alongside V2 plugins
    let v1_dir = temp_root.join("rushhush.easytier");
    fs::create_dir_all(&v1_dir).unwrap();
    fs::write(
        v1_dir.join("manifest.json"),
        fs::read(fixture_root().join("manifest-v1/valid/rushhush.easytier.json")).unwrap(),
    )
    .unwrap();

    // Install verified signed V2 package
    let mut trusted = BTreeMap::new();
    trusted.insert(kid.clone(), pub_bytes);
    let opts = VerifyOptions {
        host: "desktop".into(),
        host_version: "0.2.0".into(),
        target: None,
        trusted_keys: trusted.clone(),
        revoked_keys: BTreeSet::new(),
        dev_mode: false,
        index_entry: None,
    };
    let rec = mgr
        .verify_and_install(&good, &opts, Some(DEFAULT_OFFICIAL_REGISTRY_URL), None, false)
        .unwrap();
    assert_eq!(rec.id, "community.room-bot");
    assert_eq!(rec.version, "0.1.0");
    assert_eq!(rec.signature_status, SignatureStatus::Verified);
    assert!(rec.package_dir.join("plugin.wasm").is_file());

    // Load-time re-verification succeeds and returns entrypoint path
    let loaded = mgr.load_verified_package("community.room-bot", &opts).unwrap();
    assert_eq!(loaded.entrypoint_path, rec.package_dir.join("plugin.wasm"));
    assert_eq!(loaded.signature_status, SignatureStatus::Verified);

    // V1 directory plugin is completely untouched and still loads via V1 API!
    let v1_desc = load_plugin_descriptor(&v1_dir, PluginSource::UserDir).unwrap();
    assert_eq!(v1_desc.manifest.id, "rushhush.easytier");
    // V2 uninstall refuses to delete V1 directory without current.json
    assert_eq!(mgr.uninstall("rushhush.easytier").unwrap(), false);
    assert!(v1_dir.join("manifest.json").is_file());

    // Revoking the signing key immediately blocks load-time re-verification
    let mut rev_opts = opts.clone();
    rev_opts.revoked_keys.insert(kid.clone());
    assert_eq!(
        mgr.load_verified_package("community.room-bot", &rev_opts)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginSignatureKeyRevoked
    );

    // Extra unhashed file smuggled into installed package dir is caught at load time
    let evil_extra = rec.package_dir.join("smuggled.js");
    fs::write(&evil_extra, b"alert(1)").unwrap();
    assert_eq!(
        mgr.load_verified_package("community.room-bot", &opts)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginFileSetMismatch
    );
    fs::remove_file(&evil_extra).unwrap();

    // On-disk tampering is caught at load time
    fs::write(rec.package_dir.join("plugin.wasm"), b"tampered").unwrap();
    assert_eq!(
        mgr.load_verified_package("community.room-bot", &opts)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginHashMismatch
    );

    // Uninstall removes V2 package
    assert_eq!(mgr.uninstall("community.room-bot").unwrap(), true);
    assert!(mgr.get_installed("community.room-bot").is_none());

    // Install unsigned in dev mode -> loads in dev mode, blocked when dev mode turned off!
    let mut dev_opts = opts.clone();
    dev_opts.dev_mode = true;
    let rec_u = mgr
        .verify_and_install(&unsigned, &dev_opts, None, None, true)
        .unwrap();
    assert_eq!(rec_u.signature_status, SignatureStatus::Unsigned);
    assert!(mgr.load_verified_package("community.room-bot", &dev_opts).is_ok());
    assert_eq!(
        mgr.load_verified_package("community.room-bot", &opts)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginSignatureMissing
    );

    let _ = fs::remove_dir_all(&temp_root);
}

async fn spawn_http_server(
    routes: BTreeMap<String, (u16, Vec<(String, String)>, Vec<u8>)>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, headers, body) = routes
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| (404, vec![], b"not found".to_vec()));
                let mut resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[tokio::test]
async fn registry_fetch_cache_isolation_redirects_and_e2e_install() {
    let (_pub_bytes, pk_b64, kid) = load_test_key();
    let good_pkg = build_package_from_map(&[], &[]);
    let pkg_sha = hex::encode(Sha256::digest(&good_pkg));

    let make_index = |name: &str, updated_at: &str, dl: &str| -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "registryName": name,
            "updatedAt": updated_at,
            "plugins": [{
                "id": "community.room-bot",
                "name": "Room Bot",
                "version": "0.1.0",
                "apiVersion": 2,
                "kind": "wasm",
                "platforms": ["server", "desktop"],
                "permissions": ["message.read", "message.send", "storage.kv", "ui.slots"],
                "downloadUrl": dl,
                "sha256": pkg_sha,
                "size": good_pkg.len(),
                "keyId": kid,
                "minDesktopVersion": "0.2.0"
            }]
        }))
        .unwrap()
    };

    let mut routes_a = BTreeMap::new();
    routes_a.insert(
        "/index.json".into(),
        (
            200,
            vec![("Content-Type".into(), "application/json".into())],
            make_index("Server A Registry", "2026-12-23T12:00:00Z", "pkg/bot.rhplugin"),
        ),
    );
    routes_a.insert(
        "/pkg/bot.rhplugin".into(),
        (200, vec![], good_pkg.clone()),
    );
    // 4 redirects chain -> exceeds MAX_REDIRECTS (3)
    routes_a.insert(
        "/r1".into(),
        (302, vec![("Location".into(), "/r2".into())], vec![]),
    );
    routes_a.insert(
        "/r2".into(),
        (302, vec![("Location".into(), "/r3".into())], vec![]),
    );
    routes_a.insert(
        "/r3".into(),
        (302, vec![("Location".into(), "/r4".into())], vec![]),
    );
    routes_a.insert(
        "/r4".into(),
        (302, vec![("Location".into(), "/pkg/bot.rhplugin".into())], vec![]),
    );

    let mut routes_b = BTreeMap::new();
    routes_b.insert(
        "/index.json".into(),
        (
            200,
            vec![("Content-Type".into(), "application/json".into())],
            make_index("Server B Registry", "2026-12-23T13:00:00Z", "pkg/bot.rhplugin"),
        ),
    );

    let (base_a, h_a) = spawn_http_server(routes_a).await;
    let (base_b, h_b) = spawn_http_server(routes_b).await;

    let tmp = std::env::temp_dir().join(format!(
        "rushhush-e2e-reg-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let cache = RegistryCache::new(tmp.join("cache"));
    let pkg_mgr = PluginPackageManager::new(tmp.join("plugins"));

    let url_a = format!("{base_a}/index.json");
    let url_b = format!("{base_b}/index.json");

    let res_a = fetch_registry_index(&url_a, &cache, false).await.unwrap();
    assert!(!res_a.stale);
    assert_eq!(res_a.index.registry_name, "Server A Registry");

    let res_b = fetch_registry_index(&url_b, &cache, false).await.unwrap();
    assert!(!res_b.stale);
    assert_eq!(res_b.index.registry_name, "Server B Registry");

    // Switching back to A when A is down falls back to A's cache (never B's!)
    h_a.abort();
    // Test HTTP 500 stale fallback + invalid JSON does NOT overwrite valid cache
    let mut routes_err = BTreeMap::new();
    routes_err.insert("/err500/index.json".into(), (500, vec![], b"boom".to_vec()));
    routes_err.insert("/badjson/index.json".into(), (200, vec![], b"{not-json".to_vec()));
    routes_err.insert(
        "/ssrf-redirect".into(),
        (
            302,
            vec![("Location".into(), "http://169.254.169.254/latest".into())],
            vec![],
        ),
    );
    let (base_err, h_err) = spawn_http_server(routes_err).await;
    let err_500_url = format!("{base_err}/err500/index.json");
    let bad_json_url = format!("{base_err}/badjson/index.json");
    let seed_bytes = make_index("Cached Good", "2026-12-23T12:00:00Z", "pkg/bot.rhplugin");
    let seed_parsed = parse_and_validate_index(&seed_bytes).unwrap();
    cache.save(&err_500_url, &seed_bytes, &seed_parsed).unwrap();
    cache.save(&bad_json_url, &seed_bytes, &seed_parsed).unwrap();

    // 500 returns stale cache cleanly
    let stale_500 = fetch_registry_index(&err_500_url, &cache, false).await.unwrap();
    assert!(stale_500.stale);
    assert_eq!(stale_500.index.registry_name, "Cached Good");

    // Invalid index returns PLUGIN_REGISTRY_INDEX_INVALID and preserves existing cache
    let bad_res = fetch_registry_index(&bad_json_url, &cache, false).await.unwrap_err();
    assert_eq!(bad_res.code, PluginErrorCode::PluginRegistryIndexInvalid);
    assert_eq!(cache.load(&bad_json_url).unwrap().index.registry_name, "Cached Good");

    // Redirect to link-local IP (169.254.169.254) rejected
    let mut ssrf_entry = res_a.index.plugins[0].clone();
    ssrf_entry.download_url = "/ssrf-redirect".into();
    let ssrf_err = download_plugin_package(&format!("{base_err}/index.json"), &ssrf_entry, false)
        .await
        .unwrap_err();
    assert_eq!(ssrf_err.code, PluginErrorCode::PluginDownloadFailed);
    h_err.abort();

    assert_eq!(cache.load(&url_a).unwrap().index.registry_name, "Server A Registry");
    assert_eq!(cache.load(&url_b).unwrap().index.registry_name, "Server B Registry");

    // Restart server A to test download + redirect limit + trust confirm + install
    let mut routes_a2 = BTreeMap::new();
    routes_a2.insert("/pkg/bot.rhplugin".into(), (200, vec![], good_pkg.clone()));
    routes_a2.insert(
        "/r1".into(),
        (302, vec![("Location".into(), "/r2".into())], vec![]),
    );
    routes_a2.insert(
        "/r2".into(),
        (302, vec![("Location".into(), "/r3".into())], vec![]),
    );
    routes_a2.insert(
        "/r3".into(),
        (302, vec![("Location".into(), "/r4".into())], vec![]),
    );
    routes_a2.insert(
        "/r4".into(),
        (302, vec![("Location".into(), "/pkg/bot.rhplugin".into())], vec![]),
    );
    let (base_a2, h_a2) = spawn_http_server(routes_a2).await;
    let url_a2 = format!("{base_a2}/index.json");

    let entry = res_a.index.plugins[0].clone();
    let downloaded = download_plugin_package(&url_a2, &entry, false)
        .await
        .unwrap();
    assert_eq!(downloaded, good_pkg);

    // Exactly 3 redirects (/r2 -> /r3 -> /r4 -> /pkg/bot.rhplugin) succeed per spec
    let mut ok3_entry = entry.clone();
    ok3_entry.download_url = "/r2".into();
    let ok3_bytes = download_plugin_package(&url_a2, &ok3_entry, false)
        .await
        .expect("3 redirects should succeed");
    assert_eq!(ok3_bytes, good_pkg);

    // 4 redirects (/r1 -> /r2 -> /r3 -> /r4 -> /pkg/bot.rhplugin) rejected
    let mut redir_entry = entry.clone();
    redir_entry.download_url = "/r1".into();
    let redir_err = download_plugin_package(&url_a2, &redir_entry, false)
        .await
        .unwrap_err();
    assert_eq!(redir_err.code, PluginErrorCode::PluginDownloadFailed);

    // Server trust confirmation flow
    let mut trust = TrustStore::default();
    let server_url = "http://127.0.0.1:8080";
    let server_keys = vec![pk_b64.clone()];
    let index_revoked = res_a.index.revoked_key_ids();

    // Before confirmation: untrusted!
    let ks_before = trust.effective_keyset_for_server(Some(server_url), &server_keys, &index_revoked);
    let opts_before = VerifyOptions {
        host: "desktop".into(),
        host_version: "0.2.0".into(),
        target: None,
        trusted_keys: ks_before.trusted_keys,
        revoked_keys: ks_before.revoked_keys,
        dev_mode: false,
        index_entry: Some(entry.to_index_check()),
    };
    assert_eq!(
        pkg_mgr
            .verify_and_install(&downloaded, &opts_before, Some(&url_a2), Some(server_url), false)
            .unwrap_err()
            .code,
        PluginErrorCode::PluginSignatureUntrustedKey
    );

    // User confirms server key -> now installs cleanly as Verified!
    trust
        .confirm_server_key(server_url, Some(&url_a2), &pk_b64)
        .unwrap();
    let ks_after = trust.effective_keyset_for_server(Some(server_url), &server_keys, &index_revoked);
    let opts_after = VerifyOptions {
        host: "desktop".into(),
        host_version: "0.2.0".into(),
        target: None,
        trusted_keys: ks_after.trusted_keys,
        revoked_keys: ks_after.revoked_keys,
        dev_mode: false,
        index_entry: Some(entry.to_index_check()),
    };
    let installed = pkg_mgr
        .verify_and_install(&downloaded, &opts_after, Some(&url_a2), Some(server_url), false)
        .unwrap();
    assert_eq!(installed.signature_status, SignatureStatus::Verified);
    assert_eq!(installed.id, "community.room-bot");

    h_a2.abort();
    h_b.abort();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn server_info_parses_plugin_registry_fields_and_defaults() {
    let minimal: ServerInfo = serde_json::from_str(r#"{"name":"S","version":"0.2.0"}"#).unwrap();
    assert!(minimal.plugin_registry_url.is_none());
    assert!(minimal.plugin_trusted_keys.is_empty());
    let resolved = resolve_registry(Some(&minimal), false).unwrap();
    assert_eq!(resolved.url, DEFAULT_OFFICIAL_REGISTRY_URL);
    assert_eq!(resolved.source_badge(), "官方插件库");

    let custom: ServerInfo = serde_json::from_str(
        r#"{
            "name": "Guild",
            "version": "0.2.0",
            "pluginRegistryUrl": "https://plugins.guild.example/index.json",
            "pluginTrustedKeys": ["qB2YlhBo9XWWCqgIEwtG6uYdi8IYpquwwC8nh+i/lH0="]
        }"#,
    )
    .unwrap();
    assert_eq!(
        custom.plugin_registry_url.as_deref(),
        Some("https://plugins.guild.example/index.json")
    );
    assert_eq!(custom.plugin_trusted_keys.len(), 1);
    let resolved_c = resolve_registry(Some(&custom), false).unwrap();
    assert!(!resolved_c.is_official);
    assert_eq!(
        resolved_c.source_badge(),
        "服务器自定义插件库 (plugins.guild.example)"
    );
}
