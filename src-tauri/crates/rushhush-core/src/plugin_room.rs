//! Channel-level `roomPlugins` validation, on-demand package resolution &
//! verification, declaration consistency checks (`PLUGIN_ROOM_DECLARATION_MISMATCH`),
//! and persistent `(serverOrigin, pluginId)` trust management.
//!
//! Normative text:
//! - `rushhush-docs/specs/plugin-bridge-sdk.md` §8–§9
//! - `rushhush-docs/specs/schemas/plugin-room-plugins.schema.json`
//!
//! Security invariants:
//! - **Zero prefetch / zero silent execution**: receiving `Channel.roomPlugins`
//!   NEVER downloads, unpacks, verifies, or executes any plugin. Everything runs
//!   exclusively on explicit user click.
//! - **Defensive filtering**: non-`web-extension` entries (`sidecar`, `wasm`,
//!   `audio-dsp`, etc.), executable fields (`entrypoint`/`entrypoints`), and
//!   malformed schema entries are ignored and logged with a warning.
//! - **Declaration consistency**: verified signed `manifest.json` & signature
//!   MUST match the `RoomPlugin` declaration (`id`, `version`, `kind`,
//!   `platforms == ["desktop"]`, `permissions` when declared, `keyId` when
//!   declared) or fail with `PLUGIN_ROOM_DECLARATION_MISMATCH`.
//! - **Per-server trust isolation & mandatory re-prompt**: trust records are
//!   keyed by `(serverOrigin, pluginId)` (or `("local", pluginId)` for
//!   user-installed `web-extension`s) and MUST re-prompt on first open,
//!   permission upgrade, signer `keyId` change, signature status downgrade, or
//!   package source change.
//! - **UI-framework agnostic**: zero `wry`, `tao`, or `iced` dependencies.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::api_client::{Channel, RoomPlugin, ServerInfo, ROOM_PLUGIN_KIND_WEB_EXTENSION};
use crate::config_store;
use crate::plugin_bridge::{
    extract_origin, BRIDGE_EXPOSED_PERMISSIONS, BRIDGE_UNEXPOSED_PERMISSIONS,
};
use crate::plugin_manifest::user_plugins_dir;
use crate::plugin_package::{
    is_valid_sha256_lower, is_valid_v2_plugin_id, verify_package, IndexEntryCheck,
    NormalizedManifest, PluginError, PluginErrorCode, PluginKind, PluginPackageManager,
    PluginPlatform, SemVer, SignatureStatus, VerifiedInstalledPackage, VerifiedPackage,
    VerifyOptions, MAX_PACKAGE_BYTES,
};
use crate::plugin_registry::{
    self, RegistryCache, RegistryIndex, RegistrySourceKind,
};
use crate::plugin_trust::{is_valid_key_id, official_trusted_keys, utc_now_rfc3339, TrustStore};

/// Maximum number of `roomPlugins` entries permitted on a single channel (spec §8.1).
pub const MAX_ROOM_PLUGINS: usize = 8;
/// Maximum character length of untrusted admin `note` (spec §8.1).
pub const MAX_ROOM_PLUGIN_NOTE_CHARS: usize = 200;
/// Maximum character length of `RoomPlugin.downloadUrl` (schema).
pub const MAX_ROOM_PLUGIN_DOWNLOAD_URL_LEN: usize = 1024;
/// Canonical `serverOrigin` placeholder used for user-installed `web-extension`
/// trust records (spec §9.3).
pub const LOCAL_SERVER_ORIGIN: &str = "local";

// ---------------------------------------------------------------------------
// Permission metadata & risk classification (spec §9.1)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PermissionRisk {
    Low,
    Medium,
    High,
}

impl PermissionRisk {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Low => "低风险",
            Self::Medium => "中风险",
            Self::High => "高风险",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionInfo {
    pub id: &'static str,
    pub description_zh: &'static str,
    pub risk: PermissionRisk,
}

/// Returns the normative risk level and localized description for a Bridge
/// permission (spec §9.1).
pub fn permission_info(perm: &str) -> PermissionInfo {
    match perm {
        "net.http" => PermissionInfo {
            id: "net.http",
            description_zh: "代表你访问互联网上的 HTTPS 服务",
            risk: PermissionRisk::High,
        },
        "message.send" => PermissionInfo {
            id: "message.send",
            description_zh: "以你的身份在本频道发送消息",
            risk: PermissionRisk::High,
        },
        "message.read" => PermissionInfo {
            id: "message.read",
            description_zh: "读取本频道的聊天消息",
            risk: PermissionRisk::Medium,
        },
        "voice.state" => PermissionInfo {
            id: "voice.state",
            description_zh: "查看语音频道成员、静音状态与谁在说话",
            risk: PermissionRisk::Medium,
        },
        "channel.read" => PermissionInfo {
            id: "channel.read",
            description_zh: "查看频道列表与当前频道信息",
            risk: PermissionRisk::Low,
        },
        "storage.kv" => PermissionInfo {
            id: "storage.kv",
            description_zh: "在本机保存少量插件数据",
            risk: PermissionRisk::Low,
        },
        "ui.slots" => PermissionInfo {
            id: "ui.slots",
            description_zh: "在语音底座 / 菜单中显示入口与提示",
            risk: PermissionRisk::Low,
        },
        _ => PermissionInfo {
            id: "unknown",
            description_zh: "未知扩展权限（请谨慎授权）",
            risk: PermissionRisk::High,
        },
    }
}

/// Formats the signer fingerprint (`sha256:` + first 16 hex chars) and human
/// label for the trust modal (spec §9.1).
pub fn format_signer_display(
    key_id: Option<&str>,
    status: SignatureStatus,
) -> (String, &'static str) {
    match (status, key_id) {
        (SignatureStatus::Unsigned, _) | (_, None) => ("无".to_string(), "未签名"),
        (status, Some(kid)) => {
            let short = if let Some(hex_part) = kid.strip_prefix("sha256:") {
                let prefix_len = hex_part.len().min(16);
                format!("sha256:{}…", &hex_part[..prefix_len])
            } else {
                kid.to_string()
            };
            let label = match status {
                SignatureStatus::Verified => {
                    if official_trusted_keys().contains_key(kid) {
                        "官方"
                    } else {
                        "服务器提供的自定义公钥（已确认）"
                    }
                }
                SignatureStatus::Untrusted => "未受信公钥（开发者模式）",
                SignatureStatus::Unsigned => "未签名",
            };
            (short, label)
        }
    }
}

// ---------------------------------------------------------------------------
// Schema validation & defensive filtering (spec §8.1, §8.4 #2)
// ---------------------------------------------------------------------------

/// Validates `RoomPlugin.downloadUrl` against the exact schema pattern:
/// `^(https?://[^\s/?#@\\\x00-\x1F\x7F]+(?:[/?][^\s#\\\x00-\x1F\x7F]*)?|/(?!/)[^\s#\\\x00-\x1F\x7F]*)$`
/// with `maxLength: 1024`.
pub fn is_valid_room_plugin_download_url(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().count() > MAX_ROOM_PLUGIN_DOWNLOAD_URL_LEN {
        return false;
    }
    let has_forbidden_tail_char = |s: &str| {
        s.chars().any(|c| {
            c.is_whitespace() || matches!(c, '#' | '\\') || (c as u32) <= 0x1F || (c as u32) == 0x7F
        })
    };

    if let Some(rest) = raw.strip_prefix('/') {
        // Relative to server origin: must NOT start with "//" (protocol-relative).
        if rest.starts_with('/') {
            return false;
        }
        return !has_forbidden_tail_char(rest);
    }

    let rest = if let Some(r) = raw.strip_prefix("https://") {
        r
    } else if let Some(r) = raw.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split];
    let tail = &rest[split..];
    if authority.is_empty() {
        return false;
    }
    if authority.chars().any(|c| {
        c.is_whitespace()
            || matches!(c, '/' | '?' | '#' | '@' | '\\')
            || (c as u32) <= 0x1F
            || (c as u32) == 0x7F
    }) {
        return false;
    }
    !has_forbidden_tail_char(tail)
}

/// Strictly validates a single `RoomPlugin` JSON object against
/// `specs/schemas/plugin-room-plugins.schema.json`.
pub fn validate_room_plugin_value(val: &Value) -> Result<RoomPlugin, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "roomPlugin entry must be a JSON object".to_string())?;

    // Check kind first so non-web-extension declarations get an explicit diagnostic.
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "roomPlugin is missing string field 'kind'".to_string())?;
    if kind != ROOM_PLUGIN_KIND_WEB_EXTENSION {
        return Err(format!(
            "roomPlugin kind {kind:?} is forbidden (only {:?} is allowed)",
            ROOM_PLUGIN_KIND_WEB_EXTENSION
        ));
    }

    const ALLOWED_KEYS: &[&str] = &[
        "id",
        "kind",
        "version",
        "permissions",
        "keyId",
        "downloadUrl",
        "sha256",
        "size",
        "note",
    ];
    for k in obj.keys() {
        if !ALLOWED_KEYS.contains(&k.as_str()) {
            return Err(format!("roomPlugin contains forbidden/unknown field {k:?}"));
        }
    }

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "roomPlugin is missing string field 'id'".to_string())?;
    if !is_valid_v2_plugin_id(id) {
        return Err(format!("roomPlugin has invalid id {id:?}"));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| "roomPlugin is missing string field 'version'".to_string())?;
    if SemVer::parse(version).is_none() {
        return Err(format!("roomPlugin {id:?} has invalid exact SemVer {version:?}"));
    }

    // Preserve omitted (`None`) vs explicitly empty (`Some(vec![])`).
    let permissions = if let Some(pv) = obj.get("permissions") {
        let arr = pv
            .as_array()
            .ok_or_else(|| format!("roomPlugin {id:?} 'permissions' must be an array"))?;
        if arr.len() > BRIDGE_EXPOSED_PERMISSIONS.len() {
            return Err(format!("roomPlugin {id:?} has too many permissions"));
        }
        let mut out = Vec::with_capacity(arr.len());
        let mut seen = BTreeSet::new();
        for item in arr {
            let p = item
                .as_str()
                .ok_or_else(|| format!("roomPlugin {id:?} permission must be a string"))?;
            if !BRIDGE_EXPOSED_PERMISSIONS.contains(&p) {
                return Err(format!(
                    "roomPlugin {id:?} declares forbidden or unknown permission {p:?}"
                ));
            }
            if !seen.insert(p) {
                return Err(format!("roomPlugin {id:?} has duplicate permission {p:?}"));
            }
            out.push(p.to_string());
        }
        Some(out)
    } else {
        None
    };

    let key_id = if let Some(kv) = obj.get("keyId") {
        let s = kv
            .as_str()
            .ok_or_else(|| format!("roomPlugin {id:?} 'keyId' must be a string"))?;
        if !is_valid_key_id(s) {
            return Err(format!("roomPlugin {id:?} has invalid keyId {s:?}"));
        }
        Some(s.to_string())
    } else {
        None
    };

    let download_url = if let Some(dv) = obj.get("downloadUrl") {
        let s = dv
            .as_str()
            .ok_or_else(|| format!("roomPlugin {id:?} 'downloadUrl' must be a string"))?;
        if !is_valid_room_plugin_download_url(s) {
            return Err(format!("roomPlugin {id:?} has invalid downloadUrl {s:?}"));
        }
        Some(s.to_string())
    } else {
        None
    };

    let sha256 = if let Some(sv) = obj.get("sha256") {
        let s = sv
            .as_str()
            .ok_or_else(|| format!("roomPlugin {id:?} 'sha256' must be a string"))?;
        if !is_valid_sha256_lower(s) {
            return Err(format!("roomPlugin {id:?} has invalid sha256"));
        }
        Some(s.to_string())
    } else {
        None
    };

    let size = if let Some(szv) = obj.get("size") {
        let n = szv
            .as_u64()
            .filter(|_| szv.is_u64())
            .ok_or_else(|| format!("roomPlugin {id:?} 'size' must be a positive integer"))?;
        if n == 0 || n > MAX_PACKAGE_BYTES {
            return Err(format!(
                "roomPlugin {id:?} size {n} out of range 1..={MAX_PACKAGE_BYTES}"
            ));
        }
        Some(n)
    } else {
        None
    };

    if download_url.is_some() && (sha256.is_none() || size.is_none()) {
        return Err(format!(
            "roomPlugin {id:?} with downloadUrl must also declare sha256 and size"
        ));
    }

    let note = if let Some(nv) = obj.get("note") {
        let s = nv
            .as_str()
            .ok_or_else(|| format!("roomPlugin {id:?} 'note' must be a string"))?;
        if s.chars().count() > MAX_ROOM_PLUGIN_NOTE_CHARS {
            return Err(format!(
                "roomPlugin {id:?} note exceeds {MAX_ROOM_PLUGIN_NOTE_CHARS} chars"
            ));
        }
        Some(s.to_string())
    } else {
        None
    };

    Ok(RoomPlugin {
        id: id.to_string(),
        kind: kind.to_string(),
        version: version.to_string(),
        permissions,
        key_id,
        download_url,
        sha256,
        size,
        note,
    })
}

/// Strictly validates an entire `Channel.roomPlugins` JSON value against
/// `specs/schemas/plugin-room-plugins.schema.json` + duplicate-`id` semantic rule.
pub fn validate_room_plugins_json(val: &Value) -> Result<Vec<RoomPlugin>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| "roomPlugins must be a JSON array".to_string())?;
    if arr.len() > MAX_ROOM_PLUGINS {
        return Err(format!(
            "roomPlugins exceeds maximum of {MAX_ROOM_PLUGINS} entries"
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen_ids = BTreeSet::new();
    for (idx, item) in arr.iter().enumerate() {
        let parsed =
            validate_room_plugin_value(item).map_err(|e| format!("roomPlugins[{idx}]: {e}"))?;
        if !seen_ids.insert(parsed.id.clone()) {
            return Err(format!(
                "roomPlugins[{idx}]: duplicate plugin id {:?}",
                parsed.id
            ));
        }
        out.push(parsed);
    }
    Ok(out)
}

/// Defensively filters raw `roomPlugins` entries received from a server:
/// valid `web-extension` declarations are kept in original order (up to
/// [`MAX_ROOM_PLUGINS`], deduplicated by `id`), while non-`web-extension` or
/// malformed entries are discarded and reported as warnings (spec §8.4 #2).
pub fn filter_room_plugin_values(items: &[Value]) -> (Vec<RoomPlugin>, Vec<String>) {
    let mut valid = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for (idx, item) in items.iter().enumerate() {
        if valid.len() >= MAX_ROOM_PLUGINS {
            warnings.push(format!(
                "roomPlugins[{idx}]: ignored because channel already has {MAX_ROOM_PLUGINS} valid entries"
            ));
            continue;
        }
        match validate_room_plugin_value(item) {
            Ok(rp) => {
                if !seen_ids.insert(rp.id.clone()) {
                    warnings.push(format!(
                        "roomPlugins[{idx}]: ignored duplicate plugin id {:?}",
                        rp.id
                    ));
                    continue;
                }
                valid.push(rp);
            }
            Err(reason) => {
                warnings.push(format!("roomPlugins[{idx}]: ignored ({reason})"));
            }
        }
    }

    (valid, warnings)
}

/// Custom serde deserializer for `Channel.room_plugins`: never fails the parent
/// `Channel` or `session.snapshot` if a server sends non-`web-extension` or
/// malformed entries; instead logs a warning and drops invalid entries.
pub fn deserialize_channel_room_plugins<'de, D>(
    deserializer: D,
) -> Result<Vec<RoomPlugin>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    let Some(val) = opt else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = val.as_array() else {
        eprintln!("[room-plugins] WARN: ignoring non-array roomPlugins field from server");
        return Ok(Vec::new());
    };
    let (valid, warnings) = filter_room_plugin_values(items);
    for w in warnings {
        eprintln!("[room-plugins] WARN: {w}");
    }
    Ok(valid)
}

/// Returns the effective `roomPlugins` slice for a channel (always empty for
/// `category` channels per spec §8.2 #4).
pub fn effective_room_plugins(channel: &Channel) -> &[RoomPlugin] {
    if channel.kind == "category" {
        &[]
    } else {
        &channel.room_plugins
    }
}

/// Returns true if two `RoomPlugin` declarations for the same `id` differ in
/// version, signer pin, download URL, or SHA-256 (spec §8.3 "有新版本" badge).
pub fn room_plugin_decl_changed(opened: &RoomPlugin, latest: &RoomPlugin) -> bool {
    opened.version != latest.version
        || opened.key_id != latest.key_id
        || opened.download_url != latest.download_url
        || opened.sha256 != latest.sha256
}

// ---------------------------------------------------------------------------
// Server origin & package source normalization
// ---------------------------------------------------------------------------

/// Normalizes a server URL to its canonical `<scheme>://<host>[:<non-default-port>]`
/// origin (or preserves `"local"` for user-installed plugins).
pub fn normalize_server_origin(raw: &str) -> Result<String, PluginError> {
    let trimmed = raw.trim();
    if trimmed == LOCAL_SERVER_ORIGIN {
        return Ok(LOCAL_SERVER_ORIGIN.to_string());
    }
    let origin = extract_origin(trimmed).ok_or_else(|| {
        PluginError::new(
            PluginErrorCode::PluginRegistryUrlInvalid,
            format!("invalid server origin {raw:?}"),
        )
    })?;
    if !origin.starts_with("https://") && !origin.starts_with("http://") {
        return Err(PluginError::new(
            PluginErrorCode::PluginRegistryUrlInvalid,
            format!("server origin must use http(s): {raw:?}"),
        ));
    }
    Ok(origin)
}

/// Extracts `host[:port]` from a normalized server origin for monospace display
/// in the native trust confirmation dialog (spec §9.1).
pub fn display_server_host(server_origin: &str) -> String {
    if server_origin == LOCAL_SERVER_ORIGIN {
        return LOCAL_SERVER_ORIGIN.to_string();
    }
    if let Ok(u) = Url::parse(server_origin) {
        if let Some(host) = u.host_str() {
            return match u.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            };
        }
    }
    server_origin.to_string()
}

/// Classifies where a `web-extension` package was fetched from (spec §9.1 & §9.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PackageSource {
    OfficialRegistry {
        registry_url: String,
    },
    CustomRegistry {
        registry_url: String,
        host: String,
    },
    DirectDownload {
        origin: String,
        host: String,
        resolved_url: String,
    },
    LocalFile,
}

impl PackageSource {
    /// Canonical persistence key compared across opens (spec §9.3 & §9.4):
    /// - Official/Custom registry: `registry:<registry_url>`
    /// - Server-hosted direct download: `direct:<download_origin>`
    /// - User-installed local file: `local`
    pub fn canonical_key(&self) -> String {
        match self {
            Self::OfficialRegistry { registry_url } | Self::CustomRegistry { registry_url, .. } => {
                format!("registry:{registry_url}")
            }
            Self::DirectDownload { origin, .. } => format!("direct:{origin}"),
            Self::LocalFile => LOCAL_SERVER_ORIGIN.to_string(),
        }
    }

    /// Human-readable source label matching spec §9.1 verbatim.
    pub fn display_label(&self) -> String {
        match self {
            Self::OfficialRegistry { .. } => "官方插件库".to_string(),
            Self::CustomRegistry { host, .. } => format!("服务器自定义插件库 ({host})"),
            Self::DirectDownload { host, .. } => format!("服务器托管 ({host})"),
            Self::LocalFile => "本地文件".to_string(),
        }
    }

    /// Secondary monospace detail shown under the source label.
    pub fn display_detail(&self) -> String {
        match self {
            Self::OfficialRegistry { registry_url }
            | Self::CustomRegistry { registry_url, .. } => registry_url.clone(),
            Self::DirectDownload { resolved_url, .. } => resolved_url.clone(),
            Self::LocalFile => "本地已安装 .rhplugin".to_string(),
        }
    }

    /// Constructs a `PackageSource` for a user-installed V2 `web-extension` record.
    pub fn from_installed_registry_url(registry_url: Option<&str>) -> Self {
        let Some(raw) = registry_url.filter(|s| !s.trim().is_empty()) else {
            return Self::LocalFile;
        };
        if raw == plugin_registry::DEFAULT_OFFICIAL_REGISTRY_URL {
            Self::OfficialRegistry {
                registry_url: raw.to_string(),
            }
        } else {
            let host = display_server_host(raw);
            Self::CustomRegistry {
                registry_url: raw.to_string(),
                host,
            }
        }
    }
}

/// Resolves a `RoomPlugin.downloadUrl` against `server_url`, enforcing:
/// - schema pattern (`is_valid_room_plugin_download_url`)
/// - no `https -> http` downgrade relative to `server_url`
/// - `plugin_registry::validate_registry_url` transport & SSRF rules.
pub fn resolve_room_plugin_download_url(
    server_url: &str,
    download_url: &str,
    dev_mode: bool,
) -> Result<String, PluginError> {
    if !is_valid_room_plugin_download_url(download_url) {
        return Err(PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            format!("invalid roomPlugin downloadUrl {download_url:?}"),
        ));
    }
    let server_origin = normalize_server_origin(server_url).map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            format!("invalid server URL: {}", e.detail),
        )
    })?;
    let base = Url::parse(&server_origin).map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            format!("invalid server origin: {e}"),
        )
    })?;
    let joined = if download_url.starts_with('/') {
        let full = format!("{server_origin}{download_url}");
        Url::parse(&full).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginDownloadFailed,
                format!("failed to resolve relative downloadUrl: {e}"),
            )
        })?
    } else {
        Url::parse(download_url).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginDownloadFailed,
                format!("failed to parse absolute downloadUrl: {e}"),
            )
        })?
    };

    if base.scheme() == "https" && joined.scheme() == "http" {
        return Err(PluginError::new(
            PluginErrorCode::PluginDownloadFailed,
            "refusing https -> http downgrade in roomPlugin downloadUrl",
        ));
    }
    plugin_registry::validate_registry_url(joined.as_str(), dev_mode)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginDownloadFailed, e.detail))
}

// ---------------------------------------------------------------------------
// Declaration consistency verification (spec §8.4 #4)
// ---------------------------------------------------------------------------

fn check_declaration_fields(
    decl: &RoomPlugin,
    manifest: &NormalizedManifest,
    actual_key_id: Option<&str>,
) -> Result<(), PluginError> {
    // §4.1: web-extension manifests declaring sidecar-only permissions MUST fail
    // with PLUGIN_MANIFEST_INVALID.
    for perm in &manifest.permissions {
        if BRIDGE_UNEXPOSED_PERMISSIONS.contains(&perm.as_str()) {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                format!("permission {perm:?} is forbidden for kind=web-extension"),
            ));
        }
    }

    let mut mismatches = Vec::new();
    if manifest.kind != PluginKind::WebExtension {
        mismatches.push("kind");
    }
    if manifest.id != decl.id {
        mismatches.push("id");
    }
    if manifest.version != decl.version {
        mismatches.push("version");
    }
    if manifest.platforms != [PluginPlatform::Desktop] {
        mismatches.push("platforms");
    }
    if let Some(declared_perms) = &decl.permissions {
        let decl_set: BTreeSet<&str> = declared_perms.iter().map(String::as_str).collect();
        let man_set: BTreeSet<&str> = manifest.permissions.iter().map(String::as_str).collect();
        if decl_set != man_set {
            mismatches.push("permissions");
        }
    }
    if let Some(declared_kid) = &decl.key_id {
        if actual_key_id != Some(declared_kid.as_str()) {
            mismatches.push("keyId");
        }
    }

    if !mismatches.is_empty() {
        return Err(PluginError::new(
            PluginErrorCode::PluginRoomDeclarationMismatch,
            format!(
                "signed package differs from roomPlugins declaration: {}",
                mismatches.join(",")
            ),
        ));
    }
    Ok(())
}

/// Verifies that an in-memory verified `.rhplugin` package matches the server's
/// `RoomPlugin` declaration (spec §8.4 #4).
pub fn verify_room_plugin_declaration(
    decl: &RoomPlugin,
    verified: &VerifiedPackage,
) -> Result<(), PluginError> {
    check_declaration_fields(decl, &verified.manifest, verified.key_id.as_deref())
}

/// Verifies that a load-time re-verified cached `.rhplugin` package matches the
/// server's `RoomPlugin` declaration (spec §8.4 #4–#5).
pub fn verify_room_plugin_declaration_installed(
    decl: &RoomPlugin,
    installed: &VerifiedInstalledPackage,
) -> Result<(), PluginError> {
    check_declaration_fields(decl, &installed.manifest, installed.key_id.as_deref())
}

// ---------------------------------------------------------------------------
// Room plugin isolated package cache (spec §8.4 #5)
// ---------------------------------------------------------------------------

/// Isolated local cache for verified `roomPlugins` packages keyed by
/// `(packageSource, id, version, sha256)`, sharing `PluginPackageManager`'s
/// Step 15 atomic extraction and load-time re-verification without clobbering
/// user-installed packages.
#[derive(Debug, Clone)]
pub struct RoomPluginCache {
    root_dir: PathBuf,
}

impl RoomPluginCache {
    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    /// Default cache directory inside the local plugins directory (`.room-cache`
    /// has no top-level `manifest.json` or `current.json`, so it never collides
    /// with user-installed V1/V2 plugins).
    pub fn default_user() -> Self {
        Self::new(user_plugins_dir().join(".room-cache"))
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn cache_key(
        package_source_key: &str,
        plugin_id: &str,
        version: &str,
        package_sha256: &str,
    ) -> String {
        let material = format!("{package_source_key}\0{plugin_id}\0{version}\0{package_sha256}");
        hex::encode(Sha256::digest(material.as_bytes()))
    }

    fn slot_manager(&self, cache_key: &str) -> PluginPackageManager {
        PluginPackageManager::new(self.root_dir.join(cache_key))
    }

    /// Attempts load-time re-verification of an already cached room plugin.
    /// Returns `None` on cache miss; returns `Some(Ok(..))` or `Some(Err(..))`
    /// when a cached entry exists.
    pub fn try_load_cached(
        &self,
        cache_key: &str,
        plugin_id: &str,
        opts: &VerifyOptions,
    ) -> Option<Result<VerifiedInstalledPackage, PluginError>> {
        let mgr = self.slot_manager(cache_key);
        mgr.get_installed(plugin_id)?;
        Some(mgr.load_verified_package(plugin_id, opts))
    }

    /// Atomically extracts and load-time re-verifies a verified `.rhplugin`
    /// archive into the isolated room cache slot.
    pub fn install_verified_bytes(
        &self,
        cache_key: &str,
        bytes: &[u8],
        opts: &VerifyOptions,
        registry_url: Option<&str>,
        server_url: Option<&str>,
    ) -> Result<VerifiedInstalledPackage, PluginError> {
        let mgr = self.slot_manager(cache_key);
        let rec = mgr.verify_and_install(bytes, opts, registry_url, server_url, true)?;
        mgr.load_verified_package(&rec.id, opts)
    }
}

// ---------------------------------------------------------------------------
// On-demand preparation (click-only; ZERO prefetch before user click!)
// ---------------------------------------------------------------------------

/// Verified package payload held between click-time verification and final
/// window launch. When confirmation is required, `InMemory` ensures ZERO files
/// are unpacked to disk if the user clicks Deny (`PLUGIN_TRUST_DENIED`).
#[derive(Debug, Clone)]
pub enum PreparedPackagePayload {
    Cached(VerifiedInstalledPackage),
    InMemory {
        bytes: Vec<u8>,
        verified: VerifiedPackage,
        cache_key: String,
        registry_url: Option<String>,
        server_url: Option<String>,
        index_check: Option<IndexEntryCheck>,
    },
}

/// Output of [`prepare_room_plugin`]: fully verified package metadata + source
/// ready for [`RoomPluginTrustStore::evaluate`] and (if needed) the native trust
/// confirmation modal.
#[derive(Debug, Clone)]
pub struct PreparedRoomPlugin {
    pub server_origin: String,
    pub declaration: RoomPlugin,
    pub package_source: PackageSource,
    pub manifest: NormalizedManifest,
    pub signature_status: SignatureStatus,
    pub key_id: Option<String>,
    pub payload: PreparedPackagePayload,
}

impl PreparedRoomPlugin {
    /// Commits the verified package (if held in memory) into `room_cache` and
    /// returns a load-time re-verified [`VerifiedInstalledPackage`] ready for
    /// `WebExtWindowManager::open_plugin`.
    pub fn materialize_verified(
        self,
        room_cache: &RoomPluginCache,
        opts: &VerifyOptions,
    ) -> Result<VerifiedInstalledPackage, PluginError> {
        match self.payload {
            PreparedPackagePayload::Cached(installed) => {
                verify_room_plugin_declaration_installed(&self.declaration, &installed)?;
                Ok(installed)
            }
            PreparedPackagePayload::InMemory {
                bytes,
                cache_key,
                registry_url,
                server_url,
                index_check,
                ..
            } => {
                let mut install_opts = opts.clone();
                install_opts.index_entry = index_check;
                let installed = room_cache.install_verified_bytes(
                    &cache_key,
                    &bytes,
                    &install_opts,
                    registry_url.as_deref(),
                    server_url.as_deref(),
                )?;
                verify_room_plugin_declaration_installed(&self.declaration, &installed)?;
                Ok(installed)
            }
        }
    }
}

/// Resolves, downloads (if not cached), runs the full 15-step package verifier
/// (in-memory Steps 1–14), and enforces `roomPlugins` declaration consistency.
///
/// MUST ONLY be called in response to an explicit user click (never on
/// `session.snapshot`, `channel.created`, or `channel.updated`).
#[allow(clippy::too_many_arguments)]
pub async fn prepare_room_plugin(
    decl: &RoomPlugin,
    server_url: &str,
    server_info: Option<&ServerInfo>,
    cached_registry_index: Option<(&str, &RegistryIndex)>,
    registry_cache: &RegistryCache,
    room_cache: &RoomPluginCache,
    trust_store: &TrustStore,
    dev_mode: bool,
) -> Result<PreparedRoomPlugin, PluginError> {
    // Re-validate declaration defensively in case it was constructed programmatically.
    let decl_val = serde_json::to_value(decl).map_err(|e| {
        PluginError::new(
            PluginErrorCode::PluginRoomDeclarationMismatch,
            format!("failed to serialize roomPlugin declaration: {e}"),
        )
    })?;
    validate_room_plugin_value(&decl_val).map_err(|e| {
        PluginError::new(PluginErrorCode::PluginRoomDeclarationMismatch, e)
    })?;

    let server_origin = normalize_server_origin(server_url)?;
    let server_keys: &[String] = server_info
        .map(|s| s.plugin_trusted_keys.as_slice())
        .unwrap_or(&[]);

    if let Some(raw_download_url) = &decl.download_url {
        let expected_sha = decl.sha256.as_deref().ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginRoomDeclarationMismatch,
                "roomPlugin with downloadUrl is missing sha256",
            )
        })?;
        let expected_size = decl.size.ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginRoomDeclarationMismatch,
                "roomPlugin with downloadUrl is missing size",
            )
        })?;
        let resolved_url = resolve_room_plugin_download_url(server_url, raw_download_url, dev_mode)?;
        let dl_origin = extract_origin(&resolved_url).ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginDownloadFailed,
                "failed to extract downloadUrl origin",
            )
        })?;
        let dl_host = display_server_host(&dl_origin);
        let package_source = PackageSource::DirectDownload {
            origin: dl_origin,
            host: dl_host,
            resolved_url: resolved_url.clone(),
        };
        let index_revoked = cached_registry_index
            .map(|(_, idx)| idx.revoked_key_ids())
            .unwrap_or_default();
        let ks = trust_store.effective_keyset_for_server(
            Some(&server_origin),
            server_keys,
            &index_revoked,
        );
        if let Some(pinned_kid) = &decl.key_id {
            if ks.revoked_keys.contains(pinned_kid) {
                return Err(PluginError::new(
                    PluginErrorCode::PluginSignatureKeyRevoked,
                    format!("signing key {pinned_kid} has been revoked"),
                ));
            }
            if !dev_mode && !ks.trusted_keys.contains_key(pinned_kid) {
                let pending = trust_store.pending_server_keys(
                    &server_origin,
                    server_keys,
                    &index_revoked,
                );
                if let Some(pk) = pending.into_iter().find(|k| k.key_id == *pinned_kid) {
                    return Err(PluginError::untrusted(pk.key_id, pk.public_key));
                }
            }
        }
        let opts = VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, dev_mode);
        let cache_key = RoomPluginCache::cache_key(
            &package_source.canonical_key(),
            &decl.id,
            &decl.version,
            expected_sha,
        );

        let cache_for_load = room_cache.clone();
        let cache_key_for_load = cache_key.clone();
        let decl_id_for_load = decl.id.clone();
        let opts_for_load = opts.clone();
        let cached_opt = tokio::task::spawn_blocking(move || {
            cache_for_load.try_load_cached(&cache_key_for_load, &decl_id_for_load, &opts_for_load)
        })
        .await
        .map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("room plugin cache verify worker panicked: {e}"),
            )
        })?;

        if let Some(cached_res) = cached_opt {
            match cached_res {
                Ok(installed) if installed.record.package_sha256 == expected_sha => {
                    verify_room_plugin_declaration_installed(decl, &installed)?;
                    return Ok(PreparedRoomPlugin {
                        server_origin,
                        declaration: decl.clone(),
                        package_source,
                        manifest: installed.manifest.clone(),
                        signature_status: installed.signature_status,
                        key_id: installed.key_id.clone(),
                        payload: PreparedPackagePayload::Cached(installed),
                    });
                }
                Err(err)
                    if matches!(
                        err.code,
                        PluginErrorCode::PluginSignatureKeyRevoked
                            | PluginErrorCode::PluginSignatureUntrustedKey
                            | PluginErrorCode::PluginSignatureMissing
                    ) =>
                {
                    return Err(err);
                }
                _ => {
                    // Stale/corrupted cache entry: fall through to fresh download & verify.
                }
            }
        }

        let bytes = plugin_registry::download_verified_bytes(
            &resolved_url,
            expected_size,
            expected_sha,
            dev_mode,
        )
        .await?;
        let decl_for_verify = decl.clone();
        let (bytes, verified) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, VerifiedPackage), PluginError> {
            let verified = verify_package(&bytes, &opts)?;
            verify_room_plugin_declaration(&decl_for_verify, &verified)?;
            Ok((bytes, verified))
        })
        .await
        .map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("room plugin verify worker panicked: {e}"),
            )
        })??;

        let manifest = verified.manifest.clone();
        let signature_status = verified.signature_status;
        let key_id = verified.key_id.clone();
        Ok(PreparedRoomPlugin {
            server_origin: server_origin.clone(),
            declaration: decl.clone(),
            package_source,
            manifest,
            signature_status,
            key_id,
            payload: PreparedPackagePayload::InMemory {
                bytes,
                verified,
                cache_key,
                registry_url: None,
                server_url: Some(server_origin),
                index_check: None,
            },
        })
    } else {
        // Resolve exact (id, version) from effective plugin registry.
        let resolved_reg = plugin_registry::resolve_registry(server_info, dev_mode)?;
        let owned_index;
        let index: &RegistryIndex = match cached_registry_index {
            Some((url, idx))
                if url == resolved_reg.url
                    && idx
                        .plugins
                        .iter()
                        .any(|p| p.id == decl.id && p.version == decl.version) =>
            {
                idx
            }
            _ => {
                let outcome = plugin_registry::fetch_registry_index(
                    &resolved_reg.url,
                    registry_cache,
                    dev_mode,
                )
                .await?;
                owned_index = outcome.index;
                &owned_index
            }
        };

        let entry = index
            .plugins
            .iter()
            .find(|p| p.id == decl.id && p.version == decl.version)
            .ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::PluginNotFound,
                    format!(
                        "roomPlugin {}@{} not found in registry {}",
                        decl.id, decl.version, resolved_reg.url
                    ),
                )
            })?;
        if entry.yanked {
            return Err(PluginError::new(
                PluginErrorCode::PluginNotFound,
                format!("roomPlugin {}@{} has been yanked", decl.id, decl.version),
            ));
        }
        if entry.kind != PluginKind::WebExtension || entry.platforms != [PluginPlatform::Desktop] {
            return Err(PluginError::new(
                PluginErrorCode::PluginRoomDeclarationMismatch,
                format!(
                    "registry entry for {}@{} is not a desktop-only web-extension",
                    decl.id, decl.version
                ),
            ));
        }
        if let Some(decl_sha) = &decl.sha256 {
            if entry.sha256 != *decl_sha {
                return Err(PluginError::new(
                    PluginErrorCode::PluginRoomDeclarationMismatch,
                    "registry entry sha256 differs from roomPlugins declaration",
                ));
            }
        }
        if let Some(decl_size) = decl.size {
            if entry.size != decl_size {
                return Err(PluginError::new(
                    PluginErrorCode::PluginRoomDeclarationMismatch,
                    "registry entry size differs from roomPlugins declaration",
                ));
            }
        }

        let index_revoked = index.revoked_key_ids();
        let ks = trust_store.effective_keyset_for_server(
            Some(&server_origin),
            server_keys,
            &index_revoked,
        );

        // Spec §8.4 #3: If the entry is signed by an unconfirmed server key (and
        // not revoked / not dev_mode), fail fast with PluginSignatureUntrustedKey
        // BEFORE downloading so the UI can show docs#1 §4.2 key confirmation first.
        if ks.revoked_keys.contains(&entry.key_id) {
            return Err(PluginError::new(
                PluginErrorCode::PluginSignatureKeyRevoked,
                format!("signing key {} has been revoked", entry.key_id),
            ));
        }
        if !dev_mode && !ks.trusted_keys.contains_key(&entry.key_id) {
            let pending = trust_store.pending_server_keys(
                &server_origin,
                server_keys,
                &index_revoked,
            );
            if let Some(pk) = pending.into_iter().find(|k| k.key_id == entry.key_id) {
                return Err(PluginError::untrusted(pk.key_id, pk.public_key));
            }
        }

        let package_source = match &resolved_reg.kind {
            RegistrySourceKind::Official => PackageSource::OfficialRegistry {
                registry_url: resolved_reg.url.clone(),
            },
            RegistrySourceKind::Custom { host } => PackageSource::CustomRegistry {
                registry_url: resolved_reg.url.clone(),
                host: host.clone(),
            },
        };
        let index_check = entry.to_index_check();
        let mut opts = VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, dev_mode);
        opts.index_entry = Some(index_check.clone());

        let cache_key = RoomPluginCache::cache_key(
            &package_source.canonical_key(),
            &entry.id,
            &entry.version,
            &entry.sha256,
        );

        let cache_for_load = room_cache.clone();
        let cache_key_for_load = cache_key.clone();
        let decl_id_for_load = decl.id.clone();
        let opts_for_load = opts.clone();
        let cached_opt = tokio::task::spawn_blocking(move || {
            cache_for_load.try_load_cached(&cache_key_for_load, &decl_id_for_load, &opts_for_load)
        })
        .await
        .map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("room plugin cache verify worker panicked: {e}"),
            )
        })?;

        if let Some(cached_res) = cached_opt {
            match cached_res {
                Ok(installed)
                    if installed.record.package_sha256 == entry.sha256
                        && installed
                            .key_id
                            .as_deref()
                            .map(|k| k == entry.key_id)
                            .unwrap_or(dev_mode) =>
                {
                    verify_room_plugin_declaration_installed(decl, &installed)?;
                    return Ok(PreparedRoomPlugin {
                        server_origin,
                        declaration: decl.clone(),
                        package_source,
                        manifest: installed.manifest.clone(),
                        signature_status: installed.signature_status,
                        key_id: installed.key_id.clone(),
                        payload: PreparedPackagePayload::Cached(installed),
                    });
                }
                Err(err)
                    if matches!(
                        err.code,
                        PluginErrorCode::PluginSignatureKeyRevoked
                            | PluginErrorCode::PluginSignatureUntrustedKey
                            | PluginErrorCode::PluginSignatureMissing
                    ) =>
                {
                    return Err(err);
                }
                _ => {}
            }
        }

        let bytes =
            plugin_registry::download_plugin_package(&resolved_reg.url, entry, dev_mode).await?;
        let decl_for_verify = decl.clone();
        let (bytes, verified) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, VerifiedPackage), PluginError> {
            let verified = verify_package(&bytes, &opts)?;
            verify_room_plugin_declaration(&decl_for_verify, &verified)?;
            Ok((bytes, verified))
        })
        .await
        .map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("room plugin verify worker panicked: {e}"),
            )
        })??;

        let manifest = verified.manifest.clone();
        let signature_status = verified.signature_status;
        let key_id = verified.key_id.clone();
        Ok(PreparedRoomPlugin {
            server_origin: server_origin.clone(),
            declaration: decl.clone(),
            package_source,
            manifest,
            signature_status,
            key_id,
            payload: PreparedPackagePayload::InMemory {
                bytes,
                verified,
                cache_key,
                registry_url: Some(resolved_reg.url),
                server_url: Some(server_origin),
                index_check: Some(index_check),
            },
        })
    }
}

// ---------------------------------------------------------------------------
// Trust record persistence & re-prompt evaluation (spec §9.3–§9.4)
// ---------------------------------------------------------------------------

/// Trust ranking for `SignatureStatus` downgrade detection (spec §9.4).
pub fn signature_trust_rank(status: SignatureStatus) -> u8 {
    match status {
        SignatureStatus::Verified => 2,
        SignatureStatus::Untrusted => 1,
        SignatureStatus::Unsigned => 0,
    }
}

/// Persisted trust record keyed by `(serverOrigin, pluginId)` in
/// `room_plugin_trust.json` (spec §9.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomPluginTrustRecord {
    pub server_origin: String,
    pub plugin_id: String,
    #[serde(default)]
    pub plugin_name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    pub signature_status: SignatureStatus,
    /// Canonical source key (`registry:<url>`, `direct:<origin>`, or `local`).
    pub package_source: String,
    #[serde(default)]
    pub package_source_label: String,
    #[serde(default)]
    pub granted_permissions: Vec<String>,
    pub approved_at: String,
    #[serde(default)]
    pub channel_ids_seen: Vec<String>,
}

/// Normative reason(s) why a confirmation modal MUST be shown (spec §9.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepromptReason {
    FirstOpen,
    PermissionUpgrade {
        added_permissions: Vec<String>,
    },
    SignerKeyChanged {
        previous_key_id: Option<String>,
        current_key_id: Option<String>,
    },
    SignatureDowngraded {
        previous: SignatureStatus,
        current: SignatureStatus,
    },
    PackageSourceChanged {
        previous: String,
        current: String,
    },
}

/// Result of checking a verified plugin against persisted `(serverOrigin, pluginId)` trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustEvaluation {
    /// Existing trust record covers this launch; silent update allowed (e.g.
    /// cross-channel reuse on the same server, or shrunk permissions).
    Trusted {
        updated_record: RoomPluginTrustRecord,
    },
    /// Mandatory native confirmation modal required before launching.
    NeedsConfirmation {
        reasons: Vec<RepromptReason>,
        previous_record: Option<RoomPluginTrustRecord>,
    },
}

/// Inputs required to evaluate or record trust for a verified `web-extension`.
#[derive(Debug, Clone)]
pub struct TrustCheckInput<'a> {
    pub server_origin: &'a str,
    pub plugin_id: &'a str,
    pub plugin_name: &'a str,
    pub version: &'a str,
    pub key_id: Option<&'a str>,
    pub signature_status: SignatureStatus,
    pub package_source_key: &'a str,
    pub package_source_label: &'a str,
    pub manifest_permissions: &'a [String],
    pub channel_id: Option<&'a str>,
}

/// Persistent trust store (`room_plugin_trust.json` inside user config dir)
/// keyed by `(serverOrigin, pluginId)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RoomPluginTrustStore {
    pub records: Vec<RoomPluginTrustRecord>,
}

impl RoomPluginTrustStore {
    /// Default on-disk path alongside `config.json` and `plugin_trust.json`.
    pub fn default_path() -> PathBuf {
        let cfg = config_store::config_path();
        match cfg.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                parent.join("room_plugin_trust.json")
            }
            _ => PathBuf::from("room_plugin_trust.json"),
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
                    .map_err(|e| format!("failed to create room trust store dir: {e}"))?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize room trust store: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())
            .map_err(|e| format!("failed to write temporary room trust store: {e}"))?;
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            fs::write(path, json.as_bytes())
                .map_err(|e2| format!("failed to write room trust store: {e} / {e2}"))?;
        }
        Ok(())
    }

    fn sanitize(&mut self) {
        let mut seen = BTreeSet::new();
        let mut clean = Vec::with_capacity(self.records.len());
        for mut rec in self.records.drain(..) {
            let Ok(origin) = normalize_server_origin(&rec.server_origin) else {
                continue;
            };
            if !is_valid_v2_plugin_id(&rec.plugin_id) {
                continue;
            }
            rec.server_origin = origin;
            rec.granted_permissions = sanitize_bridge_permissions(&rec.granted_permissions);
            if let Some(kid) = &rec.key_id {
                if !is_valid_key_id(kid) {
                    rec.key_id = None;
                }
            }
            let mut ch_seen = BTreeSet::new();
            rec.channel_ids_seen
                .retain(|c| !c.trim().is_empty() && ch_seen.insert(c.clone()));
            if seen.insert((rec.server_origin.clone(), rec.plugin_id.clone())) {
                clean.push(rec);
            }
        }
        self.records = clean;
    }

    pub fn get(&self, server_origin: &str, plugin_id: &str) -> Option<&RoomPluginTrustRecord> {
        let norm = normalize_server_origin(server_origin).ok()?;
        self.records
            .iter()
            .find(|r| r.server_origin == norm && r.plugin_id == plugin_id)
    }

    pub fn records_for_server(&self, server_origin: &str) -> Vec<&RoomPluginTrustRecord> {
        let Ok(norm) = normalize_server_origin(server_origin) else {
            return Vec::new();
        };
        self.records
            .iter()
            .filter(|r| r.server_origin == norm)
            .collect()
    }

    /// Evaluates whether opening this verified plugin requires a trust
    /// confirmation modal (spec §9.4).
    pub fn evaluate(&self, input: &TrustCheckInput<'_>) -> TrustEvaluation {
        let Ok(norm_origin) = normalize_server_origin(input.server_origin) else {
            return TrustEvaluation::NeedsConfirmation {
                reasons: vec![RepromptReason::FirstOpen],
                previous_record: None,
            };
        };
        let Some(prev) = self.get(&norm_origin, input.plugin_id) else {
            return TrustEvaluation::NeedsConfirmation {
                reasons: vec![RepromptReason::FirstOpen],
                previous_record: None,
            };
        };

        let mut reasons = Vec::new();

        // Trigger (b): permission upgrade (`manifest.permissions` ⊄ `grantedPermissions`).
        let prev_perms: BTreeSet<&str> = prev
            .granted_permissions
            .iter()
            .map(String::as_str)
            .collect();
        let req_perms = sanitize_bridge_permissions(input.manifest_permissions);
        let added_permissions: Vec<String> = req_perms
            .iter()
            .filter(|p| !prev_perms.contains(p.as_str()))
            .cloned()
            .collect();
        if !added_permissions.is_empty() {
            reasons.push(RepromptReason::PermissionUpgrade { added_permissions });
        }

        // Trigger (c): signer `keyId` changed (including key rotation or signed <-> unsigned).
        let current_kid = input.key_id.map(str::to_string);
        if prev.key_id != current_kid {
            reasons.push(RepromptReason::SignerKeyChanged {
                previous_key_id: prev.key_id.clone(),
                current_key_id: current_kid.clone(),
            });
        }

        // Trigger (d): `signatureStatus` downgraded (e.g. Verified -> Untrusted/Unsigned).
        if signature_trust_rank(input.signature_status) < signature_trust_rank(prev.signature_status)
        {
            reasons.push(RepromptReason::SignatureDowngraded {
                previous: prev.signature_status,
                current: input.signature_status,
            });
        }

        // Trigger (e): package source changed (registry URL, direct host/origin, or category).
        if prev.package_source != input.package_source_key {
            reasons.push(RepromptReason::PackageSourceChanged {
                previous: prev.package_source.clone(),
                current: input.package_source_key.to_string(),
            });
        }

        if !reasons.is_empty() {
            return TrustEvaluation::NeedsConfirmation {
                reasons,
                previous_record: Some(prev.clone()),
            };
        }

        // Silent update: shrink granted permissions if the new version requests
        // fewer (spec §9.4), update version/name/status, and append channelIdSeen.
        let mut updated = prev.clone();
        updated.plugin_name = input.plugin_name.to_string();
        updated.version = input.version.to_string();
        updated.signature_status = input.signature_status;
        updated.package_source_label = input.package_source_label.to_string();
        updated.granted_permissions = req_perms;
        if let Some(cid) = input.channel_id {
            if !cid.trim().is_empty() && !updated.channel_ids_seen.iter().any(|c| c == cid) {
                updated.channel_ids_seen.push(cid.to_string());
            }
        }
        TrustEvaluation::Trusted {
            updated_record: updated,
        }
    }

    /// Persists an approved (or silently updated) trust record in memory.
    /// Caller should invoke `save()` to flush to `room_plugin_trust.json`.
    pub fn approve(&mut self, input: &TrustCheckInput<'_>) -> Result<RoomPluginTrustRecord, String> {
        let norm_origin = normalize_server_origin(input.server_origin).map_err(|e| e.detail)?;
        if !is_valid_v2_plugin_id(input.plugin_id) {
            return Err(format!("invalid plugin id {:?}", input.plugin_id));
        }

        let mut channel_ids_seen = self
            .get(&norm_origin, input.plugin_id)
            .map(|r| r.channel_ids_seen.clone())
            .unwrap_or_default();
        if let Some(cid) = input.channel_id {
            if !cid.trim().is_empty() && !channel_ids_seen.iter().any(|c| c == cid) {
                channel_ids_seen.push(cid.to_string());
            }
        }

        let record = RoomPluginTrustRecord {
            server_origin: norm_origin.clone(),
            plugin_id: input.plugin_id.to_string(),
            plugin_name: input.plugin_name.to_string(),
            version: input.version.to_string(),
            key_id: input.key_id.map(str::to_string),
            signature_status: input.signature_status,
            package_source: input.package_source_key.to_string(),
            package_source_label: input.package_source_label.to_string(),
            granted_permissions: sanitize_bridge_permissions(input.manifest_permissions),
            approved_at: utc_now_rfc3339(),
            channel_ids_seen,
        };

        if let Some(existing) = self
            .records
            .iter_mut()
            .find(|r| r.server_origin == norm_origin && r.plugin_id == input.plugin_id)
        {
            *existing = record.clone();
        } else {
            self.records.push(record.clone());
        }
        Ok(record)
    }

    /// Updates an existing record silently (used after `TrustEvaluation::Trusted`).
    pub fn apply_trusted_update(&mut self, updated: RoomPluginTrustRecord) {
        if let Some(existing) = self.records.iter_mut().find(|r| {
            r.server_origin == updated.server_origin && r.plugin_id == updated.plugin_id
        }) {
            *existing = updated;
        } else {
            self.records.push(updated);
        }
    }

    /// Revokes trust for a single `(serverOrigin, pluginId)`.
    /// Returns `true` if a record existed and was removed.
    pub fn revoke(&mut self, server_origin: &str, plugin_id: &str) -> bool {
        let Ok(norm) = normalize_server_origin(server_origin) else {
            return false;
        };
        let before = self.records.len();
        self.records
            .retain(|r| !(r.server_origin == norm && r.plugin_id == plugin_id));
        self.records.len() != before
    }

    /// Revokes ALL trust records associated with `server_origin` and returns the
    /// list of revoked `plugin_id`s so callers can immediately close open windows
    /// with `ClosingReason::PermissionRevoked`.
    pub fn revoke_all_for_server(&mut self, server_origin: &str) -> Vec<String> {
        let Ok(norm) = normalize_server_origin(server_origin) else {
            return Vec::new();
        };
        let mut revoked_ids = Vec::new();
        self.records.retain(|r| {
            if r.server_origin == norm {
                revoked_ids.push(r.plugin_id.clone());
                false
            } else {
                true
            }
        });
        revoked_ids
    }
}

fn sanitize_bridge_permissions(perms: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for p in perms {
        if BRIDGE_EXPOSED_PERMISSIONS.contains(&p.as_str()) {
            set.insert(p.clone());
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_check<'a>(
        origin: &'a str,
        plugin_id: &'a str,
        key_id: Option<&'a str>,
        sig: SignatureStatus,
        source: &'a str,
        perms: &'a [String],
        channel: Option<&'a str>,
    ) -> TrustCheckInput<'a> {
        TrustCheckInput {
            server_origin: origin,
            plugin_id,
            plugin_name: "Soundboard",
            version: "0.1.0",
            key_id,
            signature_status: sig,
            package_source_key: source,
            package_source_label: "官方插件库",
            manifest_permissions: perms,
            channel_id: channel,
        }
    }

    #[test]
    fn trust_store_covers_all_reprompt_triggers_and_cross_server_isolation() {
        let mut store = RoomPluginTrustStore::default();
        let origin_a = "https://voice.example.com:443/path";
        let origin_b = "https://other.example.com";
        let kid_1 = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let kid_2 = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let src_1 = "registry:https://rushhush.github.io/rushhush-plugins/index.json";
        let src_2 = "direct:https://voice.example.com";
        let perms_base = vec!["channel.read".to_string(), "voice.state".to_string()];

        // (a) First open requires confirmation
        let ev = store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_base,
            Some("ch_1"),
        ));
        assert_eq!(
            ev,
            TrustEvaluation::NeedsConfirmation {
                reasons: vec![RepromptReason::FirstOpen],
                previous_record: None,
            }
        );

        // Approve on server A, channel 1
        let rec = store
            .approve(&sample_check(
                origin_a,
                "community.soundboard",
                Some(kid_1),
                SignatureStatus::Verified,
                src_1,
                &perms_base,
                Some("ch_1"),
            ))
            .unwrap();
        assert_eq!(rec.server_origin, "https://voice.example.com");
        assert_eq!(rec.channel_ids_seen, vec!["ch_1".to_string()]);

        // Same server A, different channel ch_2 -> skips prompt and records ch_2
        match store.evaluate(&sample_check(
            "https://voice.example.com",
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_base,
            Some("ch_2"),
        )) {
            TrustEvaluation::Trusted { updated_record } => {
                assert_eq!(updated_record.channel_ids_seen, vec!["ch_1", "ch_2"]);
                store.apply_trusted_update(updated_record);
            }
            other => panic!("expected Trusted cross-channel reuse, got {other:?}"),
        }

        // Different server B -> fresh prompt required!
        match store.evaluate(&sample_check(
            origin_b,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_base,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(reasons, vec![RepromptReason::FirstOpen]);
            }
            other => panic!("expected FirstOpen for server B, got {other:?}"),
        }

        // (b) Permission upgrade -> forces re-prompt highlighting added permissions
        let perms_up = vec![
            "channel.read".to_string(),
            "voice.state".to_string(),
            "net.http".to_string(),
        ];
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_up,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(
                    reasons,
                    vec![RepromptReason::PermissionUpgrade {
                        added_permissions: vec!["net.http".to_string()]
                    }]
                );
            }
            other => panic!("expected PermissionUpgrade, got {other:?}"),
        }

        // (c) Signer keyId change -> forces re-prompt
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_2),
            SignatureStatus::Verified,
            src_1,
            &perms_base,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(
                    reasons,
                    vec![RepromptReason::SignerKeyChanged {
                        previous_key_id: Some(kid_1.to_string()),
                        current_key_id: Some(kid_2.to_string()),
                    }]
                );
            }
            other => panic!("expected SignerKeyChanged, got {other:?}"),
        }

        // (d) Signature status downgrade (Verified -> Untrusted) -> forces re-prompt
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Untrusted,
            src_1,
            &perms_base,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(
                    reasons,
                    vec![RepromptReason::SignatureDowngraded {
                        previous: SignatureStatus::Verified,
                        current: SignatureStatus::Untrusted,
                    }]
                );
            }
            other => panic!("expected SignatureDowngraded, got {other:?}"),
        }

        // (e) Package source change -> forces re-prompt
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_2,
            &perms_base,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(
                    reasons,
                    vec![RepromptReason::PackageSourceChanged {
                        previous: src_1.to_string(),
                        current: src_2.to_string(),
                    }]
                );
            }
            other => panic!("expected PackageSourceChanged, got {other:?}"),
        }

        // Permission reduction -> silent update shrinks grantedPermissions
        let perms_smaller = vec!["channel.read".to_string()];
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_smaller,
            Some("ch_1"),
        )) {
            TrustEvaluation::Trusted { updated_record } => {
                assert_eq!(updated_record.granted_permissions, vec!["channel.read"]);
                store.apply_trusted_update(updated_record);
            }
            other => panic!("expected silent permission shrink, got {other:?}"),
        }
        // Re-adding previously shrunk permission now triggers PermissionUpgrade!
        match store.evaluate(&sample_check(
            origin_a,
            "community.soundboard",
            Some(kid_1),
            SignatureStatus::Verified,
            src_1,
            &perms_base,
            Some("ch_1"),
        )) {
            TrustEvaluation::NeedsConfirmation { reasons, .. } => {
                assert_eq!(
                    reasons,
                    vec![RepromptReason::PermissionUpgrade {
                        added_permissions: vec!["voice.state".to_string()]
                    }]
                );
            }
            other => panic!("expected PermissionUpgrade after shrink, got {other:?}"),
        }

        // Revoke clears record -> requires fresh prompt
        assert!(store.revoke(origin_a, "community.soundboard"));
        assert!(!store.revoke(origin_a, "community.soundboard"));
        assert!(matches!(
            store.evaluate(&sample_check(
                origin_a,
                "community.soundboard",
                Some(kid_1),
                SignatureStatus::Verified,
                src_1,
                &perms_smaller,
                Some("ch_1"),
            )),
            TrustEvaluation::NeedsConfirmation { .. }
        ));
    }
}
