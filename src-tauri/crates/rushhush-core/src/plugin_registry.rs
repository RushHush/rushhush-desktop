//! Plugin registry resolution, URL transport rules, `index.json` validation,
//! per-URL isolated caching, and size/redirect-bounded `.rhplugin` downloads.
//!
//! Normative text:
//! - `rushhush-docs/specs/plugin-package-and-registry.md` §6–§7
//! - `rushhush-docs/specs/plugin-v2-server-desktop.md` §5.1

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::api_client::ServerInfo;
use crate::config_store;
use crate::plugin_json::strict_parse;
use crate::plugin_package::{
    is_valid_http_or_https_url, is_valid_sha256_lower, is_valid_target_key, is_valid_utc_timestamp,
    is_valid_v1_plugin_id, IndexEntryCheck, PluginError, PluginErrorCode, PluginKind,
    PluginPlatform, SemVer, MAX_ENTRIES, MAX_PACKAGE_BYTES,
};
use crate::plugin_trust::{is_valid_key_id, parse_public_key_b64, utc_now_rfc3339};

/// Built-in official RushHush plugin registry URL (spec §5.1 / §7.1).
pub const DEFAULT_OFFICIAL_REGISTRY_URL: &str =
    "https://rushhush.github.io/rushhush-plugins/index.json";

pub const MAX_REGISTRY_URL_LEN: usize = 2048;
pub const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
pub const INDEX_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
pub const PACKAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const PACKAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_REDIRECTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySourceKind {
    Official,
    Custom { host: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRegistry {
    pub url: String,
    pub kind: RegistrySourceKind,
    pub is_official: bool,
}

impl ResolvedRegistry {
    /// Human-readable UI badge matching spec §5.1:
    /// `官方插件库` or `服务器自定义插件库 (<host>)`.
    pub fn source_badge(&self) -> String {
        match &self.kind {
            RegistrySourceKind::Official => "官方插件库".to_string(),
            RegistrySourceKind::Custom { host } => format!("服务器自定义插件库 ({host})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SigningKeyStatus {
    Active,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrySigningKey {
    pub key_id: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub status: SigningKeyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryPluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub kind: PluginKind,
    pub platforms: Vec<PluginPlatform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    pub download_url: String,
    pub sha256: String,
    pub size: u64,
    pub key_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_desktop_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_server_version: Option<String>,
    #[serde(default)]
    pub yanked: bool,
}

impl RegistryPluginEntry {
    /// Builds the verification cross-check struct passed to `VerifyOptions::index_entry`.
    pub fn to_index_check(&self) -> IndexEntryCheck {
        IndexEntryCheck {
            id: self.id.clone(),
            version: self.version.clone(),
            api_version: self.api_version,
            kind: self.kind,
            platforms: self.platforms.clone(),
            permissions: self.permissions.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
            key_id: self.key_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryIndex {
    pub schema_version: u32,
    pub registry_name: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default)]
    pub signing_keys: Vec<RegistrySigningKey>,
    pub plugins: Vec<RegistryPluginEntry>,
}

impl RegistryIndex {
    /// Returns all `keyId`s marked `status: "revoked"` in `signingKeys`.
    /// Per spec §4.2, `active` keys from `index.json` are NEVER auto-trusted,
    /// while `revoked` keys MUST always be honored.
    pub fn revoked_key_ids(&self) -> BTreeSet<String> {
        self.signing_keys
            .iter()
            .filter(|k| k.status == SigningKeyStatus::Revoked)
            .map(|k| k.key_id.clone())
            .collect()
    }

    /// Selects the highest compatible, non-yanked SemVer entry per plugin ID
    /// for `(host, host_version, target)` (spec §6.2 #3).
    pub fn best_candidates<'a>(
        &'a self,
        host: &str,
        host_version: &str,
        target: &str,
    ) -> Vec<&'a RegistryPluginEntry> {
        let Some(host_platform) = PluginPlatform::from_str_checked(host) else {
            return Vec::new();
        };
        if host_platform.is_reserved_phase2a() {
            return Vec::new();
        }
        let host_sv = SemVer::parse(host_version);

        let mut best: BTreeMap<&'a str, (SemVer, &'a RegistryPluginEntry)> = BTreeMap::new();
        for entry in &self.plugins {
            if entry.yanked {
                continue;
            }
            if !entry.platforms.contains(&host_platform) {
                continue;
            }
            if entry.kind == PluginKind::Sidecar {
                let has_target = entry
                    .targets
                    .as_ref()
                    .map(|t| t.iter().any(|x| x == target))
                    .unwrap_or(false);
                if !has_target {
                    continue;
                }
            }
            let min_ver = match host_platform {
                PluginPlatform::Desktop => entry.min_desktop_version.as_deref(),
                PluginPlatform::Server => entry.min_server_version.as_deref(),
                _ => None,
            };
            if let (Some(h), Some(m)) = (&host_sv, min_ver.and_then(SemVer::parse)) {
                if *h < m {
                    continue;
                }
            }
            let Some(sv) = SemVer::parse(&entry.version) else {
                continue;
            };
            let replace = match best.get(entry.id.as_str()) {
                None => true,
                Some((cur, _)) => sv > *cur,
            };
            if replace {
                best.insert(entry.id.as_str(), (sv, entry));
            }
        }
        best.into_values().map(|(_, e)| e).collect()
    }
}

// ---------------------------------------------------------------------------
// URL validation & resolution (spec §5.1 / §6.3, aligned with server#1)
// ---------------------------------------------------------------------------

fn is_non_standard_numeric_host(raw_host: &str) -> bool {
    let trimmed = raw_host.trim_end_matches('.');
    if trimmed.is_empty() {
        return false;
    }
    // Reject IPv4 literals with octal / hex / single-integer forms that the
    // WHATWG URL parser silently normalizes (e.g. 2852039166, 0x7f000001, 0177.0.0.1).
    let last = trimmed.rsplit('.').next().unwrap_or(trimmed);
    if last.starts_with("0x") || last.starts_with("0X") {
        return true;
    }
    if last.bytes().all(|b| b.is_ascii_digit()) {
        // Only standard dotted-quad decimal IPv4 without leading zeros is allowed.
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() != 4 {
            return true;
        }
        for p in parts {
            if p.is_empty()
                || (p.len() > 1 && p.starts_with('0'))
                || p.parse::<u8>().is_err()
            {
                return true;
            }
        }
    }
    false
}

fn raw_authority_checks(raw: &str) -> Result<(), String> {
    let Some((_, rest)) = raw.split_once("://") else {
        return Err("missing :// in URL".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("missing host".to_string());
    }
    if authority.contains('@') {
        return Err("userinfo is not allowed".to_string());
    }
    let (host_part, port_part) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err("malformed IPv6 host".to_string());
        };
        if ipv6.contains('%') {
            return Err("IPv6 zone identifiers are not allowed".to_string());
        }
        let port = tail.strip_prefix(':');
        (ipv6, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };
    if let Some(p) = port_part {
        if p.is_empty() || p.starts_with('0') || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid port".to_string());
        }
    }
    if !authority.starts_with('[') && is_non_standard_numeric_host(host_part) {
        return Err("non-standard numeric IP host is not allowed".to_string());
    }
    Ok(())
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast()
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_link_local_unicast = (seg0 & 0xffc0) == 0xfe80;
    ip.is_unspecified() || ip.is_multicast() || is_link_local_unicast
}

fn is_local_or_private_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private()
}

fn is_local_or_private_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_local_or_private_ipv4(v4);
    }
    let is_ula = (ip.segments()[0] & 0xfe00) == 0xfc00;
    ip.is_loopback() || is_ula
}

fn is_local_or_private_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => is_local_or_private_ipv4(*ip),
        Host::Ipv6(ip) => is_local_or_private_ipv6(*ip),
    }
}

/// Validates and normalizes a plugin registry URL.
///
/// Rules (spec §5.1 / §6.3):
/// - Empty input resolves to [`DEFAULT_OFFICIAL_REGISTRY_URL`].
/// - Only `https://` or `http://` schemes; no userinfo, fragment, whitespace,
///   control chars, backslashes, IPv6 zone IDs, or non-standard numeric IPs.
/// - Link-local (`169.254.0.0/16`, `fe80::/10`), unspecified (`0.0.0.0`, `::`),
///   multicast and broadcast IP literals are **always** rejected.
/// - Plain `http://` is allowed ONLY for `localhost`, loopback (`127/8`, `::1`),
///   RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), IPv6 ULA (`fc00::/7`), OR when
///   `dev_mode == true`.
pub fn validate_registry_url(raw: &str, dev_mode: bool) -> Result<String, PluginError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_OFFICIAL_REGISTRY_URL.to_string());
    }
    let invalid = |msg: &str| PluginError::new(PluginErrorCode::PluginRegistryUrlInvalid, msg);
    if trimmed.len() > MAX_REGISTRY_URL_LEN {
        return Err(invalid("registry URL exceeds 2048 bytes"));
    }
    if trimmed
        .chars()
        .any(|c| (c as u32) < 0x21 || c == '\u{7f}' || c == '\\')
    {
        return Err(invalid(
            "registry URL contains whitespace, control characters or backslash",
        ));
    }
    if trimmed.contains('#') {
        return Err(invalid("registry URL must not contain a fragment"));
    }
    raw_authority_checks(trimmed).map_err(|m| invalid(&m))?;

    let parsed = Url::parse(trimmed).map_err(|e| invalid(&format!("malformed URL: {e}")))?;
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(invalid("scheme must be https (or http for localhost / private LAN)"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid("userinfo is not allowed in registry URL"));
    }
    let host = parsed.host().ok_or_else(|| invalid("missing host"))?;
    match host {
        Host::Ipv4(ip) if is_forbidden_ipv4(ip) => {
            return Err(invalid(
                "link-local, unspecified, broadcast or multicast IP is not allowed",
            ));
        }
        Host::Ipv6(ip) if is_forbidden_ipv6(ip) => {
            return Err(invalid(
                "link-local, unspecified or multicast IPv6 address is not allowed",
            ));
        }
        Host::Domain(d) => {
            if let Ok(ip) = d.parse::<IpAddr>() {
                match ip {
                    IpAddr::V4(v4) if is_forbidden_ipv4(v4) => {
                        return Err(invalid("forbidden IP host"));
                    }
                    IpAddr::V6(v6) if is_forbidden_ipv6(v6) => {
                        return Err(invalid("forbidden IPv6 host"));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if scheme == "http" && !is_local_or_private_host(&host) && !dev_mode {
        return Err(invalid(
            "remote custom registry must use https:// (http:// is only allowed for localhost, private LAN, or developer mode)",
        ));
    }

    Ok(parsed.to_string())
}

/// Resolves the active plugin registry from `ServerInfo` (falling back to the
/// built-in official registry when `server_info` is `None` or
/// `pluginRegistryUrl` is empty).
pub fn resolve_registry(
    server_info: Option<&ServerInfo>,
    dev_mode: bool,
) -> Result<ResolvedRegistry, PluginError> {
    let raw = server_info
        .and_then(|s| s.plugin_registry_url.as_deref())
        .unwrap_or("");
    let url = validate_registry_url(raw, dev_mode)?;
    let is_official = url == DEFAULT_OFFICIAL_REGISTRY_URL;
    let kind = if is_official {
        RegistrySourceKind::Official
    } else {
        let host = Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(|h| {
                if let Some(port) = u.port() {
                    format!("{h}:{port}")
                } else {
                    h.to_string()
                }
            }))
            .unwrap_or_else(|| url.clone());
        RegistrySourceKind::Custom { host }
    };
    Ok(ResolvedRegistry {
        url,
        kind,
        is_official,
    })
}

/// Validates the schema pattern of `plugins[].downloadUrl`:
/// `^(https?://[^\s]+|(?![A-Za-z][A-Za-z0-9+.-]*:)(?!//)[^\s:]+)$`, `maxLength: 1024`.
pub fn is_valid_download_url_ref(s: &str) -> bool {
    if s.is_empty() || s.chars().count() > 1024 || s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.starts_with("https://") {
        return s.len() > "https://".len();
    }
    if s.starts_with("http://") {
        return s.len() > "http://".len();
    }
    if s.starts_with("//") || s.contains(':') {
        return false;
    }
    true
}

/// Resolves an `index.json` entry's `downloadUrl` against the index URL,
/// enforcing transport security and disallowing `https -> http` downgrade.
pub fn resolve_download_url(
    index_url: &str,
    download_url: &str,
    dev_mode: bool,
) -> Result<String, PluginError> {
    if !is_valid_download_url_ref(download_url) {
        return Err(PluginError::new(
            PluginErrorCode::PluginRegistryIndexInvalid,
            format!("invalid downloadUrl {download_url:?}"),
        ));
    }
    let base = Url::parse(index_url).map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginRegistryUrlInvalid,
            format!("invalid base index URL: {e}"),
        )
    })?;
    let joined = base.join(download_url).map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginRegistryIndexInvalid,
            format!("failed to resolve downloadUrl: {e}"),
        )
    })?;
    if base.scheme() == "https" && joined.scheme() == "http" {
        return Err(PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            "refusing https -> http downgrade in plugin downloadUrl",
        ));
    }
    validate_registry_url(joined.as_str(), dev_mode)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginDownloadFailed, e.detail))
}

// ---------------------------------------------------------------------------
// `index.json` strict schema + semantic validator (spec §6.1–§6.2)
// ---------------------------------------------------------------------------

fn require_int_idx(v: &Value, field: &str) -> Result<i64, PluginError> {
    v.as_i64().ok_or_else(|| {
        PluginError::new(
            PluginErrorCode::PluginRegistryIndexInvalid,
            format!("{field} must be an integer"),
        )
    })
}

fn require_str_idx<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str, PluginError> {
    obj.get(field).and_then(Value::as_str).ok_or_else(|| {
        PluginError::new(
            PluginErrorCode::PluginRegistryIndexInvalid,
            format!("missing or non-string {field}"),
        )
    })
}

/// Strictly parses and validates `index.json` against
/// `specs/schemas/plugin-registry-index.schema.json` and spec §6.2 semantic rules.
///
/// Returns `PLUGIN_REGISTRY_SCHEMA_UNSUPPORTED` when `schemaVersion != 1`, and
/// `PLUGIN_REGISTRY_INDEX_INVALID` for all other schema or semantic violations.
pub fn parse_and_validate_index(bytes: &[u8]) -> Result<RegistryIndex, PluginError> {
    if bytes.len() > MAX_INDEX_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::PluginRegistryIndexInvalid,
            "index.json exceeds 8 MiB",
        ));
    }
    let val = strict_parse(bytes)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginRegistryIndexInvalid, e))?;
    validate_and_parse_index_value(&val)
}

pub fn validate_and_parse_index_value(val: &Value) -> Result<RegistryIndex, PluginError> {
    let invalid = |m: String| PluginError::new(PluginErrorCode::PluginRegistryIndexInvalid, m);
    let obj = val
        .as_object()
        .ok_or_else(|| invalid("index.json must be a JSON object".into()))?;

    // Check schemaVersion first so unsupported versions map to PLUGIN_REGISTRY_SCHEMA_UNSUPPORTED.
    let sv_val = obj
        .get("schemaVersion")
        .ok_or_else(|| invalid("missing schemaVersion".into()))?;
    let sv = require_int_idx(sv_val, "schemaVersion")?;
    if sv != 1 {
        return Err(PluginError::new(
            PluginErrorCode::PluginRegistrySchemaUnsupported,
            format!("unsupported index schemaVersion={sv}"),
        ));
    }

    for k in obj.keys() {
        if !matches!(
            k.as_str(),
            "schemaVersion" | "registryName" | "updatedAt" | "homepage" | "signingKeys" | "plugins"
        ) {
            return Err(invalid(format!("unknown top-level index field {k:?}")));
        }
    }

    let registry_name = require_str_idx(obj, "registryName")?;
    let rn_len = registry_name.chars().count();
    if rn_len == 0 || rn_len > 80 {
        return Err(invalid("registryName must be 1..=80 chars".into()));
    }

    let updated_at = require_str_idx(obj, "updatedAt")?;
    if !is_valid_utc_timestamp(updated_at) {
        return Err(invalid(format!("invalid updatedAt {updated_at:?}")));
    }

    let homepage = if let Some(h) = obj.get("homepage") {
        let s = h
            .as_str()
            .ok_or_else(|| invalid("homepage must be string".into()))?;
        if !is_valid_http_or_https_url(s) {
            return Err(invalid(format!("invalid homepage URL {s:?}")));
        }
        Some(s.to_string())
    } else {
        None
    };

    let mut signing_keys = Vec::new();
    if let Some(skv) = obj.get("signingKeys") {
        let ska = skv
            .as_array()
            .ok_or_else(|| invalid("signingKeys must be an array".into()))?;
        if ska.len() > 64 {
            return Err(invalid("signingKeys exceeds 64 entries".into()));
        }
        for item in ska {
            let ko = item
                .as_object()
                .ok_or_else(|| invalid("signingKeys item must be an object".into()))?;
            for k in ko.keys() {
                if !matches!(
                    k.as_str(),
                    "keyId" | "publicKey" | "name" | "status" | "revokedAt"
                ) {
                    return Err(invalid(format!("unknown signingKeys field {k:?}")));
                }
            }
            let kid = require_str_idx(ko, "keyId")?;
            if !is_valid_key_id(kid) {
                return Err(invalid(format!("invalid signingKeys.keyId {kid:?}")));
            }
            let pk = require_str_idx(ko, "publicKey")?;
            parse_public_key_b64(pk).map_err(|e| invalid(format!("signingKeys.publicKey: {e}")))?;
            let status_str = require_str_idx(ko, "status")?;
            let status = match status_str {
                "active" => SigningKeyStatus::Active,
                "revoked" => SigningKeyStatus::Revoked,
                _ => return Err(invalid(format!("invalid signingKeys.status {status_str:?}"))),
            };
            let name = if let Some(nv) = ko.get("name") {
                let s = nv
                    .as_str()
                    .ok_or_else(|| invalid("signingKeys.name must be string".into()))?;
                if s.chars().count() > 80 {
                    return Err(invalid("signingKeys.name exceeds 80 chars".into()));
                }
                Some(s.to_string())
            } else {
                None
            };
            let revoked_at = if let Some(rv) = ko.get("revokedAt") {
                let s = rv
                    .as_str()
                    .ok_or_else(|| invalid("signingKeys.revokedAt must be string".into()))?;
                if !is_valid_utc_timestamp(s) {
                    return Err(invalid(format!("invalid signingKeys.revokedAt {s:?}")));
                }
                Some(s.to_string())
            } else {
                None
            };
            signing_keys.push(RegistrySigningKey {
                key_id: kid.to_string(),
                public_key: pk.to_string(),
                name,
                status,
                revoked_at,
            });
        }
    }

    let plugins_arr = obj
        .get("plugins")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("missing or non-array plugins".into()))?;
    if plugins_arr.len() > MAX_ENTRIES {
        return Err(invalid("plugins array exceeds 4096 entries".into()));
    }

    let mut plugins = Vec::with_capacity(plugins_arr.len());
    let mut seen_id_ver: BTreeSet<(String, String)> = BTreeSet::new();

    for (idx_i, pv) in plugins_arr.iter().enumerate() {
        let po = pv
            .as_object()
            .ok_or_else(|| invalid(format!("plugins[{idx_i}] must be an object")))?;
        const ENTRY_KEYS: &[&str] = &[
            "id",
            "name",
            "version",
            "apiVersion",
            "kind",
            "platforms",
            "targets",
            "summary",
            "description",
            "author",
            "license",
            "homepage",
            "permissions",
            "downloadUrl",
            "sha256",
            "size",
            "keyId",
            "publishedAt",
            "minDesktopVersion",
            "minServerVersion",
            "yanked",
        ];
        for k in po.keys() {
            if !ENTRY_KEYS.contains(&k.as_str()) {
                return Err(invalid(format!(
                    "plugins[{idx_i}] unknown field {k:?}"
                )));
            }
        }

        let id = require_str_idx(po, "id")?;
        if !is_valid_v1_plugin_id(id) {
            return Err(invalid(format!("plugins[{idx_i}] invalid id {id:?}")));
        }
        let name = require_str_idx(po, "name")?;
        let nl = name.chars().count();
        if nl == 0 || nl > 80 {
            return Err(invalid(format!("plugins[{idx_i}] name must be 1..=80 chars")));
        }
        let version = require_str_idx(po, "version")?;
        if SemVer::parse(version).is_none() {
            return Err(invalid(format!(
                "plugins[{idx_i}] invalid semver {version:?}"
            )));
        }
        let api_val = po
            .get("apiVersion")
            .ok_or_else(|| invalid(format!("plugins[{idx_i}] missing apiVersion")))?;
        let api_i = require_int_idx(api_val, "apiVersion")?;
        if !matches!(api_i, 1 | 2) {
            return Err(invalid(format!(
                "plugins[{idx_i}] apiVersion must be 1 or 2"
            )));
        }
        let kind_str = require_str_idx(po, "kind")?;
        let kind = PluginKind::from_str_checked(kind_str).ok_or_else(|| {
            invalid(format!("plugins[{idx_i}] unsupported kind {kind_str:?}"))
        })?;

        let plats_arr = po
            .get("platforms")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid(format!("plugins[{idx_i}] missing platforms")))?;
        if plats_arr.is_empty() || plats_arr.len() > 4 {
            return Err(invalid(format!(
                "plugins[{idx_i}] platforms must have 1..=4 items"
            )));
        }
        let mut platforms = Vec::with_capacity(plats_arr.len());
        let mut seen_p = BTreeSet::new();
        for item in plats_arr {
            let s = item
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}] platform must be string")))?;
            let p = PluginPlatform::from_str_checked(s)
                .ok_or_else(|| invalid(format!("plugins[{idx_i}] invalid platform {s:?}")))?;
            if !seen_p.insert(p) {
                return Err(invalid(format!("plugins[{idx_i}] duplicate platform {s:?}")));
            }
            platforms.push(p);
        }

        let targets = if let Some(tv) = po.get("targets") {
            let ta = tv
                .as_array()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}] targets must be array")))?;
            if ta.is_empty() {
                return Err(invalid(format!(
                    "plugins[{idx_i}] targets must not be empty"
                )));
            }
            let mut out = Vec::with_capacity(ta.len());
            let mut seen_t = BTreeSet::new();
            for item in ta {
                let s = item
                    .as_str()
                    .ok_or_else(|| invalid(format!("plugins[{idx_i}] target must be string")))?;
                if !is_valid_target_key(s) {
                    return Err(invalid(format!(
                        "plugins[{idx_i}] invalid target {s:?}"
                    )));
                }
                if !seen_t.insert(s) {
                    return Err(invalid(format!(
                        "plugins[{idx_i}] duplicate target {s:?}"
                    )));
                }
                out.push(s.to_string());
            }
            Some(out)
        } else {
            None
        };

        let read_opt_str = |field: &str, max_len: usize| -> Result<Option<String>, PluginError> {
            let Some(v) = po.get(field) else {
                return Ok(None);
            };
            let s = v
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].{field} must be string")))?;
            if s.chars().count() > max_len {
                return Err(invalid(format!(
                    "plugins[{idx_i}].{field} exceeds {max_len} chars"
                )));
            }
            Ok(Some(s.to_string()))
        };

        let summary = read_opt_str("summary", 200)?;
        let description = read_opt_str("description", 1000)?;
        let author = read_opt_str("author", 80)?;
        let license = read_opt_str("license", 128)?;
        let entry_homepage = if let Some(h) = po.get("homepage") {
            let s = h
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].homepage must be string")))?;
            if !is_valid_http_or_https_url(s) {
                return Err(invalid(format!("plugins[{idx_i}].homepage invalid URL")));
            }
            Some(s.to_string())
        } else {
            None
        };

        let permissions = if let Some(perm_v) = po.get("permissions") {
            let pa = perm_v
                .as_array()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].permissions must be array")))?;
            let mut out = Vec::with_capacity(pa.len());
            let mut seen_perm = BTreeSet::new();
            for item in pa {
                let s = item
                    .as_str()
                    .ok_or_else(|| invalid(format!("plugins[{idx_i}].permissions item must be string")))?;
                if !seen_perm.insert(s) {
                    return Err(invalid(format!("plugins[{idx_i}] duplicate permission {s:?}")));
                }
                out.push(s.to_string());
            }
            Some(out)
        } else {
            None
        };

        let download_url = require_str_idx(po, "downloadUrl")?;
        if !is_valid_download_url_ref(download_url) {
            return Err(invalid(format!(
                "plugins[{idx_i}] invalid downloadUrl {download_url:?}"
            )));
        }
        let sha256 = require_str_idx(po, "sha256")?;
        if !is_valid_sha256_lower(sha256) {
            return Err(invalid(format!("plugins[{idx_i}] invalid sha256")));
        }
        let size_val = po
            .get("size")
            .ok_or_else(|| invalid(format!("plugins[{idx_i}] missing size")))?;
        let size_i = require_int_idx(size_val, "size")?;
        if size_i < 1 || (size_i as u64) > MAX_PACKAGE_BYTES {
            return Err(invalid(format!(
                "plugins[{idx_i}] size {size_i} out of 1..={MAX_PACKAGE_BYTES}"
            )));
        }
        let key_id = require_str_idx(po, "keyId")?;
        if !is_valid_key_id(key_id) {
            return Err(invalid(format!("plugins[{idx_i}] invalid keyId {key_id:?}")));
        }

        let published_at = if let Some(v) = po.get("publishedAt") {
            let s = v
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].publishedAt must be string")))?;
            if !is_valid_utc_timestamp(s) {
                return Err(invalid(format!("plugins[{idx_i}] invalid publishedAt")));
            }
            Some(s.to_string())
        } else {
            None
        };

        let min_desktop_version = if let Some(v) = po.get("minDesktopVersion") {
            let s = v
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].minDesktopVersion must be string")))?;
            if SemVer::parse(s).is_none() {
                return Err(invalid(format!("plugins[{idx_i}] invalid minDesktopVersion")));
            }
            Some(s.to_string())
        } else {
            None
        };

        let min_server_version = if let Some(v) = po.get("minServerVersion") {
            let s = v
                .as_str()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].minServerVersion must be string")))?;
            if SemVer::parse(s).is_none() {
                return Err(invalid(format!("plugins[{idx_i}] invalid minServerVersion")));
            }
            Some(s.to_string())
        } else {
            None
        };

        let yanked = if let Some(yv) = po.get("yanked") {
            yv.as_bool()
                .ok_or_else(|| invalid(format!("plugins[{idx_i}].yanked must be boolean")))?
        } else {
            false
        };

        // Semantic rules (§6.2)
        if !seen_id_ver.insert((id.to_string(), version.to_string())) {
            return Err(invalid(format!(
                "duplicate (id, version) = ({id:?}, {version:?})"
            )));
        }
        if kind == PluginKind::WebExtension && platforms != [PluginPlatform::Desktop] {
            return Err(invalid(format!(
                "plugins[{idx_i}]: web-extension must target desktop only"
            )));
        }
        if kind == PluginKind::Sidecar && targets.is_none() {
            return Err(invalid(format!(
                "plugins[{idx_i}]: sidecar entries must list targets"
            )));
        }
        if kind != PluginKind::Sidecar && targets.is_some() {
            return Err(invalid(format!(
                "plugins[{idx_i}]: targets is only valid for sidecar"
            )));
        }

        plugins.push(RegistryPluginEntry {
            id: id.to_string(),
            name: name.to_string(),
            version: version.to_string(),
            api_version: api_i as u32,
            kind,
            platforms,
            targets,
            summary,
            description,
            author,
            license,
            homepage: entry_homepage,
            permissions,
            download_url: download_url.to_string(),
            sha256: sha256.to_string(),
            size: size_i as u64,
            key_id: key_id.to_string(),
            published_at,
            min_desktop_version,
            min_server_version,
            yanked,
        });
    }

    Ok(RegistryIndex {
        schema_version: 1,
        registry_name: registry_name.to_string(),
        updated_at: updated_at.to_string(),
        homepage,
        signing_keys,
        plugins,
    })
}

// ---------------------------------------------------------------------------
// Per-registry-URL isolated cache (spec §6.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedIndexFile {
    registry_url: String,
    fetched_at: String,
    index_raw: String,
}

#[derive(Debug, Clone)]
pub struct CachedRegistryIndex {
    pub registry_url: String,
    pub fetched_at: String,
    pub index: RegistryIndex,
}

/// Disk cache storing one isolated JSON file per normalized registry URL hash
/// (`<cache_dir>/<sha256(url)>.json`). Switching servers switches URL and never
/// reads another registry's cache.
#[derive(Debug, Clone)]
pub struct RegistryCache {
    dir: PathBuf,
}

impl RegistryCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn default_dir() -> PathBuf {
        let cfg = config_store::config_path();
        match cfg.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("plugin_registry_cache"),
            _ => PathBuf::from("plugin_registry_cache"),
        }
    }

    pub fn default_user() -> Self {
        Self::new(Self::default_dir())
    }

    pub fn cache_key(registry_url: &str) -> String {
        hex::encode(Sha256::digest(registry_url.as_bytes()))
    }

    pub fn path_for(&self, registry_url: &str) -> PathBuf {
        self.dir.join(format!("{}.json", Self::cache_key(registry_url)))
    }

    /// Loads the cached index for `registry_url`, verifying URL equality and
    /// re-validating the cached `index.json` payload.
    pub fn load(&self, registry_url: &str) -> Option<CachedRegistryIndex> {
        let raw = fs::read_to_string(self.path_for(registry_url)).ok()?;
        let wrapper: CachedIndexFile = serde_json::from_str(&raw).ok()?;
        if wrapper.registry_url != registry_url {
            return None;
        }
        let index = parse_and_validate_index(wrapper.index_raw.as_bytes()).ok()?;
        Some(CachedRegistryIndex {
            registry_url: wrapper.registry_url,
            fetched_at: wrapper.fetched_at,
            index,
        })
    }

    /// Atomically persists a validated `index.json` for `registry_url`.
    /// Rejects `updatedAt` rollback (new < cached) without overwriting the
    /// existing cache (spec §6.3).
    pub fn save(
        &self,
        registry_url: &str,
        raw_index_bytes: &[u8],
        parsed: &RegistryIndex,
    ) -> Result<String, PluginError> {
        if let Some(existing) = self.load(registry_url) {
            // Fixed-width UTC `YYYY-MM-DDTHH:MM:SSZ` compares chronologically in ASCII order.
            if parsed.updated_at.as_str() < existing.index.updated_at.as_str() {
                return Err(PluginError::new(
                    PluginErrorCode::PluginRegistryIndexInvalid,
                    format!(
                        "registry updatedAt rolled back ({} < {})",
                        parsed.updated_at, existing.index.updated_at
                    ),
                ));
            }
        }
        let raw_str = std::str::from_utf8(raw_index_bytes).map_err(|_| {
            PluginError::new(
                PluginErrorCode::PluginRegistryIndexInvalid,
                "index.json is not UTF-8",
            )
        })?;
        let fetched_at = utc_now_rfc3339();
        let wrapper = CachedIndexFile {
            registry_url: registry_url.to_string(),
            fetched_at: fetched_at.clone(),
            index_raw: raw_str.to_string(),
        };
        let encoded = serde_json::to_vec_pretty(&wrapper).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginRegistryIndexInvalid,
                format!("failed to encode cache entry: {e}"),
            )
        })?;
        fs::create_dir_all(&self.dir).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginRegistryUnavailable,
                format!("failed to create cache dir: {e}"),
            )
        })?;
        let target = self.path_for(registry_url);
        let mut rand_bytes = [0u8; 8];
        if getrandom::getrandom(&mut rand_bytes).is_err() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            rand_bytes = (nanos as u64).to_le_bytes();
        }
        let tmp = target.with_extension(format!("json.tmp-{}", hex::encode(rand_bytes)));
        fs::write(&tmp, &encoded).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginRegistryUnavailable,
                format!("failed to write cache temp file: {e}"),
            )
        })?;
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            fs::write(&target, &encoded).map_err(|e2| {
                PluginError::new(
                    PluginErrorCode::PluginRegistryUnavailable,
                    format!("failed to persist cache file: {e} / {e2}"),
                )
            })?;
        }
        Ok(fetched_at)
    }
}

// ---------------------------------------------------------------------------
// Async HTTP client: index fetch + `.rhplugin` download (spec §6.2–§6.3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FetchIndexOutcome {
    pub registry_url: String,
    pub index: RegistryIndex,
    pub fetched_at: String,
    /// True when the remote registry was unreachable and a prior cache for the
    /// same registry URL was returned as fallback.
    pub stale: bool,
    pub stale_reason: Option<String>,
}

fn build_http_client(
    connect_timeout: Duration,
    total_timeout: Duration,
    dev_mode: bool,
) -> Result<reqwest::Client, PluginError> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        // `attempt.previous()` already contains the current redirect's origin chain
        // (1 on first redirect, 3 on third redirect, 4 on fourth redirect).
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error(format!("too many redirects (limit {MAX_REDIRECTS})"));
        }
        let target = attempt.url();
        let had_https = attempt.previous().iter().any(|u| u.scheme() == "https");
        if had_https && target.scheme() != "https" {
            return attempt.error("HTTPS to HTTP redirect downgrade is forbidden");
        }
        if let Err(err) = validate_registry_url(target.as_str(), dev_mode) {
            return attempt.error(err.detail);
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(total_timeout)
        .redirect(policy)
        .build()
        .map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginRegistryUnavailable,
                format!("failed to initialize HTTP client: {e}"),
            )
        })
}

async fn read_body_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
    too_large_code: PluginErrorCode,
    io_code: PluginErrorCode,
) -> Result<Vec<u8>, PluginError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(PluginError::new(
                too_large_code,
                format!("response Content-Length {len} exceeds limit of {max_bytes} bytes"),
            ));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| PluginError::new(io_code, format!("failed reading response body: {e}")))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(PluginError::new(
                too_large_code,
                format!("response body exceeds limit of {max_bytes} bytes"),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Fetches and validates `index.json` for `registry_url` with isolated caching.
///
/// - Invalid URL -> `PLUGIN_REGISTRY_URL_INVALID`
/// - Network / timeout / non-2xx -> returns stale cache for that exact URL if
///   available, otherwise `PLUGIN_REGISTRY_UNAVAILABLE`
/// - Invalid schema/semantics or `updatedAt` rollback -> returns
///   `PLUGIN_REGISTRY_SCHEMA_UNSUPPORTED` / `PLUGIN_REGISTRY_INDEX_INVALID`
///   and **never** overwrites an existing valid cache.
pub async fn fetch_registry_index(
    registry_url: &str,
    cache: &RegistryCache,
    dev_mode: bool,
) -> Result<FetchIndexOutcome, PluginError> {
    let normalized = validate_registry_url(registry_url, dev_mode)?;
    let client = build_http_client(INDEX_FETCH_TIMEOUT, INDEX_FETCH_TIMEOUT, dev_mode)?;

    let fetch_res = client.get(&normalized).send().await;
    let resp = match fetch_res {
        Ok(r) => r,
        Err(e) => {
            let reason = format!("registry request failed: {e}");
            if let Some(cached) = cache.load(&normalized) {
                return Ok(FetchIndexOutcome {
                    registry_url: normalized,
                    index: cached.index,
                    fetched_at: cached.fetched_at,
                    stale: true,
                    stale_reason: Some(reason),
                });
            }
            return Err(PluginError::new(
                PluginErrorCode::PluginRegistryUnavailable,
                reason,
            ));
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let reason = format!("registry returned HTTP {}", status.as_u16());
        if let Some(cached) = cache.load(&normalized) {
            return Ok(FetchIndexOutcome {
                registry_url: normalized,
                index: cached.index,
                fetched_at: cached.fetched_at,
                stale: true,
                stale_reason: Some(reason),
            });
        }
        return Err(PluginError::new(
            PluginErrorCode::PluginRegistryUnavailable,
            reason,
        ));
    }

    let bytes = match read_body_limited(
        resp,
        MAX_INDEX_BYTES,
        PluginErrorCode::PluginRegistryIndexInvalid,
        PluginErrorCode::PluginRegistryUnavailable,
    )
    .await
    {
        Ok(b) => b,
        Err(err) if err.code == PluginErrorCode::PluginRegistryUnavailable => {
            if let Some(cached) = cache.load(&normalized) {
                return Ok(FetchIndexOutcome {
                    registry_url: normalized,
                    index: cached.index,
                    fetched_at: cached.fetched_at,
                    stale: true,
                    stale_reason: Some(err.detail),
                });
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    let index = parse_and_validate_index(&bytes)?;
    let fetched_at = cache.save(&normalized, &bytes, &index)?;
    Ok(FetchIndexOutcome {
        registry_url: normalized,
        index,
        fetched_at,
        stale: false,
        stale_reason: None,
    })
}

/// Downloads a `.rhplugin` package from an already-validated resolved URL,
/// enforcing:
/// - transport security (`validate_registry_url`, no remote `http://` unless `dev_mode`)
/// - max 3 redirects & redirect security (no `https -> http` downgrade)
/// - 128 MiB streaming size cap (`PLUGIN_PACKAGE_TOO_LARGE`)
/// - whole-file `size` and `sha256` verification BEFORE returning bytes for ZIP
///   inspection (`PLUGIN_HASH_MISMATCH`, spec §4.5 #1).
pub async fn download_verified_bytes(
    resolved_url: &str,
    expected_size: u64,
    expected_sha256: &str,
    dev_mode: bool,
) -> Result<Vec<u8>, PluginError> {
    if expected_size == 0 || expected_size > MAX_PACKAGE_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::PluginPackageTooLarge,
            format!("declared package size {expected_size} exceeds 128 MiB"),
        ));
    }
    if !is_valid_sha256_lower(expected_sha256) {
        return Err(PluginError::new(
            PluginErrorCode::PluginHashMismatch,
            "expected sha256 must be 64 lowercase hex characters",
        ));
    }
    let validated_url = validate_registry_url(resolved_url, dev_mode)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginDownloadFailed, e.detail))?;
    let client = build_http_client(PACKAGE_CONNECT_TIMEOUT, PACKAGE_DOWNLOAD_TIMEOUT, dev_mode)?;
    let resp = client.get(&validated_url).send().await.map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            format!("failed to download package: {e}"),
        )
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            format!("package download returned HTTP {}", status.as_u16()),
        ));
    }
    let bytes = read_body_limited(
        resp,
        MAX_PACKAGE_BYTES as usize,
        PluginErrorCode::PluginPackageTooLarge,
        PluginErrorCode::PluginDownloadFailed,
    )
    .await?;

    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if (bytes.len() as u64) != expected_size || actual_sha != expected_sha256 {
        return Err(PluginError::new(
            PluginErrorCode::PluginHashMismatch,
            format!(
                "downloaded package mismatch: got size={} sha256={}, expected size={} sha256={}",
                bytes.len(),
                actual_sha,
                expected_size,
                expected_sha256
            ),
        ));
    }
    Ok(bytes)
}

/// Downloads a `.rhplugin` package from a registry entry, enforcing:
/// - `downloadUrl` resolution & transport policy (no https->http downgrade)
/// - max 3 redirects & redirect security
/// - 128 MiB streaming size cap (`PLUGIN_PACKAGE_TOO_LARGE`)
/// - whole-file `size` and `sha256` verification against `entry` BEFORE
///   returning bytes for ZIP inspection (`PLUGIN_HASH_MISMATCH`, spec §4.5 #1).
pub async fn download_plugin_package(
    index_url: &str,
    entry: &RegistryPluginEntry,
    dev_mode: bool,
) -> Result<Vec<u8>, PluginError> {
    if entry.size == 0 || entry.size > MAX_PACKAGE_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::PluginPackageTooLarge,
            format!("declared package size {} exceeds 128 MiB", entry.size),
        ));
    }
    let url = resolve_download_url(index_url, &entry.download_url, dev_mode)?;
    download_verified_bytes(&url, entry.size, &entry.sha256, dev_mode).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_url_rules_match_spec() {
        // Empty resolves to official default
        assert_eq!(
            validate_registry_url("", false).unwrap(),
            DEFAULT_OFFICIAL_REGISTRY_URL
        );
        assert_eq!(
            validate_registry_url("   ", false).unwrap(),
            DEFAULT_OFFICIAL_REGISTRY_URL
        );
        // HTTPS allowed
        assert!(validate_registry_url("https://plugins.example.com/index.json", false).is_ok());
        // Localhost & RFC1918 & ULA HTTP allowed without dev_mode
        for ok_http in [
            "http://localhost:8080/index.json",
            "http://127.0.0.1:9000/index.json",
            "http://[::1]:8080/index.json",
            "http://10.0.0.5/index.json",
            "http://172.16.4.2:8080/index.json",
            "http://192.168.1.20:8080/index.json",
            "http://[fd12:3456:789a::1]:8080/index.json",
        ] {
            assert!(
                validate_registry_url(ok_http, false).is_ok(),
                "expected {ok_http} to be allowed"
            );
        }
        // Remote plain HTTP rejected unless dev_mode
        let err = validate_registry_url("http://plugins.example.com/index.json", false).unwrap_err();
        assert_eq!(err.code, PluginErrorCode::PluginRegistryUrlInvalid);
        assert!(validate_registry_url("http://plugins.example.com/index.json", true).is_ok());

        // Always rejected even in dev_mode
        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/index.json",
            "javascript:alert(1)",
            "https://user:pass@example.com/index.json",
            "https://example.com/index.json#frag",
            "https://169.254.169.254/latest/meta-data",
            "http://169.254.169.254/index.json",
            "http://[::ffff:169.254.169.254]/index.json",
            "http://[fe80::1]/index.json",
            "http://0.0.0.0/index.json",
            "http://2852039166/index.json",
            "http://0x7f000001/index.json",
            "https://example.com:08080/index.json",
            "https://example.com/a\\b",
        ] {
            let e = validate_registry_url(bad, true).unwrap_err();
            assert_eq!(
                e.code,
                PluginErrorCode::PluginRegistryUrlInvalid,
                "expected {bad} to fail with PLUGIN_REGISTRY_URL_INVALID"
            );
        }
    }

    #[test]
    fn resolve_registry_badge_and_priority() {
        let off = resolve_registry(None, false).unwrap();
        assert!(off.is_official);
        assert_eq!(off.source_badge(), "官方插件库");

        let mut info = ServerInfo::default();
        info.plugin_registry_url = Some("https://plugins.myguild.org/index.json".to_string());
        let custom = resolve_registry(Some(&info), false).unwrap();
        assert!(!custom.is_official);
        assert_eq!(
            custom.source_badge(),
            "服务器自定义插件库 (plugins.myguild.org)"
        );
    }

    #[test]
    fn resolve_download_url_blocks_downgrade_and_bad_schemes() {
        let base = "https://plugins.example.com/v2/index.json";
        assert_eq!(
            resolve_download_url(base, "plugins/a/0.1.0/a-0.1.0.rhplugin", false).unwrap(),
            "https://plugins.example.com/v2/plugins/a/0.1.0/a-0.1.0.rhplugin"
        );
        // https -> http downgrade rejected even in dev mode
        assert!(resolve_download_url(base, "http://plugins.example.com/a.rhplugin", true).is_err());
        // protocol-relative & non-http schemes rejected
        assert!(resolve_download_url(base, "//evil.com/a.rhplugin", true).is_err());
        assert!(resolve_download_url(base, "file:///tmp/a.rhplugin", true).is_err());
        assert!(resolve_download_url(base, "javascript:alert(1)", true).is_err());
    }

    #[test]
    fn cache_isolates_by_registry_url_and_blocks_rollback() {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-reg-cache-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let cache = RegistryCache::new(dir.clone());

        let idx_a = br#"{"schemaVersion":1,"registryName":"Reg A","updatedAt":"2026-12-23T12:00:00Z","plugins":[]}"#;
        let idx_b = br#"{"schemaVersion":1,"registryName":"Reg B","updatedAt":"2026-12-23T12:00:00Z","plugins":[]}"#;
        let idx_a_old = br#"{"schemaVersion":1,"registryName":"Reg A Old","updatedAt":"2026-12-22T12:00:00Z","plugins":[]}"#;

        let url_a = "https://a.example.com/index.json";
        let url_b = "https://b.example.com/index.json";

        let pa = parse_and_validate_index(idx_a).unwrap();
        let pb = parse_and_validate_index(idx_b).unwrap();
        cache.save(url_a, idx_a, &pa).unwrap();
        cache.save(url_b, idx_b, &pb).unwrap();

        assert_eq!(cache.load(url_a).unwrap().index.registry_name, "Reg A");
        assert_eq!(cache.load(url_b).unwrap().index.registry_name, "Reg B");
        assert!(cache.load("https://c.example.com/index.json").is_none());

        // Rollback rejected and original cache preserved
        let pa_old = parse_and_validate_index(idx_a_old).unwrap();
        let err = cache.save(url_a, idx_a_old, &pa_old).unwrap_err();
        assert_eq!(err.code, PluginErrorCode::PluginRegistryIndexInvalid);
        assert_eq!(cache.load(url_a).unwrap().index.registry_name, "Reg A");

        let _ = fs::remove_dir_all(&dir);
    }
}
