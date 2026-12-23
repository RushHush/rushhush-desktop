//! `.rhplugin` package verification (spec §2–§5), schema validation, V1 -> V2
//! manifest normalization, atomic installation, uninstall, and load-time
//! re-verification.
//!
//! Normative text: `rushhush-docs/specs/plugin-package-and-registry.md`.
//!
//! Downstream consumers (desktop#6 Wasm runtime, desktop#7 WebExtension host,
//! desktop#8 EasyTier/sidecar migration) should use [`PluginPackageManager`] to
//! list installed V2 packages and call
//! [`PluginPackageManager::load_verified_package`] before executing any plugin
//! payload.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use unicase::UniCase;

use crate::plugin_json::{signing_message, strict_parse};
use crate::plugin_manifest::{current_platform_key, sanitize_plugin_id, user_plugins_dir};
use crate::plugin_trust::{
    is_valid_key_id, parse_public_key_b64, parse_signature_b64, utc_now_rfc3339,
    verify_ed25519_strict,
};
use crate::plugin_zip::{read_central_directory, read_entry, stream_entry, ZipEntry, ZipError};

/// Spec §2.3 volume limits.
pub const MAX_PACKAGE_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 4096;
pub const MAX_JSON_BYTES: u64 = 1024 * 1024;
pub const MAX_COMPRESSION_RATIO: u64 = 100;
pub const RATIO_FLOOR_BYTES: u64 = 1024 * 1024;
pub const MAX_SAFE_FUEL: i64 = (1_i64 << 53) - 1;

pub const ALLOWED_PERMISSIONS: &[&str] = &[
    "voice.state",
    "channel.read",
    "message.read",
    "message.send",
    "storage.kv",
    "ui.slots",
    "net.http",
    "ipc.control",
    "net.local_loopback",
];

pub const ALLOWED_UI_SLOTS: &[&str] = &[
    "SettingsPluginPanel",
    "VoiceDockAction",
    "OverlayBadge",
    "WorkspaceCustomTab",
    "ChannelContextMenu",
    "MemberContextMenu",
    "OverlayRow",
    "StandaloneWindow",
];

/// Exact spec error codes (`rushhush-docs/specs/error-codes.md` &
/// `specs/plugin-package-and-registry.md` §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginErrorCode {
    #[serde(rename = "PLUGIN_PACKAGE_INVALID")]
    PluginPackageInvalid,
    #[serde(rename = "PLUGIN_PACKAGE_UNSAFE_PATH")]
    PluginPackageUnsafePath,
    #[serde(rename = "PLUGIN_PACKAGE_TOO_LARGE")]
    PluginPackageTooLarge,
    #[serde(rename = "PLUGIN_MANIFEST_INVALID")]
    PluginManifestInvalid,
    #[serde(rename = "PLUGIN_API_VERSION_UNSUPPORTED")]
    PluginApiVersionUnsupported,
    #[serde(rename = "PLUGIN_HASHES_INVALID")]
    PluginHashesInvalid,
    #[serde(rename = "PLUGIN_FILE_SET_MISMATCH")]
    PluginFileSetMismatch,
    #[serde(rename = "PLUGIN_HASH_MISMATCH")]
    PluginHashMismatch,
    #[serde(rename = "PLUGIN_PLATFORM_UNSUPPORTED")]
    PluginPlatformUnsupported,
    #[serde(rename = "PLUGIN_VERSION_INCOMPATIBLE")]
    PluginVersionIncompatible,
    #[serde(rename = "PLUGIN_SIGNATURE_MISSING")]
    PluginSignatureMissing,
    #[serde(rename = "PLUGIN_SIGNATURE_INVALID")]
    PluginSignatureInvalid,
    #[serde(rename = "PLUGIN_SIGNATURE_UNTRUSTED_KEY")]
    PluginSignatureUntrustedKey,
    #[serde(rename = "PLUGIN_SIGNATURE_KEY_REVOKED")]
    PluginSignatureKeyRevoked,
    #[serde(rename = "PLUGIN_TRUST_DENIED")]
    PluginTrustDenied,
    #[serde(rename = "PLUGIN_INDEX_MISMATCH")]
    PluginIndexMismatch,
    #[serde(rename = "PLUGIN_REGISTRY_URL_INVALID")]
    PluginRegistryUrlInvalid,
    #[serde(rename = "PLUGIN_REGISTRY_UNAVAILABLE")]
    PluginRegistryUnavailable,
    #[serde(rename = "PLUGIN_REGISTRY_INDEX_INVALID")]
    PluginRegistryIndexInvalid,
    #[serde(rename = "PLUGIN_REGISTRY_SCHEMA_UNSUPPORTED")]
    PluginRegistrySchemaUnsupported,
    #[serde(rename = "PLUGIN_NOT_FOUND")]
    PluginNotFound,
    #[serde(rename = "PLUGIN_DOWNLOAD_FAILED")]
    PluginDownloadFailed,
    #[serde(rename = "PLUGIN_ROOM_DECLARATION_MISMATCH")]
    PluginRoomDeclarationMismatch,
}

impl PluginErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PluginPackageInvalid => "PLUGIN_PACKAGE_INVALID",
            Self::PluginPackageUnsafePath => "PLUGIN_PACKAGE_UNSAFE_PATH",
            Self::PluginPackageTooLarge => "PLUGIN_PACKAGE_TOO_LARGE",
            Self::PluginManifestInvalid => "PLUGIN_MANIFEST_INVALID",
            Self::PluginApiVersionUnsupported => "PLUGIN_API_VERSION_UNSUPPORTED",
            Self::PluginHashesInvalid => "PLUGIN_HASHES_INVALID",
            Self::PluginFileSetMismatch => "PLUGIN_FILE_SET_MISMATCH",
            Self::PluginHashMismatch => "PLUGIN_HASH_MISMATCH",
            Self::PluginPlatformUnsupported => "PLUGIN_PLATFORM_UNSUPPORTED",
            Self::PluginVersionIncompatible => "PLUGIN_VERSION_INCOMPATIBLE",
            Self::PluginSignatureMissing => "PLUGIN_SIGNATURE_MISSING",
            Self::PluginSignatureInvalid => "PLUGIN_SIGNATURE_INVALID",
            Self::PluginSignatureUntrustedKey => "PLUGIN_SIGNATURE_UNTRUSTED_KEY",
            Self::PluginSignatureKeyRevoked => "PLUGIN_SIGNATURE_KEY_REVOKED",
            Self::PluginTrustDenied => "PLUGIN_TRUST_DENIED",
            Self::PluginIndexMismatch => "PLUGIN_INDEX_MISMATCH",
            Self::PluginRegistryUrlInvalid => "PLUGIN_REGISTRY_URL_INVALID",
            Self::PluginRegistryUnavailable => "PLUGIN_REGISTRY_UNAVAILABLE",
            Self::PluginRegistryIndexInvalid => "PLUGIN_REGISTRY_INDEX_INVALID",
            Self::PluginRegistrySchemaUnsupported => "PLUGIN_REGISTRY_SCHEMA_UNSUPPORTED",
            Self::PluginNotFound => "PLUGIN_NOT_FOUND",
            Self::PluginDownloadFailed => "PLUGIN_DOWNLOAD_FAILED",
            Self::PluginRoomDeclarationMismatch => "PLUGIN_ROOM_DECLARATION_MISMATCH",
        }
    }
}

impl fmt::Display for PluginErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured plugin verification / registry error carrying the normative code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginError {
    pub code: PluginErrorCode,
    pub detail: String,
    /// When `code == PluginSignatureUntrustedKey`, carries the signer's
    /// `(key_id, public_key_b64)` so UI layers can prompt for trust confirmation.
    pub untrusted_key: Option<(String, String)>,
}

impl PluginError {
    pub fn new(code: PluginErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            untrusted_key: None,
        }
    }

    pub fn untrusted(key_id: String, public_key_b64: String) -> Self {
        Self {
            code: PluginErrorCode::PluginSignatureUntrustedKey,
            detail: format!("signing key {key_id} is not trusted"),
            untrusted_key: Some((key_id, public_key_b64)),
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            write!(f, "{}", self.code)
        } else {
            write!(f, "{}: {}", self.code, self.detail)
        }
    }
}

impl std::error::Error for PluginError {}

/// Signature status badge classification (spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureStatus {
    Verified,
    Untrusted,
    Unsigned,
}

impl SignatureStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Untrusted => "untrusted",
            Self::Unsigned => "unsigned",
        }
    }

    /// True for any status that requires a persistent risk warning badge in UI.
    pub fn is_dev_warning(&self) -> bool {
        !matches!(self, Self::Verified)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginKind {
    Wasm,
    WebExtension,
    Sidecar,
}

impl PluginKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wasm => "wasm",
            Self::WebExtension => "web-extension",
            Self::Sidecar => "sidecar",
        }
    }

    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "wasm" => Some(Self::Wasm),
            "web-extension" => Some(Self::WebExtension),
            "sidecar" => Some(Self::Sidecar),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginPlatform {
    Server,
    Desktop,
    Web,
    Mobile,
}

impl PluginPlatform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Mobile => "mobile",
        }
    }

    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "server" => Some(Self::Server),
            "desktop" => Some(Self::Desktop),
            "web" => Some(Self::Web),
            "mobile" => Some(Self::Mobile),
            _ => None,
        }
    }

    pub fn is_reserved_phase2a(&self) -> bool {
        matches!(self, Self::Web | Self::Mobile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiMode {
    None,
    Declarative,
    Canvas,
    Webview,
}

impl PluginUiMode {
    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "declarative" => Some(Self::Declarative),
            "canvas" => Some(Self::Canvas),
            "webview" => Some(Self::Webview),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginAuthor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiConfig {
    pub mode: PluginUiMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default)]
    pub slots: Vec<String>,
}

impl Default for PluginUiConfig {
    fn default() -> Self {
        Self {
            mode: PluginUiMode::None,
            entry: None,
            slots: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginFallback {
    pub missing_behavior: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degrade_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fuel_per_call: Option<u64>,
}

/// Normalized V2 view of a plugin manifest (both native V2 and V1 normalized
/// per spec §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Always `2` in the normalized view; see `original_api_version` for raw.
    pub api_version: u32,
    pub original_api_version: u32,
    pub kind: PluginKind,
    pub platforms: Vec<PluginPlatform>,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<PluginAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_desktop_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_server_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub entrypoints: BTreeMap<String, String>,
    #[serde(default)]
    pub ui: PluginUiConfig,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<PluginFallback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<PluginLimits>,
    #[serde(default)]
    pub auto_start: bool,
    /// Preserved from V1 manifests (`x-legacy-sha256` per spec §5).
    #[serde(default)]
    pub legacy_sha256: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHashEntry {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HashesManifest {
    pub schema_version: u32,
    pub algorithm: String,
    pub files: BTreeMap<String, FileHashEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureManifest {
    pub schema_version: u32,
    pub algorithm: String,
    pub key_id: String,
    pub public_key: String,
    pub signed_at: String,
    pub signature: String,
}

/// Subset of `index.json` entry fields cross-checked in verification step #1 and #14.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexEntryCheck {
    pub id: String,
    pub version: String,
    pub api_version: u32,
    pub kind: PluginKind,
    pub platforms: Vec<PluginPlatform>,
    pub permissions: Option<Vec<String>>,
    pub sha256: String,
    pub size: u64,
    pub key_id: String,
}

/// Verification inputs passed to [`verify_package`] and
/// [`PluginPackageManager::load_verified_package`].
#[derive(Debug, Clone)]
pub struct VerifyOptions {
    /// Current host platform (`"desktop"` or `"server"`).
    pub host: String,
    /// Current host SemVer version (e.g. `"0.2.0"`).
    pub host_version: String,
    /// Current `<os>-<arch>` key for `kind=sidecar` (e.g. `"windows-x86_64"`).
    pub target: Option<String>,
    /// Trusted `keyId -> 32-byte Ed25519 public key`.
    pub trusted_keys: BTreeMap<String, [u8; 32]>,
    /// Revoked `keyId` set (always rejects, even when `dev_mode == true`).
    pub revoked_keys: BTreeSet<String>,
    /// Developer mode: relaxes ONLY missing signature and untrusted key.
    pub dev_mode: bool,
    /// Optional `index.json` entry when installing from a plugin registry.
    pub index_entry: Option<IndexEntryCheck>,
}

impl VerifyOptions {
    pub fn desktop_default(
        trusted_keys: BTreeMap<String, [u8; 32]>,
        revoked_keys: BTreeSet<String>,
        dev_mode: bool,
    ) -> Self {
        Self {
            host: "desktop".to_string(),
            host_version: env!("CARGO_PKG_VERSION").to_string(),
            target: Some(current_platform_key().to_string()),
            trusted_keys,
            revoked_keys,
            dev_mode,
            index_entry: None,
        }
    }
}

/// Result of in-memory package verification (Steps 1–14).
#[derive(Debug, Clone)]
pub struct VerifiedPackage {
    pub manifest: NormalizedManifest,
    pub raw_manifest: Value,
    pub hashes: HashesManifest,
    pub signature: Option<SignatureManifest>,
    pub signature_status: SignatureStatus,
    pub key_id: Option<String>,
    pub package_sha256: String,
    pub package_size: u64,
}

/// Persisted metadata for an installed V2 `.rhplugin` package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPackageRecord {
    pub id: String,
    pub version: String,
    pub api_version: u32,
    pub kind: PluginKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub platforms: Vec<PluginPlatform>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub ui_mode: PluginUiMode,
    #[serde(default)]
    pub ui_slots: Vec<String>,
    pub signature_status: SignatureStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    pub package_sha256: String,
    pub installed_at: String,
    /// Absolute directory `<plugins_dir>/<id>/<version>` containing extracted files.
    #[serde(skip)]
    pub package_dir: PathBuf,
}

/// Load-ready installed package whose on-disk files, manifest, hashes, and
/// signature/trust/revocation policy were re-verified at load time.
#[derive(Debug, Clone)]
pub struct VerifiedInstalledPackage {
    pub record: InstalledPackageRecord,
    pub manifest: NormalizedManifest,
    pub hashes: HashesManifest,
    pub signature_status: SignatureStatus,
    pub key_id: Option<String>,
    pub package_dir: PathBuf,
    /// Verified absolute path of the primary entrypoint inside `package_dir`
    /// (`entrypoint` for wasm, `ui.entry` for web-extension,
    /// `entrypoints[target]` for sidecar).
    pub entrypoint_path: PathBuf,
}

// ---------------------------------------------------------------------------
// SemVer 2.0 parsing & ordering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<Vec<PreIdent>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreIdent {
    Numeric(u128),
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_no_leading_zero_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

fn is_semver_ext_chars(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

impl SemVer {
    /// Parses a SemVer string matching the spec schema regex (`maxLength: 64`).
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || raw.chars().count() > 64 {
            return None;
        }
        let (without_build, build) = match raw.split_once('+') {
            Some((a, b)) => (a, Some(b)),
            None => (raw, None),
        };
        if let Some(b) = build {
            if !is_semver_ext_chars(b) {
                return None;
            }
        }
        let (core, pre_str) = match without_build.split_once('-') {
            Some((a, p)) => (a, Some(p)),
            None => (without_build, None),
        };
        let pre = if let Some(p) = pre_str {
            if !is_semver_ext_chars(p) {
                return None;
            }
            let mut idents = Vec::new();
            for part in p.split('.') {
                if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(num) = part.parse::<u128>() {
                        idents.push(PreIdent::Numeric(num));
                    } else {
                        idents.push(PreIdent::Alpha(part.to_string()));
                    }
                } else {
                    idents.push(PreIdent::Alpha(part.to_string()));
                }
            }
            Some(idents)
        } else {
            None
        };

        let mut parts = core.split('.');
        let major = parse_no_leading_zero_u64(parts.next()?)?;
        let minor = parse_no_leading_zero_u64(parts.next()?)?;
        let patch = parse_no_leading_zero_u64(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

// ---------------------------------------------------------------------------
// Primitive pattern validators (matching specs/schemas/*.schema.json)
// ---------------------------------------------------------------------------

/// `$defs.packagePath` (no trailing slash).
pub fn is_valid_package_path(path: &str) -> bool {
    let char_len = path.chars().count();
    if char_len == 0 || char_len > 240 {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    if path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    if path.contains('\\') || path.contains("//") {
        return false;
    }
    if path.chars().any(|c| (c as u32) <= 0x1F) {
        return false;
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
    }
    true
}

/// V2 plugin ID: `^(?!.*\.\.)[a-z0-9][a-z0-9._-]{0,63}$`.
pub fn is_valid_v2_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        return false;
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'_' || *b == b'-'
    })
}

/// V1 plugin ID: `^(?!.*\.\.)[A-Za-z0-9._-]{1,64}$`.
pub fn is_valid_v1_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// `^(windows|linux|macos)-(x86_64|aarch64)$`.
pub fn is_valid_target_key(key: &str) -> bool {
    matches!(
        key,
        "windows-x86_64"
            | "windows-aarch64"
            | "linux-x86_64"
            | "linux-aarch64"
            | "macos-x86_64"
            | "macos-aarch64"
    )
}

/// `^[a-z][a-z0-9]*(\.[a-z0-9_]+)+$`, `maxLength: 64`.
pub fn is_valid_capability(cap: &str) -> bool {
    if cap.is_empty() || cap.len() > 64 {
        return false;
    }
    let mut segs = cap.split('.');
    let Some(first) = segs.next() else {
        return false;
    };
    let fb = first.as_bytes();
    if fb.is_empty()
        || !fb[0].is_ascii_lowercase()
        || !fb
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return false;
    }
    let mut rest_count = 0usize;
    for seg in segs {
        rest_count += 1;
        if seg.is_empty()
            || !seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
    }
    rest_count >= 1
}

/// `^[0-9a-f]{64}$`.
pub fn is_valid_sha256_lower(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `^[0-9A-Fa-f]{64}$`.
pub fn is_valid_sha256_anycase(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `^https://[^\s]+$`, `maxLength: 512`.
pub fn is_valid_https_url(s: &str) -> bool {
    s.starts_with("https://")
        && s.len() > "https://".len()
        && s.chars().count() <= 512
        && !s.chars().any(char::is_whitespace)
}

/// `^https?://[^\s]+$`, `maxLength: 512`.
pub fn is_valid_http_or_https_url(s: &str) -> bool {
    let min_len = if s.starts_with("https://") {
        "https://".len()
    } else if s.starts_with("http://") {
        "http://".len()
    } else {
        return false;
    };
    s.len() > min_len
        && s.chars().count() <= 512
        && !s.chars().any(char::is_whitespace)
}

/// `^x-[a-z0-9-]+$`.
pub fn is_valid_vendor_extension_key(k: &str) -> bool {
    let Some(rest) = k.strip_prefix("x-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$` with valid
/// Gregorian date & time components.
pub fn is_valid_utc_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 20 {
        return false;
    }
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'Z'
    {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let slice = &b[r];
        if !slice.iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };
    let Some(year) = digits(0..4) else { return false };
    let Some(month) = digits(5..7) else { return false };
    let Some(day) = digits(8..10) else { return false };
    let Some(hour) = digits(11..13) else { return false };
    let Some(min) = digits(14..16) else { return false };
    let Some(sec) = digits(17..19) else { return false };
    if !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

fn require_int_exact(v: &Value, field: &str) -> Result<i64, String> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| format!("{field} must be an integer")),
        _ => Err(format!("{field} must be an integer")),
    }
}

fn require_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string {field}"))
}

// ---------------------------------------------------------------------------
// Schema validators (manifest-v2, manifest-v1, hashes, signature)
// ---------------------------------------------------------------------------

/// Validates a parsed `manifest.json` (`apiVersion: 2`) against
/// `specs/schemas/plugin-manifest-v2.schema.json` and returns a typed
/// [`NormalizedManifest`].
pub fn validate_and_parse_manifest_v2(value: &Value) -> Result<NormalizedManifest, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "manifest must be a JSON object".to_string())?;

    const KNOWN_KEYS: &[&str] = &[
        "id",
        "name",
        "version",
        "apiVersion",
        "kind",
        "platforms",
        "description",
        "author",
        "license",
        "homepage",
        "minDesktopVersion",
        "minServerVersion",
        "entrypoint",
        "entrypoints",
        "ui",
        "permissions",
        "capabilities",
        "fallback",
        "limits",
        "autoStart",
    ];
    for key in obj.keys() {
        if !KNOWN_KEYS.contains(&key.as_str()) && !is_valid_vendor_extension_key(key) {
            return Err(format!("unknown top-level manifest field {key:?}"));
        }
    }

    let id = require_str(obj, "id")?;
    if !is_valid_v2_plugin_id(id) {
        return Err(format!("invalid plugin id {id:?}"));
    }
    let name = require_str(obj, "name")?;
    let name_len = name.chars().count();
    if name_len == 0 || name_len > 80 {
        return Err("name must be 1..=80 characters".to_string());
    }
    let version = require_str(obj, "version")?;
    if SemVer::parse(version).is_none() {
        return Err(format!("invalid semver version {version:?}"));
    }
    let api_val = obj
        .get("apiVersion")
        .ok_or_else(|| "missing apiVersion".to_string())?;
    if require_int_exact(api_val, "apiVersion")? != 2 {
        return Err("apiVersion must be 2".to_string());
    }
    let kind_str = require_str(obj, "kind")?;
    let kind = PluginKind::from_str_checked(kind_str)
        .ok_or_else(|| format!("unsupported plugin kind {kind_str:?}"))?;

    let platforms_arr = obj
        .get("platforms")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing or non-array platforms".to_string())?;
    if platforms_arr.is_empty() || platforms_arr.len() > 4 {
        return Err("platforms must have 1..=4 items".to_string());
    }
    let mut platforms = Vec::with_capacity(platforms_arr.len());
    let mut seen_platforms = BTreeSet::new();
    for item in platforms_arr {
        let s = item
            .as_str()
            .ok_or_else(|| "platforms item must be string".to_string())?;
        let p = PluginPlatform::from_str_checked(s)
            .ok_or_else(|| format!("invalid platform {s:?}"))?;
        if !seen_platforms.insert(p) {
            return Err(format!("duplicate platform {s:?}"));
        }
        platforms.push(p);
    }

    let description = if let Some(d) = obj.get("description") {
        let s = d
            .as_str()
            .ok_or_else(|| "description must be string".to_string())?;
        if s.chars().count() > 1000 {
            return Err("description exceeds 1000 chars".to_string());
        }
        s.to_string()
    } else {
        String::new()
    };

    let author = if let Some(a) = obj.get("author") {
        let ao = a
            .as_object()
            .ok_or_else(|| "author must be an object".to_string())?;
        for k in ao.keys() {
            if k != "name" && k != "url" {
                return Err(format!("unknown author field {k:?}"));
            }
        }
        let aname = require_str(ao, "name")?;
        if aname.is_empty() || aname.chars().count() > 80 {
            return Err("author.name must be 1..=80 chars".to_string());
        }
        let aurl = if let Some(u) = ao.get("url") {
            let s = u
                .as_str()
                .ok_or_else(|| "author.url must be string".to_string())?;
            if !is_valid_https_url(s) {
                return Err("author.url must be a valid https:// URL".to_string());
            }
            Some(s.to_string())
        } else {
            None
        };
        Some(PluginAuthor {
            name: aname.to_string(),
            url: aurl,
        })
    } else {
        None
    };

    let license = if let Some(l) = obj.get("license") {
        let s = l
            .as_str()
            .ok_or_else(|| "license must be string".to_string())?;
        let n = s.chars().count();
        if n == 0 || n > 128 {
            return Err("license must be 1..=128 chars".to_string());
        }
        Some(s.to_string())
    } else {
        None
    };

    let homepage = if let Some(h) = obj.get("homepage") {
        let s = h
            .as_str()
            .ok_or_else(|| "homepage must be string".to_string())?;
        if !is_valid_https_url(s) {
            return Err("homepage must be a valid https:// URL".to_string());
        }
        Some(s.to_string())
    } else {
        None
    };

    let min_desktop_version = if let Some(v) = obj.get("minDesktopVersion") {
        let s = v
            .as_str()
            .ok_or_else(|| "minDesktopVersion must be string".to_string())?;
        if SemVer::parse(s).is_none() {
            return Err("minDesktopVersion must be valid semver".to_string());
        }
        Some(s.to_string())
    } else {
        None
    };

    let min_server_version = if let Some(v) = obj.get("minServerVersion") {
        let s = v
            .as_str()
            .ok_or_else(|| "minServerVersion must be string".to_string())?;
        if SemVer::parse(s).is_none() {
            return Err("minServerVersion must be valid semver".to_string());
        }
        Some(s.to_string())
    } else {
        None
    };

    let entrypoint = if let Some(ep) = obj.get("entrypoint") {
        let s = ep
            .as_str()
            .ok_or_else(|| "entrypoint must be string".to_string())?;
        if !is_valid_package_path(s) {
            return Err(format!("invalid entrypoint path {s:?}"));
        }
        Some(s.to_string())
    } else {
        None
    };

    let mut entrypoints = BTreeMap::new();
    let has_entrypoints = if let Some(eps) = obj.get("entrypoints") {
        let eo = eps
            .as_object()
            .ok_or_else(|| "entrypoints must be an object".to_string())?;
        if eo.is_empty() {
            return Err("entrypoints must have at least one target".to_string());
        }
        for (tk, pv) in eo {
            if !is_valid_target_key(tk) {
                return Err(format!("invalid sidecar target key {tk:?}"));
            }
            let p = pv
                .as_str()
                .ok_or_else(|| format!("entrypoints[{tk:?}] must be string"))?;
            if !is_valid_package_path(p) {
                return Err(format!("invalid entrypoints[{tk:?}] path {p:?}"));
            }
            entrypoints.insert(tk.clone(), p.to_string());
        }
        true
    } else {
        false
    };

    let (has_ui, ui) = if let Some(u) = obj.get("ui") {
        let uo = u
            .as_object()
            .ok_or_else(|| "ui must be an object".to_string())?;
        for k in uo.keys() {
            if k != "mode" && k != "entry" && k != "slots" {
                return Err(format!("unknown ui field {k:?}"));
            }
        }
        let mode_str = require_str(uo, "mode")?;
        let mode = PluginUiMode::from_str_checked(mode_str)
            .ok_or_else(|| format!("invalid ui.mode {mode_str:?}"))?;
        let entry = if let Some(e) = uo.get("entry") {
            let s = e
                .as_str()
                .ok_or_else(|| "ui.entry must be string".to_string())?;
            if !is_valid_package_path(s) {
                return Err(format!("invalid ui.entry path {s:?}"));
            }
            Some(s.to_string())
        } else {
            None
        };
        if mode == PluginUiMode::Webview && entry.is_none() {
            return Err("ui.mode=webview requires ui.entry".to_string());
        }
        if mode != PluginUiMode::Webview && entry.is_some() {
            return Err("ui.entry is only allowed when ui.mode=webview".to_string());
        }
        let mut slots = Vec::new();
        if let Some(sv) = uo.get("slots") {
            let sa = sv
                .as_array()
                .ok_or_else(|| "ui.slots must be array".to_string())?;
            if sa.len() > 16 {
                return Err("ui.slots exceeds 16 items".to_string());
            }
            let mut seen = BTreeSet::new();
            for item in sa {
                let s = item
                    .as_str()
                    .ok_or_else(|| "ui.slots item must be string".to_string())?;
                if !ALLOWED_UI_SLOTS.contains(&s) {
                    return Err(format!("invalid ui slot {s:?}"));
                }
                if !seen.insert(s) {
                    return Err(format!("duplicate ui slot {s:?}"));
                }
                slots.push(s.to_string());
            }
        }
        (true, PluginUiConfig { mode, entry, slots })
    } else {
        (false, PluginUiConfig::default())
    };

    let mut permissions = Vec::new();
    if let Some(pv) = obj.get("permissions") {
        let pa = pv
            .as_array()
            .ok_or_else(|| "permissions must be array".to_string())?;
        if pa.len() > 32 {
            return Err("permissions exceeds 32 items".to_string());
        }
        let mut seen = BTreeSet::new();
        for item in pa {
            let s = item
                .as_str()
                .ok_or_else(|| "permission must be string".to_string())?;
            if !ALLOWED_PERMISSIONS.contains(&s) {
                return Err(format!("unknown permission {s:?}"));
            }
            if !seen.insert(s) {
                return Err(format!("duplicate permission {s:?}"));
            }
            permissions.push(s.to_string());
        }
    }

    let mut capabilities = Vec::new();
    if let Some(cv) = obj.get("capabilities") {
        let ca = cv
            .as_array()
            .ok_or_else(|| "capabilities must be array".to_string())?;
        if ca.len() > 32 {
            return Err("capabilities exceeds 32 items".to_string());
        }
        let mut seen = BTreeSet::new();
        for item in ca {
            let s = item
                .as_str()
                .ok_or_else(|| "capability must be string".to_string())?;
            if !is_valid_capability(s) {
                return Err(format!("invalid capability {s:?}"));
            }
            if !seen.insert(s) {
                return Err(format!("duplicate capability {s:?}"));
            }
            capabilities.push(s.to_string());
        }
    }

    let fallback = if let Some(fv) = obj.get("fallback") {
        let fo = fv
            .as_object()
            .ok_or_else(|| "fallback must be an object".to_string())?;
        for k in fo.keys() {
            if k != "missingBehavior" && k != "degradeTo" {
                return Err(format!("unknown fallback field {k:?}"));
            }
        }
        let mb = require_str(fo, "missingBehavior")?;
        if !matches!(mb, "degrade" | "disable" | "block") {
            return Err(format!("invalid fallback.missingBehavior {mb:?}"));
        }
        let dt = if let Some(dtv) = fo.get("degradeTo") {
            let s = dtv
                .as_str()
                .ok_or_else(|| "fallback.degradeTo must be string".to_string())?;
            if s != "sfu" {
                return Err(format!("invalid fallback.degradeTo {s:?}"));
            }
            Some(s.to_string())
        } else {
            None
        };
        if mb == "degrade" && dt.is_none() {
            return Err("fallback.missingBehavior=degrade requires degradeTo".to_string());
        }
        if mb != "degrade" && dt.is_some() {
            return Err("fallback.degradeTo is only allowed when missingBehavior=degrade".to_string());
        }
        Some(PluginFallback {
            missing_behavior: mb.to_string(),
            degrade_to: dt,
        })
    } else {
        None
    };

    let limits = if let Some(lv) = obj.get("limits") {
        let lo = lv
            .as_object()
            .ok_or_else(|| "limits must be an object".to_string())?;
        for k in lo.keys() {
            if k != "maxMemoryMiB" && k != "maxFuelPerCall" {
                return Err(format!("unknown limits field {k:?}"));
            }
        }
        let max_memory_mib = if let Some(m) = lo.get("maxMemoryMiB") {
            let i = require_int_exact(m, "limits.maxMemoryMiB")?;
            if !(1..=512).contains(&i) {
                return Err("limits.maxMemoryMiB must be 1..=512".to_string());
            }
            Some(i as u32)
        } else {
            None
        };
        let max_fuel_per_call = if let Some(f) = lo.get("maxFuelPerCall") {
            let i = require_int_exact(f, "limits.maxFuelPerCall")?;
            if !(1000..=MAX_SAFE_FUEL).contains(&i) {
                return Err("limits.maxFuelPerCall must be 1000..=2^53-1".to_string());
            }
            Some(i as u64)
        } else {
            None
        };
        Some(PluginLimits {
            max_memory_mib,
            max_fuel_per_call,
        })
    } else {
        None
    };

    let auto_start = if let Some(a) = obj.get("autoStart") {
        a.as_bool()
            .ok_or_else(|| "autoStart must be boolean".to_string())?
    } else {
        false
    };

    // Kind conditional matrix (§3.2).
    match kind {
        PluginKind::Wasm => {
            if entrypoint.is_none() {
                return Err("kind=wasm requires entrypoint".to_string());
            }
            if has_entrypoints {
                return Err("kind=wasm forbids entrypoints".to_string());
            }
            if ui.mode == PluginUiMode::Webview {
                return Err("kind=wasm forbids ui.mode=webview".to_string());
            }
        }
        PluginKind::WebExtension => {
            if !has_ui || ui.mode != PluginUiMode::Webview || ui.entry.is_none() {
                return Err("kind=web-extension requires ui with mode=webview and entry".to_string());
            }
            if entrypoint.is_some() || has_entrypoints || limits.is_some() {
                return Err("kind=web-extension forbids entrypoint, entrypoints, limits".to_string());
            }
            if platforms.iter().any(|p| *p != PluginPlatform::Desktop) {
                return Err("kind=web-extension platforms may only contain desktop".to_string());
            }
        }
        PluginKind::Sidecar => {
            if !has_entrypoints {
                return Err("kind=sidecar requires entrypoints".to_string());
            }
            if entrypoint.is_some() || limits.is_some() {
                return Err("kind=sidecar forbids entrypoint and limits".to_string());
            }
            if platforms
                .iter()
                .any(|p| !matches!(p, PluginPlatform::Server | PluginPlatform::Desktop))
            {
                return Err("kind=sidecar platforms may only contain server/desktop".to_string());
            }
            if ui.mode == PluginUiMode::Webview {
                return Err("kind=sidecar forbids ui.mode=webview".to_string());
            }
        }
    }

    Ok(NormalizedManifest {
        id: id.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        api_version: 2,
        original_api_version: 2,
        kind,
        platforms,
        description,
        author,
        license,
        homepage,
        min_desktop_version,
        min_server_version,
        entrypoint,
        entrypoints,
        ui,
        permissions,
        capabilities,
        fallback,
        limits,
        auto_start,
        legacy_sha256: BTreeMap::new(),
    })
}

/// Validates a legacy `manifest.json` (`apiVersion: 1`) against
/// `specs/schemas/plugin-manifest-v1.schema.json` and normalizes it in memory
/// to a V2 view (spec §5).
pub fn validate_and_normalize_manifest_v1(value: &Value) -> Result<NormalizedManifest, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "V1 manifest must be a JSON object".to_string())?;
    let id = require_str(obj, "id")?;
    if !is_valid_v1_plugin_id(id) {
        return Err(format!("invalid V1 plugin id {id:?}"));
    }
    let name = require_str(obj, "name")?;
    if name.is_empty() {
        return Err("V1 name cannot be empty".to_string());
    }
    let version = require_str(obj, "version")?;
    if version.is_empty() || version.chars().count() > 64 {
        return Err("V1 version must be 1..=64 chars".to_string());
    }
    let api_val = obj
        .get("apiVersion")
        .ok_or_else(|| "missing apiVersion".to_string())?;
    if require_int_exact(api_val, "apiVersion")? != 1 {
        return Err("V1 apiVersion must be 1".to_string());
    }
    if let Some(kv) = obj.get("kind") {
        if kv.as_str() != Some("sidecar") {
            return Err("V1 manifest kind must be omitted or \"sidecar\"".to_string());
        }
    }
    let eo = obj
        .get("entrypoints")
        .and_then(Value::as_object)
        .ok_or_else(|| "V1 manifest missing entrypoints object".to_string())?;
    if eo.is_empty() {
        return Err("V1 entrypoints must not be empty".to_string());
    }
    let mut entrypoints = BTreeMap::new();
    for (k, v) in eo {
        let s = v
            .as_str()
            .ok_or_else(|| format!("V1 entrypoints[{k:?}] must be string"))?;
        if s.is_empty() {
            return Err(format!("V1 entrypoints[{k:?}] cannot be empty"));
        }
        entrypoints.insert(k.clone(), s.to_string());
    }

    let mut legacy_sha256 = BTreeMap::new();
    if let Some(sv) = obj.get("sha256") {
        let so = sv
            .as_object()
            .ok_or_else(|| "V1 sha256 must be an object".to_string())?;
        for (k, v) in so {
            let s = v
                .as_str()
                .ok_or_else(|| format!("V1 sha256[{k:?}] must be string"))?;
            if !is_valid_sha256_anycase(s) {
                return Err(format!("V1 sha256[{k:?}] invalid 64-hex digest"));
            }
            legacy_sha256.insert(k.clone(), s.to_string());
        }
    }

    let read_str_list = |field: &str| -> Result<Vec<String>, String> {
        let Some(v) = obj.get(field) else {
            return Ok(Vec::new());
        };
        let arr = v
            .as_array()
            .ok_or_else(|| format!("V1 {field} must be array"))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| format!("V1 {field} item must be string"))?;
            out.push(s.to_string());
        }
        Ok(out)
    };

    let capabilities = read_str_list("capabilities")?;
    let permissions = read_str_list("permissions")?;
    let ui_slots = read_str_list("uiSlots")?;
    let auto_start = if let Some(a) = obj.get("autoStart") {
        a.as_bool()
            .ok_or_else(|| "V1 autoStart must be bool".to_string())?
    } else {
        false
    };
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let ui = if ui_slots.is_empty() {
        PluginUiConfig {
            mode: PluginUiMode::None,
            entry: None,
            slots: Vec::new(),
        }
    } else {
        PluginUiConfig {
            mode: PluginUiMode::Declarative,
            entry: None,
            slots: ui_slots,
        }
    };

    Ok(NormalizedManifest {
        id: id.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        api_version: 2,
        original_api_version: 1,
        kind: PluginKind::Sidecar,
        platforms: vec![PluginPlatform::Desktop],
        description,
        author: None,
        license: None,
        homepage: None,
        min_desktop_version: None,
        min_server_version: None,
        entrypoint: None,
        entrypoints,
        ui,
        permissions,
        capabilities,
        fallback: None,
        limits: None,
        auto_start,
        legacy_sha256,
    })
}

/// Converts a normalized V1 manifest back to a V2 JSON object (spec §5 helper,
/// mirrors `normalize_manifest()` in `scripts/validate_plugin_specs.py`).
pub fn normalize_manifest_value(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return raw.clone();
    };
    if obj.get("apiVersion").and_then(Value::as_i64) != Some(1) {
        return raw.clone();
    }
    let mut n = Map::new();
    for k in ["id", "name", "version", "entrypoints"] {
        if let Some(v) = obj.get(k) {
            n.insert(k.to_string(), v.clone());
        }
    }
    n.insert("apiVersion".into(), Value::Number(2.into()));
    n.insert("kind".into(), Value::String("sidecar".into()));
    n.insert(
        "platforms".into(),
        Value::Array(vec![Value::String("desktop".into())]),
    );
    for k in ["capabilities", "permissions", "autoStart"] {
        if let Some(v) = obj.get(k) {
            n.insert(k.to_string(), v.clone());
        }
    }
    let slots = obj
        .get("uiSlots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut ui = Map::new();
    if slots.is_empty() {
        ui.insert("mode".into(), Value::String("none".into()));
    } else {
        ui.insert("mode".into(), Value::String("declarative".into()));
        ui.insert("slots".into(), Value::Array(slots));
    }
    n.insert("ui".into(), Value::Object(ui));
    if let Some(sha) = obj.get("sha256") {
        n.insert("x-legacy-sha256".into(), sha.clone());
    }
    Value::Object(n)
}

/// Validates a parsed `hashes.json` against `specs/schemas/plugin-hashes.schema.json`.
pub fn validate_and_parse_hashes(value: &Value) -> Result<HashesManifest, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "hashes.json must be a JSON object".to_string())?;
    for k in obj.keys() {
        if k != "schemaVersion" && k != "algorithm" && k != "files" {
            return Err(format!("unknown hashes.json field {k:?}"));
        }
    }
    let sv = obj
        .get("schemaVersion")
        .ok_or_else(|| "missing hashes.schemaVersion".to_string())?;
    if require_int_exact(sv, "schemaVersion")? != 1 {
        return Err("hashes.schemaVersion must be 1".to_string());
    }
    let alg = require_str(obj, "algorithm")?;
    if alg != "sha256" {
        return Err(format!("hashes.algorithm must be sha256, got {alg:?}"));
    }
    let files_obj = obj
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| "hashes.files must be an object".to_string())?;
    if files_obj.is_empty() || files_obj.len() > MAX_ENTRIES {
        return Err("hashes.files must have 1..=4096 entries".to_string());
    }
    if !files_obj.contains_key("manifest.json") {
        return Err("hashes.files must contain manifest.json".to_string());
    }
    let mut files = BTreeMap::new();
    for (rel, meta) in files_obj {
        if rel == "hashes.json" || rel == "signature.json" {
            return Err(format!("hashes.files must not list {rel:?}"));
        }
        if !is_valid_package_path(rel) {
            return Err(format!("invalid path in hashes.files: {rel:?}"));
        }
        let mo = meta
            .as_object()
            .ok_or_else(|| format!("hashes.files[{rel:?}] must be an object"))?;
        for k in mo.keys() {
            if k != "sha256" && k != "size" {
                return Err(format!("unknown field {k:?} in hashes.files[{rel:?}]"));
            }
        }
        let sha = require_str(mo, "sha256")?;
        if !is_valid_sha256_lower(sha) {
            return Err(format!("invalid sha256 for {rel:?}"));
        }
        let size_val = mo
            .get("size")
            .ok_or_else(|| format!("missing size for {rel:?}"))?;
        let size_i = require_int_exact(size_val, "size")?;
        if size_i < 0 || (size_i as u64) > MAX_UNCOMPRESSED_BYTES {
            return Err(format!("invalid size {size_i} for {rel:?}"));
        }
        files.insert(
            rel.clone(),
            FileHashEntry {
                sha256: sha.to_string(),
                size: size_i as u64,
            },
        );
    }
    Ok(HashesManifest {
        schema_version: 1,
        algorithm: "sha256".to_string(),
        files,
    })
}

/// Validates a parsed `signature.json` against `specs/schemas/plugin-signature.schema.json`.
pub fn validate_and_parse_signature(value: &Value) -> Result<SignatureManifest, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "signature.json must be a JSON object".to_string())?;
    for k in obj.keys() {
        if !matches!(
            k.as_str(),
            "schemaVersion" | "algorithm" | "keyId" | "publicKey" | "signedAt" | "signature"
        ) {
            return Err(format!("unknown signature.json field {k:?}"));
        }
    }
    let sv = obj
        .get("schemaVersion")
        .ok_or_else(|| "missing signature.schemaVersion".to_string())?;
    if require_int_exact(sv, "schemaVersion")? != 1 {
        return Err("signature.schemaVersion must be 1".to_string());
    }
    let alg = require_str(obj, "algorithm")?;
    if alg != "ed25519" {
        return Err(format!("signature.algorithm must be ed25519, got {alg:?}"));
    }
    let key_id = require_str(obj, "keyId")?;
    if !is_valid_key_id(key_id) {
        return Err(format!("invalid signature.keyId {key_id:?}"));
    }
    let public_key = require_str(obj, "publicKey")?;
    parse_public_key_b64(public_key)?;
    let signed_at = require_str(obj, "signedAt")?;
    if !is_valid_utc_timestamp(signed_at) {
        return Err(format!("invalid signature.signedAt {signed_at:?}"));
    }
    let signature = require_str(obj, "signature")?;
    parse_signature_b64(signature)?;
    Ok(SignatureManifest {
        schema_version: 1,
        algorithm: "ed25519".to_string(),
        key_id: key_id.to_string(),
        public_key: public_key.to_string(),
        signed_at: signed_at.to_string(),
        signature: signature.to_string(),
    })
}

// ---------------------------------------------------------------------------
// 15-step normative verification flow (spec §4.5)
// ---------------------------------------------------------------------------

struct VerifiedArchive<'a> {
    entries: BTreeMap<String, ZipEntry>,
    data: &'a [u8],
}

fn inspect_archive<'a>(data: &'a [u8]) -> Result<VerifiedArchive<'a>, PluginError> {
    // Allow up to 2*MAX_ENTRIES raw CD entries (directories + files) so
    // directory-flood archives are bounded while still enforcing `<= 4096`
    // non-directory entries below.
    let raw_entries = read_central_directory(data, MAX_ENTRIES * 2).map_err(|e| match e {
        ZipError::Invalid(m) => PluginError::new(PluginErrorCode::PluginPackageInvalid, m),
        ZipError::TooLarge(m) => PluginError::new(PluginErrorCode::PluginPackageTooLarge, m),
    })?;

    let mut entries = BTreeMap::new();
    let mut folded: HashSet<UniCase<String>> = HashSet::with_capacity(raw_entries.len());
    let mut total_uncompressed: u64 = 0;

    for entry in raw_entries {
        let name = std::str::from_utf8(&entry.name_raw).map_err(|_| {
            PluginError::new(
                PluginErrorCode::PluginPackageUnsafePath,
                "archive entry name is not valid UTF-8",
            )
        })?;
        let is_dir = name.ends_with('/');
        let bare = if is_dir { &name[..name.len() - 1] } else { name };
        if !is_valid_package_path(bare) {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageUnsafePath,
                format!("unsafe archive path {name:?}"),
            ));
        }
        if entry.is_symlink() {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageUnsafePath,
                format!("symlink entry {name:?} is forbidden"),
            ));
        }
        if entry.is_encrypted() {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("encrypted entry {name:?} is forbidden"),
            ));
        }
        if entry.method != 0 && entry.method != 8 {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("unsupported compression method {} for {name:?}", entry.method),
            ));
        }
        if !folded.insert(UniCase::new(bare.to_string())) {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageUnsafePath,
                format!("duplicate or case-colliding archive entry {name:?}"),
            ));
        }
        if is_dir {
            continue;
        }
        if entries.len() >= MAX_ENTRIES {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageTooLarge,
                format!("archive exceeds {MAX_ENTRIES} file entries"),
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(entry.uncompressed_size)
            .ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::PluginPackageTooLarge,
                    "uncompressed size overflow",
                )
            })?;
        if entry.uncompressed_size > MAX_UNCOMPRESSED_BYTES
            || total_uncompressed > MAX_UNCOMPRESSED_BYTES
        {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageTooLarge,
                "uncompressed size exceeds 256 MiB",
            ));
        }
        if entry.uncompressed_size >= RATIO_FLOOR_BYTES {
            let max_allowed = entry.compressed_size.saturating_mul(MAX_COMPRESSION_RATIO);
            if entry.compressed_size == 0 || entry.uncompressed_size > max_allowed {
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageTooLarge,
                    format!("compression ratio of {name:?} exceeds {MAX_COMPRESSION_RATIO}:1"),
                ));
            }
        }
        entries.insert(bare.to_string(), entry);
    }

    for required in ["manifest.json", "hashes.json"] {
        if !entries.contains_key(required) {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("missing required {required}"),
            ));
        }
    }

    Ok(VerifiedArchive { entries, data })
}

fn read_archive_json(
    archive: &VerifiedArchive<'_>,
    name: &str,
    code: PluginErrorCode,
) -> Result<Value, PluginError> {
    let entry = archive
        .entries
        .get(name)
        .ok_or_else(|| PluginError::new(PluginErrorCode::PluginPackageInvalid, format!("missing {name}")))?;
    if entry.uncompressed_size > MAX_JSON_BYTES {
        return Err(PluginError::new(code, format!("{name} exceeds 1 MiB")));
    }
    let cap = entry.uncompressed_size.min(MAX_JSON_BYTES);
    let bytes = read_entry(archive.data, entry, cap).map_err(|e| match e {
        ZipError::TooLarge(m) => PluginError::new(code, format!("{name}: {m}")),
        ZipError::Invalid(m) => PluginError::new(PluginErrorCode::PluginPackageInvalid, format!("{name}: {m}")),
    })?;
    strict_parse(&bytes).map_err(|e| PluginError::new(code, format!("{name}: {e}")))
}

fn verify_signature_block(
    raw_manifest: &Value,
    raw_hashes: &Value,
    raw_signature: Option<&Value>,
    opts: &VerifyOptions,
) -> Result<(Option<SignatureManifest>, SignatureStatus, Option<String>), PluginError> {
    let Some(sig_val) = raw_signature else {
        if !opts.dev_mode {
            return Err(PluginError::new(
                PluginErrorCode::PluginSignatureMissing,
                "signature.json is missing (enable developer mode to allow unsigned local packages)",
            ));
        }
        return Ok((None, SignatureStatus::Unsigned, None));
    };

    // Step 7: schema + base64 decode + keyId == sha256(publicKey)
    let sig = validate_and_parse_signature(sig_val)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginSignatureInvalid, e))?;
    let (pub_bytes, derived_kid) = parse_public_key_b64(&sig.public_key)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginSignatureInvalid, e))?;
    let sig_bytes = parse_signature_b64(&sig.signature)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginSignatureInvalid, e))?;
    if derived_kid != sig.key_id {
        return Err(PluginError::new(
            PluginErrorCode::PluginSignatureInvalid,
            "signature keyId does not match SHA-256 fingerprint of publicKey",
        ));
    }

    // Step 8: revocation check (wins over trust and developer mode)
    if opts.revoked_keys.contains(&sig.key_id) {
        return Err(PluginError::new(
            PluginErrorCode::PluginSignatureKeyRevoked,
            format!("signing key {} has been revoked", sig.key_id),
        ));
    }

    // Step 9: trust check
    let trusted = opts
        .trusted_keys
        .get(&sig.key_id)
        .map(|k| k == &pub_bytes)
        .unwrap_or(false);
    if !trusted && !opts.dev_mode {
        return Err(PluginError::untrusted(sig.key_id.clone(), sig.public_key.clone()));
    }

    // Step 10: strict Ed25519 signature verification (rejects S >= L)
    let message = signing_message(raw_manifest, raw_hashes, &sig.key_id, &sig.signed_at)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginSignatureInvalid, e))?;
    if !verify_ed25519_strict(&pub_bytes, &message, &sig_bytes) {
        return Err(PluginError::new(
            PluginErrorCode::PluginSignatureInvalid,
            "Ed25519 strict signature verification failed",
        ));
    }

    let status = if trusted {
        SignatureStatus::Verified
    } else {
        SignatureStatus::Untrusted
    };
    let kid = sig.key_id.clone();
    Ok((Some(sig), status, Some(kid)))
}

fn check_manifest_semantics(
    nm: &NormalizedManifest,
    hashes: &HashesManifest,
    opts: &VerifyOptions,
) -> Result<String, PluginError> {
    let host_platform = PluginPlatform::from_str_checked(&opts.host);
    let supported = match host_platform {
        Some(p) if !p.is_reserved_phase2a() => nm.platforms.contains(&p),
        _ => false,
    };
    if !supported {
        return Err(PluginError::new(
            PluginErrorCode::PluginPlatformUnsupported,
            format!("host {:?} not in manifest platforms", opts.host),
        ));
    }

    let min_ver = match opts.host.as_str() {
        "desktop" => nm.min_desktop_version.as_deref(),
        "server" => nm.min_server_version.as_deref(),
        _ => None,
    };
    if let Some(min_str) = min_ver {
        let host_sv = SemVer::parse(&opts.host_version).ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginVersionIncompatible,
                format!("invalid host version {:?}", opts.host_version),
            )
        })?;
        let min_sv = SemVer::parse(min_str).ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                format!("invalid min host version {min_str:?}"),
            )
        })?;
        if host_sv < min_sv {
            return Err(PluginError::new(
                PluginErrorCode::PluginVersionIncompatible,
                format!("requires host >= {min_str}, current is {}", opts.host_version),
            ));
        }
    }

    let primary_entry = match nm.kind {
        PluginKind::Wasm => nm
            .entrypoint
            .clone()
            .ok_or_else(|| PluginError::new(PluginErrorCode::PluginManifestInvalid, "missing wasm entrypoint"))?,
        PluginKind::WebExtension => {
            for perm in &nm.permissions {
                if matches!(perm.as_str(), "ipc.control" | "net.local_loopback") {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginManifestInvalid,
                        format!("permission {perm:?} is forbidden for kind=web-extension"),
                    ));
                }
            }
            nm.ui.entry.clone().ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::PluginManifestInvalid,
                    "missing web-extension ui.entry",
                )
            })?
        }
        PluginKind::Sidecar => {
            let target = opts.target.as_deref().ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::PluginPlatformUnsupported,
                    "missing target for sidecar plugin",
                )
            })?;
            nm.entrypoints.get(target).cloned().ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::PluginPlatformUnsupported,
                    format!("no sidecar entrypoint for target {target:?}"),
                )
            })?
        }
    };

    if !hashes.files.contains_key(&primary_entry) {
        return Err(PluginError::new(
            PluginErrorCode::PluginManifestInvalid,
            format!("entrypoint {primary_entry:?} is not registered in hashes.json"),
        ));
    }
    Ok(primary_entry)
}

fn verify_package_inner<'a>(
    data: &'a [u8],
    opts: &VerifyOptions,
) -> Result<(VerifiedPackage, VerifiedArchive<'a>), PluginError> {
    // Step 1: whole-file size cap + optional registry sha256/size pre-check
    let pkg_size = data.len() as u64;
    if pkg_size > MAX_PACKAGE_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::PluginPackageTooLarge,
            format!("package size {pkg_size} exceeds 128 MiB"),
        ));
    }
    let pkg_sha256 = hex::encode(Sha256::digest(data));
    if let Some(idx) = &opts.index_entry {
        if pkg_size != idx.size || pkg_sha256 != idx.sha256 {
            return Err(PluginError::new(
                PluginErrorCode::PluginHashMismatch,
                "downloaded package size or SHA-256 differs from index.json",
            ));
        }
    }

    // Step 2: central directory safety & bomb checks
    let archive = inspect_archive(data)?;

    // Step 3: strict parse manifest.json & check apiVersion in {1, 2}
    let raw_manifest = read_archive_json(
        &archive,
        "manifest.json",
        PluginErrorCode::PluginManifestInvalid,
    )?;
    let api_version = raw_manifest
        .as_object()
        .and_then(|o| o.get("apiVersion"))
        .and_then(Value::as_i64);
    if !matches!(api_version, Some(1) | Some(2)) {
        return Err(PluginError::new(
            PluginErrorCode::PluginApiVersionUnsupported,
            format!("unsupported manifest apiVersion={api_version:?}"),
        ));
    }

    // Step 4: schema validation + V1 normalization
    let manifest = if api_version == Some(2) {
        validate_and_parse_manifest_v2(&raw_manifest)
            .map_err(|e| PluginError::new(PluginErrorCode::PluginManifestInvalid, e))?
    } else {
        let nm = validate_and_normalize_manifest_v1(&raw_manifest)
            .map_err(|e| PluginError::new(PluginErrorCode::PluginManifestInvalid, e))?;
        // Spec §5.3: V1 manifests packaged inside `.rhplugin` must use lowercase
        // V2 plugin IDs and valid SemVer (legacy uppercase / non-SemVer remain
        // directory-only).
        if !is_valid_v2_plugin_id(&nm.id) || SemVer::parse(&nm.version).is_none() {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                "V1 manifest inside .rhplugin must have lowercase plugin id and SemVer version",
            ));
        }
        nm
    };

    // Step 5: strict parse & schema validate hashes.json
    let raw_hashes = read_archive_json(
        &archive,
        "hashes.json",
        PluginErrorCode::PluginHashesInvalid,
    )?;
    let hashes = validate_and_parse_hashes(&raw_hashes)
        .map_err(|e| PluginError::new(PluginErrorCode::PluginHashesInvalid, e))?;

    // Steps 6..=10: signature presence, schema, keyId, revocation, trust, strict Ed25519
    let raw_sig = if archive.entries.contains_key("signature.json") {
        Some(read_archive_json(
            &archive,
            "signature.json",
            PluginErrorCode::PluginSignatureInvalid,
        )?)
    } else {
        None
    };
    let (signature, signature_status, key_id) =
        verify_signature_block(&raw_manifest, &raw_hashes, raw_sig.as_ref(), opts)?;

    // Step 11: archive file set == hashes.files key set (excluding hashes.json & signature.json)
    let actual_files: BTreeSet<&str> = archive
        .entries
        .keys()
        .map(String::as_str)
        .filter(|n| *n != "hashes.json" && *n != "signature.json")
        .collect();
    let expected_files: BTreeSet<&str> = hashes.files.keys().map(String::as_str).collect();
    if actual_files != expected_files {
        let extra: Vec<&str> = actual_files.difference(&expected_files).copied().collect();
        let missing: Vec<&str> = expected_files.difference(&actual_files).copied().collect();
        return Err(PluginError::new(
            PluginErrorCode::PluginFileSetMismatch,
            format!("extra={extra:?} missing={missing:?}"),
        ));
    }

    // Step 12: streaming SHA-256 + length verification of every registered file
    let mut total_streamed: u64 = 0;
    for (name, expected) in &hashes.files {
        let entry = &archive.entries[name];
        let mut hasher = Sha256::new();
        let streamed = stream_entry(archive.data, entry, expected.size, |chunk| {
            hasher.update(chunk);
            Ok(())
        })
        .map_err(|e| match e {
            ZipError::TooLarge(_) => PluginError::new(
                PluginErrorCode::PluginHashMismatch,
                format!("file {name:?} exceeded declared size {}", expected.size),
            ),
            ZipError::Invalid(m) => {
                PluginError::new(PluginErrorCode::PluginPackageInvalid, format!("{name}: {m}"))
            }
        })?;
        total_streamed = total_streamed.saturating_add(streamed);
        if total_streamed > MAX_UNCOMPRESSED_BYTES {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageTooLarge,
                "decompressed payload exceeds 256 MiB",
            ));
        }
        let digest = hex::encode(hasher.finalize());
        if streamed != expected.size || digest != expected.sha256 {
            return Err(PluginError::new(
                PluginErrorCode::PluginHashMismatch,
                format!("SHA-256 or size mismatch for {name:?}"),
            ));
        }
    }

    // Step 13: host platform, min version, and entrypoint existence
    let _primary = check_manifest_semantics(&manifest, &hashes, opts)?;

    // Step 14: cross-check against index.json entry when installing from registry
    if let Some(idx) = &opts.index_entry {
        let mut mismatches = Vec::new();
        if idx.id != manifest.id {
            mismatches.push("id");
        }
        if idx.version != manifest.version {
            mismatches.push("version");
        }
        if idx.api_version != manifest.original_api_version {
            mismatches.push("apiVersion");
        }
        if idx.kind != manifest.kind {
            mismatches.push("kind");
        }
        let idx_plats: BTreeSet<PluginPlatform> = idx.platforms.iter().copied().collect();
        let man_plats: BTreeSet<PluginPlatform> = manifest.platforms.iter().copied().collect();
        if idx_plats != man_plats {
            mismatches.push("platforms");
        }
        if let Some(idx_perms) = &idx.permissions {
            let ip: BTreeSet<&str> = idx_perms.iter().map(String::as_str).collect();
            let mp: BTreeSet<&str> = manifest.permissions.iter().map(String::as_str).collect();
            if ip != mp {
                mismatches.push("permissions");
            }
        }
        if let Some(signer) = &key_id {
            if idx.key_id != *signer {
                mismatches.push("keyId");
            }
        }
        if !mismatches.is_empty() {
            return Err(PluginError::new(
                PluginErrorCode::PluginIndexMismatch,
                format!("index.json differs from signed package: {}", mismatches.join(",")),
            ));
        }
    }

    let verified = VerifiedPackage {
        manifest,
        raw_manifest,
        hashes,
        signature,
        signature_status,
        key_id,
        package_sha256: pkg_sha256,
        package_size: pkg_size,
    };
    Ok((verified, archive))
}

/// Runs Steps 1–14 of the frozen verification flow in memory without writing
/// any file to disk.
pub fn verify_package(data: &[u8], opts: &VerifyOptions) -> Result<VerifiedPackage, PluginError> {
    verify_package_inner(data, opts).map(|(verified, _)| verified)
}

// ---------------------------------------------------------------------------
// Step 15: Atomic installation, uninstall, listing & load-time re-verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurrentPointerFile {
    schema_version: u32,
    active_version: String,
    record: InstalledPackageRecord,
}

fn random_hex_suffix() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes = (nanos as u64).to_le_bytes();
    }
    hex::encode(bytes)
}

fn write_file_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", random_hex_suffix()));
    fs::write(&tmp, content).map_err(|e| format!("write temp file failed: {e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        fs::write(path, content).map_err(|e2| format!("write file failed: {e} / {e2}"))?;
    }
    Ok(())
}

/// Manages installed `.rhplugin` packages under `<plugins_dir>/<id>/<version>/`
/// while leaving legacy V1 directory plugins (`<plugins_dir>/<id>/manifest.json`)
/// completely untouched.
#[derive(Debug, Clone)]
pub struct PluginPackageManager {
    plugins_dir: PathBuf,
}

impl PluginPackageManager {
    pub fn new(plugins_dir: PathBuf) -> Self {
        Self { plugins_dir }
    }

    pub fn default_user() -> Self {
        Self {
            plugins_dir: user_plugins_dir(),
        }
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Runs the full 15-step verification and atomically extracts the package
    /// to `<plugins_dir>/<id>/<version>/`.
    ///
    /// When `allow_downgrade` is `false` (registry installs/updates), refuses
    /// to replace an installed higher SemVer version.
    pub fn verify_and_install(
        &self,
        data: &[u8],
        opts: &VerifyOptions,
        registry_url: Option<&str>,
        server_url: Option<&str>,
        allow_downgrade: bool,
    ) -> Result<InstalledPackageRecord, PluginError> {
        let (verified, archive) = verify_package_inner(data, opts)?;

        // Check downgrade protection against any currently installed version.
        if !allow_downgrade {
            if let Some(existing) = self.get_installed(&verified.manifest.id) {
                if let (Some(cur_sv), Some(new_sv)) = (
                    SemVer::parse(&existing.version),
                    SemVer::parse(&verified.manifest.version),
                ) {
                    if new_sv < cur_sv {
                        return Err(PluginError::new(
                            PluginErrorCode::PluginVersionIncompatible,
                            format!(
                                "refusing automatic downgrade from {} to {}",
                                existing.version, verified.manifest.version
                            ),
                        ));
                    }
                }
            }
        }

        let plugin_root = self.plugins_dir.join(&verified.manifest.id);
        fs::create_dir_all(&plugin_root).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to create plugin root dir: {e}"),
            )
        })?;

        let version_dir = plugin_root.join(&verified.manifest.version);
        let staging_dir = plugin_root.join(format!(
            ".tmp-{}-{}",
            verified.manifest.version,
            random_hex_suffix()
        ));
        fs::create_dir_all(&staging_dir).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to create staging dir: {e}"),
            )
        })?;

        let extract_result = (|| -> Result<(), PluginError> {
            let canon_staging = fs::canonicalize(&staging_dir).map_err(|e| {
                PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("failed to canonicalize staging dir: {e}"),
                )
            })?;

            // Extract every verified archive entry (hashes.files + hashes.json + optional signature.json).
            for (rel, entry) in &archive.entries {
                if !is_valid_package_path(rel) {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("unsafe path during extraction: {rel:?}"),
                    ));
                }
                let mut dest = staging_dir.clone();
                for seg in rel.split('/') {
                    dest.push(seg);
                }
                let parent = dest.parent().ok_or_else(|| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        "invalid extraction parent path",
                    )
                })?;
                fs::create_dir_all(parent).map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("failed to create parent dir: {e}"),
                    )
                })?;
                let canon_parent = fs::canonicalize(parent).map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("failed to canonicalize parent dir: {e}"),
                    )
                })?;
                if !canon_parent.starts_with(&canon_staging) {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("secondary zip-slip check failed for {rel:?}"),
                    ));
                }

                let mut out_file = File::create(&dest).map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("failed to create {rel:?}: {e}"),
                    )
                })?;
                let limit = entry.uncompressed_size.min(MAX_UNCOMPRESSED_BYTES);
                stream_entry(archive.data, entry, limit, |chunk| {
                    out_file
                        .write_all(chunk)
                        .map_err(|e| ZipError::Invalid(format!("write failed: {e}")))
                })
                .map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("failed to extract {rel:?}: {e:?}"),
                    )
                })?;
                out_file.flush().map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("failed to flush {rel:?}: {e}"),
                    )
                })?;

                #[cfg(unix)]
                if verified.manifest.kind == PluginKind::Sidecar
                    && verified.manifest.entrypoints.values().any(|p| p == rel)
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
                }
            }
            Ok(())
        })();

        if let Err(err) = extract_result {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        // Atomic swap into `<plugins_dir>/<id>/<version>/`.
        let mut backup_dir: Option<PathBuf> = None;
        if version_dir.exists() {
            let bak = plugin_root.join(format!(
                ".old-{}-{}",
                verified.manifest.version,
                random_hex_suffix()
            ));
            if let Err(e) = fs::rename(&version_dir, &bak) {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageInvalid,
                    format!("failed to replace existing version dir: {e}"),
                ));
            }
            backup_dir = Some(bak);
        }

        if let Err(e) = fs::rename(&staging_dir, &version_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            if let Some(bak) = backup_dir {
                let _ = fs::rename(&bak, &version_dir);
            }
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to finalize plugin installation: {e}"),
            ));
        }

        if let Some(bak) = backup_dir {
            let _ = fs::remove_dir_all(&bak);
        }

        let record = InstalledPackageRecord {
            id: verified.manifest.id.clone(),
            version: verified.manifest.version.clone(),
            api_version: verified.manifest.original_api_version,
            kind: verified.manifest.kind,
            name: verified.manifest.name.clone(),
            description: verified.manifest.description.clone(),
            platforms: verified.manifest.platforms.clone(),
            permissions: verified.manifest.permissions.clone(),
            capabilities: verified.manifest.capabilities.clone(),
            ui_mode: verified.manifest.ui.mode,
            ui_slots: verified.manifest.ui.slots.clone(),
            signature_status: verified.signature_status,
            key_id: verified.key_id.clone(),
            registry_url: registry_url.map(|s| s.to_string()),
            server_url: server_url.map(|s| s.to_string()),
            package_sha256: verified.package_sha256,
            installed_at: utc_now_rfc3339(),
            package_dir: version_dir.clone(),
        };

        let pointer = CurrentPointerFile {
            schema_version: 1,
            active_version: record.version.clone(),
            record: record.clone(),
        };
        let ptr_json = serde_json::to_vec_pretty(&pointer).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to serialize install pointer: {e}"),
            )
        })?;
        if let Err(e) = write_file_atomic(&plugin_root.join("current.json"), &ptr_json) {
            return Err(PluginError::new(PluginErrorCode::PluginPackageInvalid, e));
        }

        // Best-effort cleanup of superseded version directories.
        if let Ok(entries) = fs::read_dir(&plugin_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p != version_dir {
                    let _ = fs::remove_dir_all(&p);
                }
            }
        }

        Ok(record)
    }

    /// Lists all V2 `.rhplugin`-installed packages (sorted by plugin ID).
    pub fn list_installed(&self) -> Vec<InstalledPackageRecord> {
        let Ok(entries) = fs::read_dir(&self.plugins_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            if let Some(rec) = self.read_pointer(&dir) {
                out.push(rec);
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Returns the installed record for `plugin_id`, if installed via `.rhplugin`.
    pub fn get_installed(&self, plugin_id: &str) -> Option<InstalledPackageRecord> {
        if !sanitize_plugin_id(plugin_id) {
            return None;
        }
        let dir = self.plugins_dir.join(plugin_id);
        self.read_pointer(&dir)
    }

    fn read_pointer(&self, plugin_root: &Path) -> Option<InstalledPackageRecord> {
        let raw = fs::read_to_string(plugin_root.join("current.json")).ok()?;
        let ptr: CurrentPointerFile = serde_json::from_str(&raw).ok()?;
        if ptr.schema_version != 1
            || !sanitize_plugin_id(&ptr.record.id)
            || !is_valid_package_path(&ptr.active_version)
            || ptr.active_version.contains('/')
        {
            return None;
        }
        let pkg_dir = plugin_root.join(&ptr.active_version);
        if !pkg_dir.is_dir() {
            return None;
        }
        let mut rec = ptr.record;
        rec.package_dir = pkg_dir;
        Some(rec)
    }

    /// Uninstalls a V2 `.rhplugin`-installed package by ID. Refuses to delete
    /// pure legacy V1 directories (those without `current.json`).
    pub fn uninstall(&self, plugin_id: &str) -> Result<bool, PluginError> {
        if !sanitize_plugin_id(plugin_id) {
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageUnsafePath,
                format!("invalid plugin id {plugin_id:?}"),
            ));
        }
        let plugin_root = self.plugins_dir.join(plugin_id);
        if !plugin_root.join("current.json").is_file() {
            return Ok(false);
        }
        fs::remove_dir_all(&plugin_root).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to remove plugin directory: {e}"),
            )
        })?;
        Ok(true)
    }

    /// Load-time re-verification (spec §4.5 "加载期复验").
    ///
    /// Downstream hosts (`wasmtime` in desktop#6, WebExtension in desktop#7,
    /// `sidecar` in desktop#8) call this before loading/executing a package.
    /// Re-verifies manifest, hashes, signature/trust/revocation, dev_mode gate,
    /// symlink/path-escape defenses, and every file's on-disk SHA-256 & size.
    pub fn load_verified_package(
        &self,
        plugin_id: &str,
        opts: &VerifyOptions,
    ) -> Result<VerifiedInstalledPackage, PluginError> {
        let record = self.get_installed(plugin_id).ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginNotFound,
                format!("plugin {plugin_id:?} is not installed"),
            )
        })?;
        let pkg_dir = record.package_dir.clone();
        let canon_pkg = fs::canonicalize(&pkg_dir).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to resolve installed package dir: {e}"),
            )
        })?;

        let read_disk_json = |rel: &str, code: PluginErrorCode| -> Result<Value, PluginError> {
            let path = pkg_dir.join(rel);
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| PluginError::new(code, format!("missing {rel}: {e}")))?;
            if meta.file_type().is_symlink() {
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("{rel} must not be a symlink"),
                ));
            }
            if meta.len() > MAX_JSON_BYTES {
                return Err(PluginError::new(code, format!("{rel} exceeds 1 MiB")));
            }
            let bytes = fs::read(&path)
                .map_err(|e| PluginError::new(code, format!("failed to read {rel}: {e}")))?;
            strict_parse(&bytes).map_err(|e| PluginError::new(code, format!("{rel}: {e}")))
        };

        let raw_manifest = read_disk_json("manifest.json", PluginErrorCode::PluginManifestInvalid)?;
        let api_version = raw_manifest
            .as_object()
            .and_then(|o| o.get("apiVersion"))
            .and_then(Value::as_i64);
        if !matches!(api_version, Some(1) | Some(2)) {
            return Err(PluginError::new(
                PluginErrorCode::PluginApiVersionUnsupported,
                format!("unsupported manifest apiVersion={api_version:?}"),
            ));
        }
        let manifest = if api_version == Some(2) {
            validate_and_parse_manifest_v2(&raw_manifest)
                .map_err(|e| PluginError::new(PluginErrorCode::PluginManifestInvalid, e))?
        } else {
            validate_and_normalize_manifest_v1(&raw_manifest)
                .map_err(|e| PluginError::new(PluginErrorCode::PluginManifestInvalid, e))?
        };
        if manifest.id != record.id || manifest.version != record.version {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                "on-disk manifest id/version differs from install record",
            ));
        }

        let raw_hashes = read_disk_json("hashes.json", PluginErrorCode::PluginHashesInvalid)?;
        let hashes = validate_and_parse_hashes(&raw_hashes)
            .map_err(|e| PluginError::new(PluginErrorCode::PluginHashesInvalid, e))?;

        let sig_path = pkg_dir.join("signature.json");
        let raw_sig = if sig_path.exists() {
            Some(read_disk_json(
                "signature.json",
                PluginErrorCode::PluginSignatureInvalid,
            )?)
        } else {
            None
        };
        let (_, signature_status, key_id) =
            verify_signature_block(&raw_manifest, &raw_hashes, raw_sig.as_ref(), opts)?;

        // Walk installed package_dir to ensure no unexpected files or symlinks were added on disk.
        let mut disk_files = BTreeSet::new();
        let mut stack = vec![(pkg_dir.clone(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| {
                PluginError::new(
                    PluginErrorCode::PluginPackageInvalid,
                    format!("failed to scan installed package dir: {e}"),
                )
            })?;
            for ent in entries {
                let ent = ent.map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("failed to read installed dir entry: {e}"),
                    )
                })?;
                let path = ent.path();
                let meta = fs::symlink_metadata(&path).map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("failed to stat installed entry: {e}"),
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("symlink detected in installed package: {}", path.display()),
                    ));
                }
                let name = ent.file_name();
                let name_str = name.to_str().ok_or_else(|| {
                    PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        "non-UTF-8 filename in installed package",
                    )
                })?;
                let rel = if prefix.is_empty() {
                    name_str.to_string()
                } else {
                    format!("{prefix}/{name_str}")
                };
                if meta.is_dir() {
                    stack.push((path, rel));
                } else if meta.is_file() {
                    if rel != "hashes.json" && rel != "signature.json" {
                        disk_files.insert(rel);
                    }
                } else {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginPackageUnsafePath,
                        format!("non-regular file in installed package: {rel:?}"),
                    ));
                }
            }
        }
        let expected_set: BTreeSet<String> = hashes.files.keys().cloned().collect();
        if disk_files != expected_set {
            let extra: Vec<&String> = disk_files.difference(&expected_set).collect();
            let missing: Vec<&String> = expected_set.difference(&disk_files).collect();
            return Err(PluginError::new(
                PluginErrorCode::PluginFileSetMismatch,
                format!("on-disk file set mismatch: extra={extra:?} missing={missing:?}"),
            ));
        }

        // Re-verify every file listed in hashes.json on disk.
        for (rel, expected) in &hashes.files {
            if !is_valid_package_path(rel) {
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("unsafe path {rel:?}"),
                ));
            }
            let mut full = pkg_dir.clone();
            for seg in rel.split('/') {
                full.push(seg);
            }
            let meta = fs::symlink_metadata(&full).map_err(|_| {
                PluginError::new(
                    PluginErrorCode::PluginFileSetMismatch,
                    format!("installed file {rel:?} is missing"),
                )
            })?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("installed file {rel:?} is not a regular file"),
                ));
            }
            let canon_file = fs::canonicalize(&full).map_err(|e| {
                PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("cannot canonicalize {rel:?}: {e}"),
                )
            })?;
            if !canon_file.starts_with(&canon_pkg) {
                return Err(PluginError::new(
                    PluginErrorCode::PluginPackageUnsafePath,
                    format!("installed file {rel:?} escapes package dir"),
                ));
            }
            if meta.len() != expected.size {
                return Err(PluginError::new(
                    PluginErrorCode::PluginHashMismatch,
                    format!("on-disk size mismatch for {rel:?}"),
                ));
            }
            let file = File::open(&full).map_err(|e| {
                PluginError::new(
                    PluginErrorCode::PluginHashMismatch,
                    format!("failed to open {rel:?}: {e}"),
                )
            })?;
            let mut reader = BufReader::new(file);
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let n = reader.read(&mut buf).map_err(|e| {
                    PluginError::new(
                        PluginErrorCode::PluginHashMismatch,
                        format!("failed to read {rel:?}: {e}"),
                    )
                })?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > expected.size {
                    return Err(PluginError::new(
                        PluginErrorCode::PluginHashMismatch,
                        format!("on-disk file {rel:?} grew past expected size"),
                    ));
                }
                hasher.update(&buf[..n]);
            }
            let digest = hex::encode(hasher.finalize());
            if total != expected.size || digest != expected.sha256 {
                return Err(PluginError::new(
                    PluginErrorCode::PluginHashMismatch,
                    format!("on-disk SHA-256 mismatch for {rel:?}"),
                ));
            }
        }

        let primary_rel = check_manifest_semantics(&manifest, &hashes, opts)?;
        let mut entrypoint_path = pkg_dir.clone();
        for seg in primary_rel.split('/') {
            entrypoint_path.push(seg);
        }

        let mut updated_record = record;
        updated_record.signature_status = signature_status;
        updated_record.key_id = key_id.clone();

        Ok(VerifiedInstalledPackage {
            record: updated_record,
            manifest,
            hashes,
            signature_status,
            key_id,
            package_dir: pkg_dir,
            entrypoint_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_follows_semver2() {
        let ordered = [
            "0.1.0-alpha",
            "0.1.0-alpha.1",
            "0.1.0-alpha.beta",
            "0.1.0-beta",
            "0.1.0-beta.2",
            "0.1.0-beta.11",
            "0.1.0-rc.1",
            "0.1.0",
            "0.2.0",
            "1.0.0",
        ];
        let parsed: Vec<SemVer> = ordered.iter().map(|s| SemVer::parse(s).unwrap()).collect();
        for w in parsed.windows(2) {
            assert!(w[0] < w[1], "{:?} should be < {:?}", w[0], w[1]);
        }
        // Build metadata ignored in precedence
        assert_eq!(
            SemVer::parse("1.0.0+build.1").unwrap().cmp(&SemVer::parse("1.0.0+build.2").unwrap()),
            Ordering::Equal
        );
        // Leading zeros rejected
        assert!(SemVer::parse("01.0.0").is_none());
        assert!(SemVer::parse("1.0").is_none());
    }

    #[test]
    fn package_path_rules() {
        assert!(is_valid_package_path("manifest.json"));
        assert!(is_valid_package_path("ui/assets/icon.png"));
        assert!(!is_valid_package_path(""));
        assert!(!is_valid_package_path("/etc/passwd"));
        assert!(!is_valid_package_path("../evil.txt"));
        assert!(!is_valid_package_path("a/../b"));
        assert!(!is_valid_package_path("./a"));
        assert!(!is_valid_package_path("a\\b.txt"));
        assert!(!is_valid_package_path("C:foo"));
        assert!(!is_valid_package_path("a//b"));
        assert!(!is_valid_package_path("dir/"));
        assert!(!is_valid_package_path("a\nb"));
        assert!(!is_valid_package_path(&"a".repeat(241)));
    }

    #[test]
    fn utc_timestamp_validation() {
        assert!(is_valid_utc_timestamp("2026-12-23T12:00:00Z"));
        assert!(is_valid_utc_timestamp("2024-02-29T23:59:59Z"));
        assert!(!is_valid_utc_timestamp("2026-02-29T12:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-12-23T12:00:00.123Z"));
        assert!(!is_valid_utc_timestamp("2026-12-23T12:00:00+08:00"));
        assert!(!is_valid_utc_timestamp("yesterday"));
    }
}
