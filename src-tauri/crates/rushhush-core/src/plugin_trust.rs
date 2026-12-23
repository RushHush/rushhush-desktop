//! Ed25519 trust roots, key fingerprints, strict signature verification, and
//! per-server user trust confirmation persistence for Plugin V2.
//!
//! Normative text: `rushhush-docs/specs/plugin-package-and-registry.md` §4.1–§4.2, §4.5
//! and `specs/plugin-v2-server-desktop.md` §5.1.
//!
//! Security invariants:
//! - Built-in official public keys are compiled into the binary; the spec test
//!   key (`specs/fixtures/plugin-v2/test-key.json`) is **never** trusted in
//!   production builds.
//! - Non-official `pluginTrustedKeys` advertised by a server are **never**
//!   trusted silently; the user must confirm them per `(server_url, key_id)`
//!   and the confirmation is persisted in `plugin_trust.json`.
//! - `index.json.signingKeys` entries with `status: "active"` are **never**
//!   auto-trusted; entries with `status: "revoked"` are **always** honored.
//! - Revocation always wins over trust and over developer mode.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config_store::{self, SavedServer};

pub const KEY_ID_PREFIX: &str = "sha256:";

/// Key ID of the spec fixture test key (`specs/fixtures/plugin-v2/test-key.json`).
/// MUST NEVER be present in `OFFICIAL_PUBLIC_KEYS`.
pub const SPEC_TEST_KEY_ID: &str =
    "sha256:b8fb78af3ff9f41a5e9cf6c4ade3f2ea4bb5ec7e1d8df3cd59571c6781a13227";

/// Descriptor of a compiled-in official RushHush plugin signing key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfficialPublicKey {
    pub name: &'static str,
    pub key_id: &'static str,
    pub public_key_b64: &'static str,
}

/// Built-in official RushHush plugin registry signing keys.
///
/// Populated when the offline release signing key for `RushHush/rushhush-plugins`
/// is published under `keys/official.json`. The spec fixture test key MUST NOT
/// be added here.
pub const OFFICIAL_PUBLIC_KEYS: &[OfficialPublicKey] = &[OfficialPublicKey {
    name: "RushHush Official Release Key 2026",
    key_id: "sha256:2d94352beed5b15df7062a7bacb5d28aac54dce6603e767e8f13ea96b0ee051a",
    public_key_b64: "2ZYoEaguB29NLNJLYmNaR6gqte4SKSNtzBCDoMzwEXE=",
}];

/// Built-in revoked official signing key IDs (always rejected, even in dev mode).
pub const OFFICIAL_REVOKED_KEY_IDS: &[&str] = &[];

/// Computes `"sha256:" + lowercase_hex(SHA-256(raw_32_byte_public_key))`.
pub fn compute_key_id(public_key: &[u8; 32]) -> String {
    let digest = Sha256::digest(public_key);
    format!("{KEY_ID_PREFIX}{}", hex::encode(digest))
}

/// Returns true iff `key_id` matches `^sha256:[0-9a-f]{64}$`.
pub fn is_valid_key_id(key_id: &str) -> bool {
    let Some(hex_part) = key_id.strip_prefix(KEY_ID_PREFIX) else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Strictly parses a 32-byte Ed25519 public key encoded as canonical 44-char
/// padded standard Base64 (`^[A-Za-z0-9+/]{43}=$`), returning `(raw_bytes, key_id)`.
pub fn parse_public_key_b64(raw: &str) -> Result<([u8; 32], String), String> {
    let s = raw.trim();
    if s.len() != 44 || !s.ends_with('=') {
        return Err("publicKey must be 44-char padded standard Base64".to_string());
    }
    if !s.as_bytes()[..43]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
    {
        return Err("publicKey contains non-standard Base64 characters".to_string());
    }
    let decoded = BASE64_STD
        .decode(s)
        .map_err(|e| format!("invalid publicKey Base64: {e}"))?;
    if decoded.len() != 32 {
        return Err(format!(
            "publicKey decoded to {} bytes, expected 32",
            decoded.len()
        ));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&decoded);
    if BASE64_STD.encode(arr) != s {
        return Err("publicKey Base64 is not canonical".to_string());
    }
    let kid = compute_key_id(&arr);
    Ok((arr, kid))
}

/// Strictly parses a 64-byte Ed25519 signature encoded as canonical 88-char
/// padded standard Base64 (`^[A-Za-z0-9+/]{86}==$`).
pub fn parse_signature_b64(raw: &str) -> Result<[u8; 64], String> {
    let s = raw.trim();
    if s.len() != 88 || !s.ends_with("==") {
        return Err("signature must be 88-char padded standard Base64".to_string());
    }
    if !s.as_bytes()[..86]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
    {
        return Err("signature contains non-standard Base64 characters".to_string());
    }
    let decoded = BASE64_STD
        .decode(s)
        .map_err(|e| format!("invalid signature Base64: {e}"))?;
    if decoded.len() != 64 {
        return Err(format!(
            "signature decoded to {} bytes, expected 64",
            decoded.len()
        ));
    }
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&decoded);
    if BASE64_STD.encode(arr) != s {
        return Err("signature Base64 is not canonical".to_string());
    }
    Ok(arr)
}

/// Parses a server-supplied trusted public key (either bare 44-char standard
/// Base64 or `sha256:<64-hex>=<44-char-base64>`, matching `rushhush-server`).
/// Returns `(raw_bytes, canonical_b64, key_id)`.
pub fn parse_server_trusted_key(raw: &str) -> Result<([u8; 32], String, String), String> {
    let s = raw.trim();
    let (want_id, b64) = if s.len() > KEY_ID_PREFIX.len()
        && s[..KEY_ID_PREFIX.len()].eq_ignore_ascii_case(KEY_ID_PREFIX)
    {
        let Some((id_part, rest)) = s.split_once('=') else {
            return Err("keyId alone is not a public key".to_string());
        };
        let lower_id = id_part.to_ascii_lowercase();
        if !is_valid_key_id(&lower_id) {
            return Err("invalid keyId prefix".to_string());
        }
        (Some(lower_id), rest)
    } else {
        (None, s)
    };
    let (bytes, kid) = parse_public_key_b64(b64)?;
    if let Some(want) = want_id {
        if want != kid {
            return Err("keyId does not match publicKey".to_string());
        }
    }
    Ok((bytes, b64.to_string(), kid))
}

/// Performs **strict** RFC 8032 Ed25519 signature verification via
/// `ed25519-dalek`'s `verify_strict`: rejects malleable signatures (`S >= L`),
/// non-canonical point encodings, and small-order keys.
pub fn verify_ed25519_strict(
    public_key: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let sig = Signature::from_bytes(signature);
    vk.verify_strict(message, &sig).is_ok()
}

/// Returns the map of compiled-in official trusted keys (`keyId -> 32-byte pubkey`).
/// Never includes the spec test key or any built-in revoked key.
pub fn official_trusted_keys() -> BTreeMap<String, [u8; 32]> {
    let mut map = BTreeMap::new();
    for entry in OFFICIAL_PUBLIC_KEYS {
        if entry.key_id == SPEC_TEST_KEY_ID {
            continue;
        }
        if OFFICIAL_REVOKED_KEY_IDS.contains(&entry.key_id) {
            continue;
        }
        if let Ok((bytes, kid)) = parse_public_key_b64(entry.public_key_b64) {
            if kid == entry.key_id && kid != SPEC_TEST_KEY_ID {
                map.insert(kid, bytes);
            }
        }
    }
    map
}

/// Returns the built-in revoked key IDs.
pub fn official_revoked_keys() -> BTreeSet<String> {
    OFFICIAL_REVOKED_KEY_IDS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Returns true if `(key_id, pub_bytes)` matches a compiled-in official key.
pub fn is_official_key(key_id: &str, pub_bytes: &[u8; 32]) -> bool {
    official_trusted_keys()
        .get(key_id)
        .map(|k| k == pub_bytes)
        .unwrap_or(false)
}

/// Formats the current wall-clock UTC time as `YYYY-MM-DDTHH:MM:SSZ` without
/// external date/time crate dependencies.
pub fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_utc(secs)
}

pub(crate) fn format_unix_secs_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// A non-official server signing key explicitly confirmed by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedServerKey {
    pub server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_url: Option<String>,
    pub key_id: String,
    pub public_key: String,
    pub confirmed_at: String,
}

/// A server-advertised custom signing key that has not yet been confirmed by the
/// user and requires an explicit confirmation prompt before first use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingServerKey {
    pub server_url: String,
    pub key_id: String,
    pub public_key: String,
    pub raw_public_key: [u8; 32],
}

/// Effective trusted & revoked key sets passed into `verify_package`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveKeySet {
    pub trusted_keys: BTreeMap<String, [u8; 32]>,
    pub revoked_keys: BTreeSet<String>,
}

/// Persistent user trust store (`plugin_trust.json` inside the RushHush config
/// directory).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TrustStore {
    pub confirmed_server_keys: Vec<ConfirmedServerKey>,
    pub user_revoked_key_ids: Vec<String>,
}

impl TrustStore {
    /// Default on-disk path alongside `config.json`.
    pub fn default_path() -> PathBuf {
        let cfg = config_store::config_path();
        match cfg.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("plugin_trust.json"),
            _ => PathBuf::from("plugin_trust.json"),
        }
    }

    pub fn load() -> Self {
        Self::load_from(&Self::default_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut store: Self = serde_json::from_str(&raw).unwrap_or_default();
        store.sanitize();
        store
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::default_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create trust store dir: {e}"))?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize trust store: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())
            .map_err(|e| format!("failed to write temporary trust store: {e}"))?;
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            fs::write(path, json.as_bytes())
                .map_err(|e2| format!("failed to write trust store: {e} / {e2}"))?;
        }
        Ok(())
    }

    fn sanitize(&mut self) {
        let mut valid_confirmed = Vec::with_capacity(self.confirmed_server_keys.len());
        let mut seen = BTreeSet::new();
        for mut item in self.confirmed_server_keys.drain(..) {
            item.server_url = SavedServer::normalized_url(&item.server_url);
            if item.server_url.is_empty() {
                continue;
            }
            if let Ok((_, canon, kid)) = parse_server_trusted_key(&item.public_key) {
                if kid == item.key_id {
                    item.public_key = canon;
                    if seen.insert((item.server_url.clone(), item.key_id.clone())) {
                        valid_confirmed.push(item);
                    }
                }
            }
        }
        self.confirmed_server_keys = valid_confirmed;

        let mut revoked = BTreeSet::new();
        for raw in self.user_revoked_key_ids.drain(..) {
            let trimmed = raw.trim().to_ascii_lowercase();
            if is_valid_key_id(&trimmed) {
                revoked.insert(trimmed);
            }
        }
        self.user_revoked_key_ids = revoked.into_iter().collect();
    }

    /// Returns true if `key_id` is revoked by the built-in list, the user, or
    /// the current registry index.
    pub fn is_revoked(&self, key_id: &str, index_revoked: &BTreeSet<String>) -> bool {
        OFFICIAL_REVOKED_KEY_IDS.contains(&key_id)
            || index_revoked.contains(key_id)
            || self.user_revoked_key_ids.iter().any(|k| k == key_id)
    }

    /// Returns true if `(server_url, key_id, pub_bytes)` was explicitly
    /// confirmed by the user.
    pub fn is_confirmed_for_server(
        &self,
        server_url: &str,
        key_id: &str,
        pub_bytes: &[u8; 32],
    ) -> bool {
        let norm = SavedServer::normalized_url(server_url);
        let expected_b64 = BASE64_STD.encode(pub_bytes);
        self.confirmed_server_keys.iter().any(|k| {
            SavedServer::normalized_url(&k.server_url) == norm
                && k.key_id == key_id
                && k.public_key == expected_b64
        })
    }

    /// Records explicit user confirmation of a server-advertised Ed25519 key.
    /// Fails if the key is malformed or revoked.
    pub fn confirm_server_key(
        &mut self,
        server_url: &str,
        registry_url: Option<&str>,
        public_key_raw: &str,
    ) -> Result<ConfirmedServerKey, String> {
        let norm_server = SavedServer::normalized_url(server_url);
        if norm_server.is_empty() {
            return Err("server URL cannot be empty".to_string());
        }
        let (_, canon_b64, kid) = parse_server_trusted_key(public_key_raw)?;
        if OFFICIAL_REVOKED_KEY_IDS.contains(&kid.as_str())
            || self.user_revoked_key_ids.iter().any(|r| r == &kid)
        {
            return Err(format!("key {kid} is revoked and cannot be trusted"));
        }
        let entry = ConfirmedServerKey {
            server_url: norm_server.clone(),
            registry_url: registry_url.map(|s| s.to_string()),
            key_id: kid.clone(),
            public_key: canon_b64,
            confirmed_at: utc_now_rfc3339(),
        };
        if let Some(existing) = self.confirmed_server_keys.iter_mut().find(|k| {
            SavedServer::normalized_url(&k.server_url) == norm_server && k.key_id == kid
        }) {
            *existing = entry.clone();
        } else {
            self.confirmed_server_keys.push(entry.clone());
        }
        Ok(entry)
    }

    /// Removes a confirmed key for `server_url` without adding it to the global
    /// revocation list.
    pub fn unconfirm_server_key(&mut self, server_url: &str, key_id: &str) -> bool {
        let norm = SavedServer::normalized_url(server_url);
        let before = self.confirmed_server_keys.len();
        self.confirmed_server_keys.retain(|k| {
            !(SavedServer::normalized_url(&k.server_url) == norm && k.key_id == key_id)
        });
        self.confirmed_server_keys.len() != before
    }

    /// Permanently revokes `key_id` locally (removes all confirmed entries for
    /// that key and adds it to `user_revoked_key_ids`).
    pub fn revoke_key(&mut self, key_id: &str) -> Result<(), String> {
        let lower = key_id.trim().to_ascii_lowercase();
        if !is_valid_key_id(&lower) {
            return Err("invalid keyId format".to_string());
        }
        self.confirmed_server_keys.retain(|k| k.key_id != lower);
        if !self.user_revoked_key_ids.iter().any(|k| k == &lower) {
            self.user_revoked_key_ids.push(lower);
            self.user_revoked_key_ids.sort();
        }
        Ok(())
    }

    /// Lists non-official, non-revoked keys advertised by `server_url` that have
    /// not yet been confirmed by the user.
    pub fn pending_server_keys(
        &self,
        server_url: &str,
        server_keys: &[String],
        index_revoked: &BTreeSet<String>,
    ) -> Vec<PendingServerKey> {
        let norm = SavedServer::normalized_url(server_url);
        if norm.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in server_keys {
            let Ok((bytes, canon, kid)) = parse_server_trusted_key(raw) else {
                continue;
            };
            if !seen.insert(kid.clone()) {
                continue;
            }
            if is_official_key(&kid, &bytes) {
                continue;
            }
            if self.is_revoked(&kid, index_revoked) {
                continue;
            }
            if self.is_confirmed_for_server(&norm, &kid, &bytes) {
                continue;
            }
            out.push(PendingServerKey {
                server_url: norm.clone(),
                key_id: kid,
                public_key: canon,
                raw_public_key: bytes,
            });
        }
        out
    }

    /// Builds the effective trusted + revoked key sets for a specific connected
    /// server (used when installing from that server's registry).
    ///
    /// Trusts: built-in official keys ∪ keys BOTH advertised by `server_keys`
    /// AND explicitly confirmed by the user for `server_url` (never revoked).
    pub fn effective_keyset_for_server(
        &self,
        server_url: Option<&str>,
        server_keys: &[String],
        index_revoked: &BTreeSet<String>,
    ) -> EffectiveKeySet {
        let mut revoked_keys = official_revoked_keys();
        for k in index_revoked {
            revoked_keys.insert(k.clone());
        }
        for k in &self.user_revoked_key_ids {
            revoked_keys.insert(k.clone());
        }

        let mut trusted_keys = official_trusted_keys();
        if let Some(srv) = server_url {
            let norm = SavedServer::normalized_url(srv);
            if !norm.is_empty() {
                for raw in server_keys {
                    if let Ok((bytes, _, kid)) = parse_server_trusted_key(raw) {
                        if !revoked_keys.contains(&kid)
                            && self.is_confirmed_for_server(&norm, &kid, &bytes)
                        {
                            trusted_keys.insert(kid, bytes);
                        }
                    }
                }
            }
        }
        // Revocation always removes from trusted_keys as a defense-in-depth step
        // (verify_package checks revocation before trust anyway).
        for r in &revoked_keys {
            trusted_keys.remove(r);
        }
        EffectiveKeySet {
            trusted_keys,
            revoked_keys,
        }
    }

    /// Builds the effective trusted + revoked key sets for offline/local
    /// operations (e.g. re-verifying already-installed packages at startup
    /// before connecting to a server).
    ///
    /// If `origin_server_url` is `Some(url)`, only keys confirmed for that
    /// server (plus official keys) are included; if `None`, only official keys
    /// are included.
    pub fn effective_keyset_for_installed(
        &self,
        origin_server_url: Option<&str>,
        index_revoked: &BTreeSet<String>,
    ) -> EffectiveKeySet {
        let mut revoked_keys = official_revoked_keys();
        for k in index_revoked {
            revoked_keys.insert(k.clone());
        }
        for k in &self.user_revoked_key_ids {
            revoked_keys.insert(k.clone());
        }
        let mut trusted_keys = official_trusted_keys();
        if let Some(srv) = origin_server_url {
            let norm = SavedServer::normalized_url(srv);
            for item in &self.confirmed_server_keys {
                if SavedServer::normalized_url(&item.server_url) == norm
                    && !revoked_keys.contains(&item.key_id)
                {
                    if let Ok((bytes, kid)) = parse_public_key_b64(&item.public_key) {
                        if kid == item.key_id {
                            trusted_keys.insert(kid, bytes);
                        }
                    }
                }
            }
        }
        for r in &revoked_keys {
            trusted_keys.remove(r);
        }
        EffectiveKeySet {
            trusted_keys,
            revoked_keys,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUB_B64: &str = "qB2YlhBo9XWWCqgIEwtG6uYdi8IYpquwwC8nh+i/lH0=";

    #[test]
    fn release_official_keys_never_trust_spec_test_key() {
        let official = official_trusted_keys();
        assert!(
            !official.contains_key(SPEC_TEST_KEY_ID),
            "spec test key MUST NOT be trusted in official key set"
        );
        for entry in OFFICIAL_PUBLIC_KEYS {
            assert_ne!(entry.key_id, SPEC_TEST_KEY_ID);
            assert_ne!(entry.public_key_b64, TEST_PUB_B64);
        }
    }

    #[test]
    fn parse_public_key_and_key_id() {
        let (bytes, kid) = parse_public_key_b64(TEST_PUB_B64).unwrap();
        assert_eq!(kid, SPEC_TEST_KEY_ID);
        assert_eq!(compute_key_id(&bytes), SPEC_TEST_KEY_ID);
        // URL-safe base64 rejected
        assert!(parse_public_key_b64("qB2YlhBo9XWWCqgIEwtG6uYdi8IYpquwwC8nh-i_lH0=").is_err());
        // Missing padding rejected
        assert!(parse_public_key_b64("qB2YlhBo9XWWCqgIEwtG6uYdi8IYpquwwC8nh+i/lH0").is_err());
        // Short key rejected
        assert!(parse_public_key_b64("AAAA").is_err());
        // Prefix form matches server#1
        let with_prefix = format!("{SPEC_TEST_KEY_ID}={TEST_PUB_B64}");
        let (b2, canon, kid2) = parse_server_trusted_key(&with_prefix).unwrap();
        assert_eq!(b2, bytes);
        assert_eq!(canon, TEST_PUB_B64);
        assert_eq!(kid2, SPEC_TEST_KEY_ID);
        let bad_prefix = format!("sha256:{}={TEST_PUB_B64}", "0".repeat(64));
        assert!(parse_server_trusted_key(&bad_prefix).is_err());
    }

    #[test]
    fn server_key_confirmation_is_per_server_and_revocation_wins() {
        let mut store = TrustStore::default();
        let server_a = "https://a.example.com";
        let server_b = "https://b.example.com";
        let server_keys = vec![TEST_PUB_B64.to_string()];
        let empty_revoked = BTreeSet::new();

        // Initially unconfirmed -> pending for server A, NOT trusted
        let pending = store.pending_server_keys(server_a, &server_keys, &empty_revoked);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].key_id, SPEC_TEST_KEY_ID);
        let ks = store.effective_keyset_for_server(Some(server_a), &server_keys, &empty_revoked);
        assert!(!ks.trusted_keys.contains_key(SPEC_TEST_KEY_ID));

        // Confirm for server A
        store
            .confirm_server_key(server_a, Some("https://a.example.com/index.json"), TEST_PUB_B64)
            .unwrap();
        assert!(store
            .pending_server_keys(server_a, &server_keys, &empty_revoked)
            .is_empty());
        let ks_a = store.effective_keyset_for_server(Some(server_a), &server_keys, &empty_revoked);
        assert!(ks_a.trusted_keys.contains_key(SPEC_TEST_KEY_ID));

        // Server B is STILL not trusted (isolated per server!)
        let ks_b = store.effective_keyset_for_server(Some(server_b), &server_keys, &empty_revoked);
        assert!(!ks_b.trusted_keys.contains_key(SPEC_TEST_KEY_ID));

        // Index revocation wins immediately
        let mut idx_rev = BTreeSet::new();
        idx_rev.insert(SPEC_TEST_KEY_ID.to_string());
        let ks_rev = store.effective_keyset_for_server(Some(server_a), &server_keys, &idx_rev);
        assert!(ks_rev.revoked_keys.contains(SPEC_TEST_KEY_ID));
        assert!(!ks_rev.trusted_keys.contains_key(SPEC_TEST_KEY_ID));

        // User revocation removes confirmation and rejects future confirmation
        store.revoke_key(SPEC_TEST_KEY_ID).unwrap();
        assert!(store.confirmed_server_keys.is_empty());
        assert!(store
            .confirm_server_key(server_a, None, TEST_PUB_B64)
            .is_err());
    }

    #[test]
    fn trust_store_round_trip_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-trust-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("plugin_trust.json");

        let mut store = TrustStore::default();
        store
            .confirm_server_key("https://s.example.com/", None, TEST_PUB_B64)
            .unwrap();
        store.save_to(&path).unwrap();

        let loaded = TrustStore::load_from(&path);
        assert_eq!(loaded.confirmed_server_keys.len(), 1);
        assert_eq!(loaded.confirmed_server_keys[0].server_url, "https://s.example.com");
        assert_eq!(loaded.confirmed_server_keys[0].key_id, SPEC_TEST_KEY_ID);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unix_timestamp_formatter_known_dates() {
        assert_eq!(format_unix_secs_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_secs_utc(1_798_027_200), "2026-12-23T12:00:00Z");
    }
}
