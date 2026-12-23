//! Pure-Rust RushHushPluginBridge protocol, 10-step host enforcement,
//! custom-protocol sandbox resolver, `storage.kv` persistence, SSRF-safe
//! `net.fetch` executor, and JS SDK / theme CSSOM init script generator.
//!
//! Normative text: `rushhush-docs/specs/plugin-bridge-sdk.md` (§2–§7) and
//! `rushhush-docs/specs/schemas/plugin-bridge-message.schema.json`.
//!
//! Architectural invariant: this module lives in `rushhush-core` and MUST
//! remain 100% UI/WebView-free (zero `wry` / `tao` / `iced` dependencies).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::api_client::{Channel, ChatMessage, VoiceMemberState};
use crate::config_store;
use crate::plugin_package::{
    is_valid_package_path, is_valid_v2_plugin_id, FileHashEntry, PluginError, PluginErrorCode,
    PluginKind, VerifiedInstalledPackage, ALLOWED_UI_SLOTS,
};
use crate::plugin_trust::utc_now_rfc3339;

// ---------------------------------------------------------------------------
// Normative constants (§2–§6)
// ---------------------------------------------------------------------------

pub const BRIDGE_PROTOCOL_VERSION: i64 = 1;
pub const MAX_PLUGIN_TO_HOST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_HOST_TO_PLUGIN_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_IN_FLIGHT_REQUESTS: usize = 32;
pub const MAX_CONCURRENT_NET_FETCH: usize = 4;
pub const DEFAULT_SDK_TIMEOUT_MS: u64 = 10_000;
pub const MAX_METHOD_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_NET_FETCH_TIMEOUT_MS: u64 = 15_000;
pub const MAX_NET_FETCH_TIMEOUT_MS: u64 = 30_000;
pub const MAX_NET_FETCH_REQ_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_NET_FETCH_RESP_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_NET_FETCH_REDIRECTS: usize = 3;
pub const MAX_STORAGE_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_STORAGE_NAMESPACE_BYTES: usize = 1024 * 1024;
pub const MAX_STORAGE_KEYS_PER_NAMESPACE: usize = 1024;
pub const MAX_AUDIT_ENTRIES: usize = 256;
pub const MAX_SAFE_SEQ: i64 = (1_i64 << 53) - 1;
pub const MAX_PLAY_CLIP_BASE64_LEN: usize = 700_000;
pub const MAX_PLAY_CLIP_BYTES: usize = crate::native_audio::MAX_PLUGIN_CLIP_BYTES;
pub const MAX_PLAY_CLIP_DURATION_MS: u32 = crate::native_audio::MAX_PLUGIN_CLIP_DURATION_MS;
pub const PLAY_CLIP_SAMPLE_RATE: i64 = 48_000;
pub const PLAY_CLIP_COOLDOWN_MS: u64 = crate::native_audio::PLUGIN_CLIP_COOLDOWN_MS;

pub const CUSTOM_PROTOCOL_SCHEME: &str = "rhplugin";

/// Verbatim strict Content-Security-Policy baseline (§2.4).
/// Must be attached to EVERY custom-protocol response (including 404/405).
pub const STRICT_CSP_HEADER: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; media-src 'self' blob:; connect-src 'self'; worker-src 'self'; frame-src 'none'; child-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; manifest-src 'none'";

/// The 7 permissions exposed over RushHushPluginBridge (§4.1).
pub const BRIDGE_EXPOSED_PERMISSIONS: &[&str] = &[
    "voice.state",
    "channel.read",
    "message.read",
    "message.send",
    "storage.kv",
    "ui.slots",
    "net.http",
];

/// Sidecar-only permissions forbidden on `kind: web-extension` (§4.1).
pub const BRIDGE_UNEXPOSED_PERMISSIONS: &[&str] = &["ipc.control", "net.local_loopback"];

/// Files that MUST NEVER be served over the custom protocol (always 404, §2.2).
pub const PROTOCOL_BLOCKED_FILES: &[&str] = &["manifest.json", "hashes.json", "signature.json"];

pub const GRAPHITE_DARK_THEME_NAME: &str = "graphite-dark";

/// All 37 normative `--rh-*` CSS custom properties (§6).
pub const GRAPHITE_DARK_THEME_VARS: &[(&str, &str); 37] = &[
    ("--rh-bg-rail", "#1A1C1F"),
    ("--rh-bg-input", "#1F2225"),
    ("--rh-bg-recessed", "#292B2F"),
    ("--rh-bg-panel", "#2E3137"),
    ("--rh-bg-canvas", "#36393E"),
    ("--rh-bg-surface", "#3B3F47"),
    ("--rh-bg-hover", "#464B55"),
    ("--rh-bg-button", "#4F545C"),
    ("--rh-bg-popover", "#0F1214F5"),
    ("--rh-opacity-hover", "#FFFFFF0A"),
    ("--rh-opacity-active", "#FFFFFF14"),
    ("--rh-line-divider", "#303237"),
    ("--rh-border-subtle", "#3E414B"),
    ("--rh-border-strong", "#4F545C"),
    ("--rh-text-primary", "#FFFFFF"),
    ("--rh-text-secondary", "#D2D3D7"),
    ("--rh-text-muted", "#8B8D94"),
    ("--rh-text-disabled", "#55565A"),
    ("--rh-brand-fill", "#2D7D46"),
    ("--rh-brand-text", "#7DD95E"),
    (
        "--rh-brand-h",
        "linear-gradient(270deg, #87A96D, #409B72 57.72%, #286E81)",
    ),
    ("--rh-status-p2p", "#7DD95E"),
    ("--rh-status-p2p-soft", "#253A2B"),
    ("--rh-accent-sfu", "#4AA3E8"),
    ("--rh-accent-sfu-soft", "#233747"),
    ("--rh-status-relay", "#FFB40A"),
    ("--rh-status-relay-soft", "#3F351E"),
    ("--rh-status-danger", "#F64E54"),
    ("--rh-status-danger-soft", "#42282B"),
    ("--rh-status-danger-fill", "#D83C3F"),
    (
        "--rh-font-family",
        "system-ui, -apple-system, \"Segoe UI\", \"PingFang SC\", \"Microsoft YaHei\", \"Noto Sans CJK SC\", sans-serif",
    ),
    (
        "--rh-font-family-mono",
        "ui-monospace, \"Cascadia Mono\", \"SF Mono\", Menlo, Consolas, monospace",
    ),
    ("--rh-font-size", "14px"),
    ("--rh-radius-sm", "4px"),
    ("--rh-radius-md", "8px"),
    ("--rh-radius-lg", "12px"),
    ("--rh-shadow-popover", "0 6px 20px rgba(0, 0, 0, 0.5)"),
];

/// Theme payload returned in `HostContext.theme` and `theme.changed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeTheme {
    pub name: String,
    pub variables: BTreeMap<String, String>,
}

impl BridgeTheme {
    pub fn graphite_dark() -> Self {
        let mut variables = BTreeMap::new();
        for (k, v) in GRAPHITE_DARK_THEME_VARS {
            variables.insert((*k).to_string(), (*v).to_string());
        }
        Self {
            name: GRAPHITE_DARK_THEME_NAME.to_string(),
            variables,
        }
    }
}

// ---------------------------------------------------------------------------
// Per-plugin custom protocol origin & safe file resolver (§2.2, §2.4)
// ---------------------------------------------------------------------------

/// Computes `<h> = "p" + hex_lower(SHA-256(UTF-8 plugin_id))[..32]` (§2.2).
pub fn plugin_origin_host(plugin_id: &str) -> String {
    let digest = hex::encode(Sha256::digest(plugin_id.as_bytes()));
    format!("p{}", &digest[..32])
}

/// Computes the canonical plugin origin for either Windows (`use_https_scheme(true)`)
/// or macOS/Linux (§2.2).
/// - macOS / Linux: `rhplugin://<h>`
/// - Windows (`with_https_scheme(true)`): `https://rhplugin.<h>`
pub fn plugin_origin_for_platform(plugin_id: &str, windows_https_scheme: bool) -> String {
    let h = plugin_origin_host(plugin_id);
    if windows_https_scheme {
        format!("https://{CUSTOM_PROTOCOL_SCHEME}.{h}")
    } else {
        format!("{CUSTOM_PROTOCOL_SCHEME}://{h}")
    }
}

/// Returns the canonical plugin origin for the current compile target OS.
pub fn plugin_origin(plugin_id: &str) -> String {
    plugin_origin_for_platform(plugin_id, cfg!(target_os = "windows"))
}

/// Returns the `rhplugin://<h>/<ui.entry>` URL passed into `wry::WebViewBuilder::with_url`.
/// On Windows with `with_https_scheme(true)`, `wry` transparently rewrites this to
/// `https://rhplugin.<h>/<ui.entry>`.
pub fn plugin_entry_wry_url(plugin_id: &str, ui_entry: &str) -> String {
    let h = plugin_origin_host(plugin_id);
    let entry = ui_entry.trim_start_matches('/');
    format!("{CUSTOM_PROTOCOL_SCHEME}://{h}/{entry}")
}

/// Extracts normalized `<scheme>://<host>[:<non-default-port>]` origin from a URL.
/// Returns `None` for non-hierarchical schemes (`data:`, `javascript:`, `about:`,
/// `file:`) or URLs with userinfo / empty host.
pub fn extract_origin(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    if scheme == "file" || scheme == "javascript" || scheme == "data" || scheme == "about" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return None;
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let (v6, tail) = after_open.split_once(']')?;
        let port = if let Some(p) = tail.strip_prefix(':') {
            Some(p.parse::<u16>().ok()?)
        } else if tail.is_empty() {
            None
        } else {
            return None;
        };
        (format!("[{}]", v6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.is_empty() {
            return None;
        }
        (h.to_ascii_lowercase(), Some(p.parse::<u16>().ok()?))
    } else {
        (authority.to_ascii_lowercase(), None)
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let port_suffix = match (scheme.as_str(), port) {
        ("https", Some(443)) | ("http", Some(80)) | (_, None) => String::new(),
        (_, Some(p)) => format!(":{p}"),
    };
    Some(format!("{scheme}://{host}{port_suffix}"))
}

/// Returns true iff `candidate_url`'s origin exactly equals `expected_origin`.
pub fn is_same_plugin_origin(candidate_url: &str, expected_origin: &str) -> bool {
    let Some(cand) = extract_origin(candidate_url) else {
        return false;
    };
    let Some(exp) = extract_origin(expected_origin) else {
        return false;
    };
    cand == exp
}

/// Maps a package-relative file path to its whitelisted `Content-Type` (§2.2).
pub fn content_type_for_path(rel_path: &str) -> &'static str {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "webm" => "video/webm",
        "mp4" => "video/mp4",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Platform-agnostic HTTP response produced by [`PluginProtocolHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ProtocolResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn security_headers(content_type: &str) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_string(), content_type.to_string()),
        (
            "Content-Security-Policy".to_string(),
            STRICT_CSP_HEADER.to_string(),
        ),
        ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        (
            "Cross-Origin-Opener-Policy".to_string(),
            "same-origin".to_string(),
        ),
        ("Referrer-Policy".to_string(), "no-referrer".to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ]
}

fn percent_decode_path_strict(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let decoded = ((hi << 4) | lo) as u8;
            // Reject encoded NUL, '/', or '\' to prevent traversal obfuscation.
            if decoded == 0 || decoded == b'/' || decoded == b'\\' {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Safe custom-protocol file resolver for one verified `web-extension` package (§2.2, §2.4).
#[derive(Debug, Clone)]
pub struct PluginProtocolHandler {
    origin_host: String,
    package_dir: PathBuf,
    canon_package_dir: PathBuf,
    registered_files: BTreeMap<String, FileHashEntry>,
}

impl PluginProtocolHandler {
    pub fn from_verified_package(pkg: &VerifiedInstalledPackage) -> Result<Self, PluginError> {
        if pkg.manifest.kind != PluginKind::WebExtension {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                "protocol handler requires kind=web-extension",
            ));
        }
        Self::new(&pkg.manifest.id, pkg.package_dir.clone(), pkg.hashes.files.clone())
    }

    pub fn new(
        plugin_id: &str,
        package_dir: PathBuf,
        registered_files: BTreeMap<String, FileHashEntry>,
    ) -> Result<Self, PluginError> {
        let canon_package_dir = fs::canonicalize(&package_dir).map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("cannot canonicalize plugin dir: {e}"),
            )
        })?;
        Ok(Self {
            origin_host: plugin_origin_host(plugin_id),
            package_dir,
            canon_package_dir,
            registered_files,
        })
    }

    pub fn origin_host(&self) -> &str {
        &self.origin_host
    }

    /// Resolves a custom-protocol request. ALWAYS attaches the verbatim
    /// `STRICT_CSP_HEADER` and mandatory security headers to EVERY response
    /// (including 404/405).
    pub fn handle_request(&self, method: &str, uri: &str) -> ProtocolResponse {
        let not_found = || ProtocolResponse {
            status: 404,
            headers: security_headers("text/plain; charset=utf-8"),
            body: b"Not Found".to_vec(),
        };

        let is_head = method.eq_ignore_ascii_case("HEAD");
        if !method.eq_ignore_ascii_case("GET") && !is_head {
            return ProtocolResponse {
                status: 405,
                headers: security_headers("text/plain; charset=utf-8"),
                body: b"Method Not Allowed".to_vec(),
            };
        }

        // Extract and verify host & relative path from URI.
        let Some(raw_path) = self.extract_and_verify_uri_path(uri) else {
            return not_found();
        };

        // Strip query string and fragment before decoding path.
        let before_frag = raw_path.split('#').next().unwrap_or(raw_path);
        let before_query = before_frag.split('?').next().unwrap_or(before_frag);
        let stripped = before_query.strip_prefix('/').unwrap_or(before_query);
        if stripped.is_empty() {
            return not_found();
        }
        let Some(rel) = percent_decode_path_strict(stripped) else {
            return not_found();
        };

        // Explicitly block metadata files (case-insensitive for Windows/macOS).
        if PROTOCOL_BLOCKED_FILES
            .iter()
            .any(|b| rel.eq_ignore_ascii_case(b))
        {
            return not_found();
        }

        // Reject unsafe paths (traversal, drive letters, backslashes, NUL, etc.).
        if !is_valid_package_path(&rel) {
            return not_found();
        }

        // Must be registered in hashes.json (no directory listing or extra files).
        let Some(expected) = self.registered_files.get(&rel) else {
            return not_found();
        };

        // Build path segment-by-segment, verify regular file (no symlink), and
        // ensure canonical path stays within canon_package_dir.
        let mut full = self.package_dir.clone();
        for seg in rel.split('/') {
            full.push(seg);
        }
        let Ok(meta) = fs::symlink_metadata(&full) else {
            return not_found();
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return not_found();
        }
        let Ok(canon_file) = fs::canonicalize(&full) else {
            return not_found();
        };
        if !canon_file.starts_with(&self.canon_package_dir) {
            return not_found();
        }

        // Read & verify size + SHA-256 against hashes.json to block TOCTOU tampering.
        let Ok(bytes) = fs::read(&canon_file) else {
            return not_found();
        };
        if bytes.len() as u64 != expected.size {
            return not_found();
        }
        let digest = hex::encode(Sha256::digest(&bytes));
        if digest != expected.sha256 {
            return not_found();
        }

        let content_type = content_type_for_path(&rel);
        ProtocolResponse {
            status: 200,
            headers: security_headers(content_type),
            body: if is_head { Vec::new() } else { bytes },
        }
    }

    fn extract_and_verify_uri_path<'a>(&self, uri: &'a str) -> Option<&'a str> {
        let trimmed = uri.trim();
        let (scheme_raw, rest) = trimmed.split_once("://")?;
        let scheme = scheme_raw.to_ascii_lowercase();
        let path_start = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..path_start];
        if authority.contains('@') || authority.contains('\\') {
            return None;
        }
        let host = authority
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let expected_windows_host = format!("{CUSTOM_PROTOCOL_SCHEME}.{}", self.origin_host);
        let host_ok = match scheme.as_str() {
            CUSTOM_PROTOCOL_SCHEME => host == self.origin_host,
            "https" => host == expected_windows_host,
            _ => false,
        };
        if !host_ok {
            return None;
        }
        Some(&rest[path_start..])
    }
}

// ---------------------------------------------------------------------------
// Bridge JSON parser (allows finite floats, rejects duplicate keys / BOM / NaN)
// ---------------------------------------------------------------------------

struct BridgeJsonValue(Value);

impl<'de> serde::Deserialize<'de> for BridgeJsonValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(BridgeJsonVisitor)
            .map(BridgeJsonValue)
    }
}

struct BridgeJsonVisitor;

impl<'de> Visitor<'de> for BridgeJsonVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("valid UTF-8 JSON without duplicate keys or non-finite numbers")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        if !v.is_finite() {
            return Err(E::custom("non-finite floating point number is not allowed"));
        }
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite floating point number is not allowed"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(BridgeJsonValue(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate JSON key {key:?}")));
            }
            let BridgeJsonValue(v) = map.next_value()?;
            out.insert(key, v);
        }
        Ok(Value::Object(out))
    }
}

/// Parses Bridge JSON text (§3.1): allows finite floats (e.g. `storage.set`),
/// rejects UTF-8 BOM, invalid UTF-8, duplicate object keys, `NaN`/`Infinity`,
/// and trailing characters.
pub fn parse_bridge_json(data: &[u8]) -> Result<Value, String> {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err("UTF-8 BOM is not allowed".to_string());
    }
    if std::str::from_utf8(data).is_err() {
        return Err("invalid UTF-8".to_string());
    }
    let mut de = serde_json::Deserializer::from_slice(data);
    let BridgeJsonValue(v) =
        BridgeJsonValue::deserialize(&mut de).map_err(|e| format!("invalid JSON: {e}"))?;
    de.end().map_err(|e| format!("trailing JSON content: {e}"))?;
    Ok(v)
}

// ---------------------------------------------------------------------------
// Pattern validators & Error/Method/Event enums (§3–§4)
// ---------------------------------------------------------------------------

/// Validates a strict CIDR-less canonical dotted-quad IPv4 address matching
/// `^(?:(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])$`.
pub fn is_valid_dotted_quad_ipv4(s: &str) -> bool {
    let mut parts = s.split('.');
    for _ in 0..4 {
        let Some(oct) = parts.next() else {
            return false;
        };
        if oct.is_empty() || oct.len() > 3 || !oct.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if oct.len() > 1 && oct.starts_with('0') {
            return false;
        }
        if oct.parse::<u8>().is_err() {
            return false;
        }
    }
    parts.next().is_none()
}

/// Strips any `/prefix` CIDR suffix (accepting only valid IPv4 prefix lengths
/// `0..=32`) and returns a canonical dotted-quad IPv4 string, or `None` if invalid.
pub fn sanitize_virtual_ipv4(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    let bare = match s.split_once('/') {
        Some((ip, prefix)) => {
            let p = prefix.trim();
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if p.parse::<u8>().ok()? > 32 {
                return None;
            }
            ip.trim()
        }
        None => s,
    };
    is_valid_dotted_quad_ipv4(bare).then(|| bare.to_string())
}

/// Validates a Game LAN channel ID against `^[A-Za-z0-9_-]{1,64}$`.
pub fn sanitize_game_lan_channel_id(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    is_valid_id_token(s).then(|| s.to_string())
}

/// `^[A-Za-z0-9_-]{1,64}$` (used for both `requestId` and `entityId`).
pub fn is_valid_id_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `^[A-Z][A-Z0-9_]{2,63}$`.
pub fn is_valid_error_code(s: &str) -> bool {
    let b = s.as_bytes();
    (3..=64).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// `^[A-Za-z0-9._-]{1,64}$` (used for `params.voice.playClip.clipId`).
pub fn is_valid_clip_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates standard padded RFC 4648 Base64 matching:
/// `^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=|[A-Za-z0-9+/]{4})$`
/// with `minLength: 4`, `maxLength: 700000`.
pub fn is_valid_padded_base64(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 4 || b.len() > MAX_PLAY_CLIP_BASE64_LEN || b.len() % 4 != 0 {
        return false;
    }
    let is_b64 = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/';
    if !b[..b.len() - 4].iter().all(|&c| is_b64(c)) {
        return false;
    }
    let tail = &b[b.len() - 4..];
    (is_b64(tail[0]) && is_b64(tail[1]) && tail[2] == b'=' && tail[3] == b'=')
        || (is_b64(tail[0]) && is_b64(tail[1]) && is_b64(tail[2]) && tail[3] == b'=')
        || tail.iter().all(|&c| is_b64(c))
}

/// Validates `$defs.voicePlayClipResult`.
pub fn validate_voice_play_clip_result(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("voicePlayClipResult must be object")?;
    check_allowed_keys(
        obj,
        &["accepted", "durationMs", "cooldownMs"],
        "voicePlayClipResult",
    )?;
    if !obj.get("accepted").is_some_and(Value::is_boolean) {
        return Err("voicePlayClipResult.accepted must be boolean".into());
    }
    let dur = obj
        .get("durationMs")
        .ok_or_else(|| "voicePlayClipResult.durationMs required".to_string())
        .and_then(|x| require_exact_i64(x, "durationMs"))?;
    if !(0..=MAX_PLAY_CLIP_DURATION_MS as i64).contains(&dur) {
        return Err("voicePlayClipResult.durationMs must be 0..=5000".into());
    }
    if let Some(cd) = obj.get("cooldownMs") {
        let n = require_exact_i64(cd, "cooldownMs")?;
        if n < 0 {
            return Err("voicePlayClipResult.cooldownMs must be >= 0".into());
        }
    }
    Ok(())
}

/// `^[A-Za-z0-9._:-]{1,128}$`.
pub fn is_valid_storage_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// `^[A-Za-z0-9._:-]*$` with `len <= 128`.
pub fn is_valid_storage_prefix(s: &str) -> bool {
    s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// `^[A-Za-z0-9!#$%&'*+.^_`|~-]{1,64}$` (RFC 9110 HTTP token).
pub fn is_valid_http_header_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                )
        })
}

/// `^--rh-[a-z0-9-]+$`.
pub fn is_valid_theme_var_name(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("--rh-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validates RFC 3339 date-time string (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|±HH:MM)`).
pub fn is_valid_rfc3339_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 {
        return false;
    }
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let sl = &b[r];
        if !sl.iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        std::str::from_utf8(sl).ok()?.parse::<u32>().ok()
    };
    let Some(year) = digits(0..4) else { return false };
    let Some(month) = digits(5..7) else { return false };
    let Some(day) = digits(8..10) else { return false };
    let Some(hour) = digits(11..13) else { return false };
    let Some(min) = digits(14..16) else { return false };
    let Some(sec) = digits(17..19) else { return false };
    if !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 60 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => return false,
    };
    if !(1..=max_day).contains(&day) {
        return false;
    }
    let mut idx = 19;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return false;
        }
    }
    let tz = &b[idx..];
    if tz == b"Z" || tz == b"z" {
        return true;
    }
    if tz.len() == 6 && (tz[0] == b'+' || tz[0] == b'-') && tz[3] == b':' {
        let hh = std::str::from_utf8(&tz[1..3]).ok().and_then(|v| v.parse::<u32>().ok());
        let mm = std::str::from_utf8(&tz[4..6]).ok().and_then(|v| v.parse::<u32>().ok());
        return matches!((hh, mm), (Some(h), Some(m)) if h <= 23 && m <= 59);
    }
    false
}

/// Validates `params.net.fetch.url` pattern:
/// `^https://[^\s/?#@\\\x00-\x1F\x7F]+(?:[/?][^\s#\\\x00-\x1F\x7F]*)?$` (`maxLength: 2048`).
pub fn is_valid_net_fetch_url_pattern(raw: &str) -> bool {
    if raw.chars().count() > 2048 {
        return false;
    }
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let split_idx = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let tail = &rest[split_idx..];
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
    if tail.chars().any(|c| {
        c.is_whitespace() || matches!(c, '#' | '\\') || (c as u32) <= 0x1F || (c as u32) == 0x7F
    }) {
        return false;
    }
    url::Url::parse(raw)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some() && u.username().is_empty() && u.password().is_none() && u.fragment().is_none())
}

/// Structured Bridge error codes (§3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeErrorCode {
    BadMessage,
    NotReady,
    UnknownMethod,
    InvalidParams,
    PermissionDenied,
    Unavailable,
    Timeout,
    Cancelled,
    RateLimited,
    PayloadTooLarge,
    StorageQuota,
    NetBlocked,
    NetFailed,
    HostError,
    /// Pass-through server REST error code (e.g. `FORBIDDEN`, `RATE_LIMITED`).
    PassThrough(String),
}

impl BridgeErrorCode {
    pub fn as_str(&self) -> &str {
        match self {
            Self::BadMessage => "PLUGIN_BRIDGE_BAD_MESSAGE",
            Self::NotReady => "PLUGIN_BRIDGE_NOT_READY",
            Self::UnknownMethod => "PLUGIN_BRIDGE_UNKNOWN_METHOD",
            Self::InvalidParams => "PLUGIN_BRIDGE_INVALID_PARAMS",
            Self::PermissionDenied => "PLUGIN_BRIDGE_PERMISSION_DENIED",
            Self::Unavailable => "PLUGIN_BRIDGE_UNAVAILABLE",
            Self::Timeout => "PLUGIN_BRIDGE_TIMEOUT",
            Self::Cancelled => "PLUGIN_BRIDGE_CANCELLED",
            Self::RateLimited => "PLUGIN_BRIDGE_RATE_LIMITED",
            Self::PayloadTooLarge => "PLUGIN_BRIDGE_PAYLOAD_TOO_LARGE",
            Self::StorageQuota => "PLUGIN_BRIDGE_STORAGE_QUOTA",
            Self::NetBlocked => "PLUGIN_BRIDGE_NET_BLOCKED",
            Self::NetFailed => "PLUGIN_BRIDGE_NET_FAILED",
            Self::HostError => "PLUGIN_BRIDGE_HOST_ERROR",
            Self::PassThrough(s) => s.as_str(),
        }
    }

    pub fn default_retryable(&self) -> bool {
        matches!(
            self,
            Self::NotReady
                | Self::Unavailable
                | Self::Timeout
                | Self::RateLimited
                | Self::NetFailed
                | Self::HostError
        )
    }
}

/// Structured Bridge error payload (§3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError {
    pub code: BridgeErrorCode,
    pub message: String,
    pub retryable: bool,
    pub details: Option<Map<String, Value>>,
}

impl BridgeError {
    pub fn new(code: BridgeErrorCode, message: impl Into<String>) -> Self {
        let retryable = code.default_retryable();
        Self {
            code,
            message: truncate_error_msg(message.into()),
            retryable,
            details: None,
        }
    }

    pub fn with_details(mut self, details: Map<String, Value>) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn pass_through(server_code: &str, message: impl Into<String>, retryable: bool) -> Self {
        let code = if is_valid_error_code(server_code) {
            BridgeErrorCode::PassThrough(server_code.to_string())
        } else {
            BridgeErrorCode::HostError
        };
        Self {
            code,
            message: truncate_error_msg(message.into()),
            retryable,
            details: None,
        }
    }

    pub fn to_error_value(&self) -> Value {
        let mut err = Map::new();
        err.insert("code".into(), Value::String(self.code.as_str().to_string()));
        err.insert("message".into(), Value::String(self.message.clone()));
        err.insert("retryable".into(), Value::Bool(self.retryable));
        if let Some(d) = &self.details {
            err.insert("details".into(), Value::Object(d.clone()));
        }
        Value::Object(err)
    }

    pub fn to_response_value(&self, id: &str) -> Value {
        json!({
            "rhb": BRIDGE_PROTOCOL_VERSION,
            "type": "response",
            "id": id,
            "ok": false,
            "error": self.to_error_value(),
        })
    }

    pub fn to_response_json(&self, id: &str) -> String {
        serde_json::to_string(&self.to_response_value(id)).unwrap_or_else(|_| {
            format!(
                "{{\"rhb\":1,\"type\":\"response\",\"id\":{},\"ok\":false,\"error\":{{\"code\":\"PLUGIN_BRIDGE_HOST_ERROR\",\"message\":\"serialization error\",\"retryable\":true}}}}",
                serde_json::to_string(id).unwrap_or_else(|_| "\"\"".to_string())
            )
        })
    }
}

fn truncate_error_msg(msg: String) -> String {
    if msg.chars().count() <= 1000 {
        msg
    } else {
        msg.chars().take(1000).collect()
    }
}

pub fn ok_response_json(id: &str, result: Value) -> Result<String, BridgeError> {
    let envelope = json!({
        "rhb": BRIDGE_PROTOCOL_VERSION,
        "type": "response",
        "id": id,
        "ok": true,
        "result": result,
    });
    let text = serde_json::to_string(&envelope)
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "failed to serialize response"))?;
    if text.len() > MAX_HOST_TO_PLUGIN_BYTES {
        return Err(BridgeError::new(
            BridgeErrorCode::PayloadTooLarge,
            "response exceeds 8 MiB limit",
        ));
    }
    Ok(text)
}

/// All 17 normative Bridge methods (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BridgeMethod {
    HostGetContext,
    BridgeCancel,
    WindowSetTitle,
    WindowClose,
    VoiceGetState,
    VoicePlayClip,
    ChannelGetCurrent,
    ChannelList,
    MessageList,
    MessageSend,
    StorageGet,
    StorageSet,
    StorageDelete,
    StorageKeys,
    UiUpdateSlot,
    UiToast,
    NetFetch,
}

impl BridgeMethod {
    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "host.getContext" => Some(Self::HostGetContext),
            "bridge.cancel" => Some(Self::BridgeCancel),
            "window.setTitle" => Some(Self::WindowSetTitle),
            "window.close" => Some(Self::WindowClose),
            "voice.getState" => Some(Self::VoiceGetState),
            "voice.playClip" => Some(Self::VoicePlayClip),
            "channel.getCurrent" => Some(Self::ChannelGetCurrent),
            "channel.list" => Some(Self::ChannelList),
            "message.list" => Some(Self::MessageList),
            "message.send" => Some(Self::MessageSend),
            "storage.get" => Some(Self::StorageGet),
            "storage.set" => Some(Self::StorageSet),
            "storage.delete" => Some(Self::StorageDelete),
            "storage.keys" => Some(Self::StorageKeys),
            "ui.updateSlot" => Some(Self::UiUpdateSlot),
            "ui.toast" => Some(Self::UiToast),
            "net.fetch" => Some(Self::NetFetch),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::HostGetContext => "host.getContext",
            Self::BridgeCancel => "bridge.cancel",
            Self::WindowSetTitle => "window.setTitle",
            Self::WindowClose => "window.close",
            Self::VoiceGetState => "voice.getState",
            Self::VoicePlayClip => "voice.playClip",
            Self::ChannelGetCurrent => "channel.getCurrent",
            Self::ChannelList => "channel.list",
            Self::MessageList => "message.list",
            Self::MessageSend => "message.send",
            Self::StorageGet => "storage.get",
            Self::StorageSet => "storage.set",
            Self::StorageDelete => "storage.delete",
            Self::StorageKeys => "storage.keys",
            Self::UiUpdateSlot => "ui.updateSlot",
            Self::UiToast => "ui.toast",
            Self::NetFetch => "net.fetch",
        }
    }

    /// Returns the 1:1 docs#1 permission required, or `None` for `core` methods (§4.1).
    pub fn required_permission(self) -> Option<&'static str> {
        match self {
            Self::HostGetContext
            | Self::BridgeCancel
            | Self::WindowSetTitle
            | Self::WindowClose => None,
            Self::VoiceGetState | Self::VoicePlayClip => Some("voice.state"),
            Self::ChannelGetCurrent | Self::ChannelList => Some("channel.read"),
            Self::MessageList => Some("message.read"),
            Self::MessageSend => Some("message.send"),
            Self::StorageGet | Self::StorageSet | Self::StorageDelete | Self::StorageKeys => {
                Some("storage.kv")
            }
            Self::UiUpdateSlot | Self::UiToast => Some("ui.slots"),
            Self::NetFetch => Some("net.http"),
        }
    }

    pub fn max_timeout_ms(self) -> u64 {
        match self {
            Self::NetFetch => MAX_NET_FETCH_TIMEOUT_MS,
            _ => MAX_METHOD_TIMEOUT_MS,
        }
    }
}

/// All 9 normative Bridge events (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BridgeEventKind {
    ThemeChanged,
    WindowVisibilityChanged,
    BridgeClosing,
    VoiceStateChanged,
    VoiceSpeakingChanged,
    ChannelCurrentChanged,
    MessageCreated,
    MessageUpdated,
    UiSlotActivated,
}

impl BridgeEventKind {
    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "theme.changed" => Some(Self::ThemeChanged),
            "window.visibilityChanged" => Some(Self::WindowVisibilityChanged),
            "bridge.closing" => Some(Self::BridgeClosing),
            "voice.stateChanged" => Some(Self::VoiceStateChanged),
            "voice.speakingChanged" => Some(Self::VoiceSpeakingChanged),
            "channel.currentChanged" => Some(Self::ChannelCurrentChanged),
            "message.created" => Some(Self::MessageCreated),
            "message.updated" => Some(Self::MessageUpdated),
            "ui.slotActivated" => Some(Self::UiSlotActivated),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ThemeChanged => "theme.changed",
            Self::WindowVisibilityChanged => "window.visibilityChanged",
            Self::BridgeClosing => "bridge.closing",
            Self::VoiceStateChanged => "voice.stateChanged",
            Self::VoiceSpeakingChanged => "voice.speakingChanged",
            Self::ChannelCurrentChanged => "channel.currentChanged",
            Self::MessageCreated => "message.created",
            Self::MessageUpdated => "message.updated",
            Self::UiSlotActivated => "ui.slotActivated",
        }
    }

    /// Returns the 1:1 docs#1 permission required, or `None` for `core` events (§4.1).
    pub fn required_permission(self) -> Option<&'static str> {
        match self {
            Self::ThemeChanged | Self::WindowVisibilityChanged | Self::BridgeClosing => None,
            Self::VoiceStateChanged | Self::VoiceSpeakingChanged => Some("voice.state"),
            Self::ChannelCurrentChanged => Some("channel.read"),
            Self::MessageCreated | Self::MessageUpdated => Some("message.read"),
            Self::UiSlotActivated => Some("ui.slots"),
        }
    }
}

/// All 8 normative `bridge.closing` reasons (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClosingReason {
    #[serde(rename = "user_closed")]
    UserClosed,
    #[serde(rename = "plugin_requested")]
    PluginRequested,
    #[serde(rename = "plugin_disabled")]
    PluginDisabled,
    #[serde(rename = "plugin_updated")]
    PluginUpdated,
    #[serde(rename = "permission_revoked")]
    PermissionRevoked,
    #[serde(rename = "room_plugin_removed")]
    RoomPluginRemoved,
    #[serde(rename = "server_disconnected")]
    ServerDisconnected,
    #[serde(rename = "host_shutdown")]
    HostShutdown,
}

impl ClosingReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserClosed => "user_closed",
            Self::PluginRequested => "plugin_requested",
            Self::PluginDisabled => "plugin_disabled",
            Self::PluginUpdated => "plugin_updated",
            Self::PermissionRevoked => "permission_revoked",
            Self::RoomPluginRemoved => "room_plugin_removed",
            Self::ServerDisconnected => "server_disconnected",
            Self::HostShutdown => "host_shutdown",
        }
    }

    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "user_closed" => Some(Self::UserClosed),
            "plugin_requested" => Some(Self::PluginRequested),
            "plugin_disabled" => Some(Self::PluginDisabled),
            "plugin_updated" => Some(Self::PluginUpdated),
            "permission_revoked" => Some(Self::PermissionRevoked),
            "room_plugin_removed" => Some(Self::RoomPluginRemoved),
            "server_disconnected" => Some(Self::ServerDisconnected),
            "host_shutdown" => Some(Self::HostShutdown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchSource {
    #[serde(rename = "user")]
    User,
    #[serde(rename = "roomPlugin")]
    RoomPlugin,
}

// ---------------------------------------------------------------------------
// Normative Bridge data types (§4.9)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostContextPlugin {
    pub id: String,
    pub version: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostContextLaunch {
    pub source: LaunchSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostContextHost {
    pub app: String,
    pub version: String,
    pub os: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostContext {
    pub bridge_version: i64,
    pub plugin: HostContextPlugin,
    pub granted_permissions: Vec<String>,
    pub launch: HostContextLaunch,
    pub host: HostContextHost,
    pub locale: String,
    pub theme: BridgeTheme,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceMember {
    pub user_id: String,
    pub display_name: String,
    pub muted: bool,
    pub deafened: bool,
    pub server_muted: bool,
    pub speaking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_lan_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_lan_channel_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceState {
    pub in_voice: bool,
    pub channel_id: Option<String>,
    pub active_transport: Option<String>,
    pub self_member: Option<VoiceMember>,
    pub members: Vec<VoiceMember>,
}

impl VoiceState {
    pub fn disconnected() -> Self {
        Self {
            in_voice: false,
            channel_id: None,
            active_transport: None,
            self_member: None,
            members: Vec::new(),
        }
    }

    pub fn to_wire_value(&self) -> Value {
        json!({
            "inVoice": self.in_voice,
            "channelId": self.channel_id,
            "activeTransport": self.active_transport,
            "self": self.self_member,
            "members": self.members,
        })
    }

    /// Returns `true` if `self_member` or any member's Game LAN fields differ.
    pub fn has_game_lan_diff(&self, other: &Self) -> bool {
        let same_member = |a: &VoiceMember, b: &VoiceMember| {
            a.user_id == b.user_id
                && a.game_lan_active == b.game_lan_active
                && a.virtual_ipv4 == b.virtual_ipv4
                && a.game_lan_channel_id == b.game_lan_channel_id
        };
        let self_diff = match (&self.self_member, &other.self_member) {
            (Some(a), Some(b)) => !same_member(a, b),
            (None, None) => false,
            _ => true,
        };
        if self_diff || self.members.len() != other.members.len() {
            return true;
        }
        self.members
            .iter()
            .zip(other.members.iter())
            .any(|(a, b)| !same_member(a, b))
    }

    /// Builds a sanitized read-only `VoiceState` snapshot from desktop runtime state.
    pub fn from_desktop_state(
        joined_channel_id: Option<&str>,
        active_transport: &str,
        self_user_id: Option<&str>,
        members: &[VoiceMemberState],
        speaking_user_ids: &[String],
    ) -> Self {
        let Some(ch_id) = joined_channel_id.filter(|s| !s.is_empty()) else {
            return Self::disconnected();
        };
        let norm_transport = match active_transport {
            "sfu" | "p2p_direct" | "p2p_relayed" => Some(active_transport.to_string()),
            _ => Some("sfu".to_string()),
        };
        let mapped: Vec<VoiceMember> = members
            .iter()
            .take(256)
            .map(|m| VoiceMember {
                user_id: m.user_id.clone(),
                display_name: m.display_name.chars().take(64).collect(),
                muted: m.muted,
                deafened: m.deafened,
                server_muted: m.server_muted,
                speaking: speaking_user_ids.iter().any(|id| id == &m.user_id),
                game_lan_active: Some(m.game_lan_active),
                virtual_ipv4: sanitize_virtual_ipv4(m.virtual_ipv4.as_deref()),
                game_lan_channel_id: sanitize_game_lan_channel_id(m.game_lan_channel_id.as_deref()),
            })
            .collect();
        let self_member = self_user_id
            .and_then(|uid| mapped.iter().find(|m| m.user_id == uid).cloned());
        Self {
            in_voice: true,
            channel_id: Some(ch_id.to_string()),
            active_transport: norm_transport,
            self_member,
            members: mapped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_limit: Option<u32>,
    pub has_password: bool,
}

impl From<&Channel> for ChannelSummary {
    fn from(ch: &Channel) -> Self {
        let kind = match ch.kind.as_str() {
            "category" | "voice" | "text" => ch.kind.clone(),
            _ => "text".to_string(),
        };
        Self {
            id: ch.id.clone(),
            name: ch.name.chars().take(64).collect(),
            kind,
            parent_id: ch.parent_id.clone(),
            user_limit: Some(ch.user_limit),
            has_password: ch.has_password,
        }
    }
}

/// Sanitized attachment metadata (NEVER exposes download URL, §4.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachmentMeta {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
    pub is_image: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSummary {
    pub id: String,
    pub channel_id: String,
    pub author_id: String,
    pub author_display_name: String,
    pub content: String,
    pub pinned: bool,
    pub attachments: Vec<MessageAttachmentMeta>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<Option<String>>,
}

impl From<&ChatMessage> for MessageSummary {
    fn from(m: &ChatMessage) -> Self {
        Self {
            id: m.id.clone(),
            channel_id: m.channel_id.clone(),
            author_id: m.author_id.clone(),
            author_display_name: m.author_display_name.chars().take(64).collect(),
            content: m.content.chars().take(4000).collect(),
            pinned: m.pinned,
            attachments: m
                .attachments
                .iter()
                .map(|a| MessageAttachmentMeta {
                    id: a.id.clone(),
                    filename: a.filename.chars().take(255).collect(),
                    content_type: a.content_type.chars().take(255).collect(),
                    size: a.size,
                    is_image: a.is_image,
                })
                .collect(),
            created_at: m.created_at.clone(),
            edited_at: Some(None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchResult {
    pub url: String,
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub body_encoding: String,
}

// ---------------------------------------------------------------------------
// Full JSON Schema wire message validator (`plugin-bridge-message.schema.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeMessageKind {
    Request,
    Response,
    Event,
}

fn require_exact_i64(v: &Value, field: &str) -> Result<i64, String> {
    v.as_i64()
        .ok_or_else(|| format!("{field} must be an integer"))
}

fn check_allowed_keys(obj: &Map<String, Value>, allowed: &[&str], ctx: &str) -> Result<(), String> {
    for k in obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("unknown field {k:?} in {ctx}"));
        }
    }
    Ok(())
}

fn validate_theme_obj(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("theme must be an object")?;
    check_allowed_keys(obj, &["name", "variables"], "theme")?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or("theme.name must be string")?;
    if name != GRAPHITE_DARK_THEME_NAME {
        return Err(format!("unsupported theme.name {name:?}"));
    }
    let vars = obj
        .get("variables")
        .and_then(Value::as_object)
        .ok_or("theme.variables must be object")?;
    for (k, val) in vars {
        if !is_valid_theme_var_name(k) {
            return Err(format!("invalid theme variable name {k:?}"));
        }
        let s = val
            .as_str()
            .ok_or_else(|| format!("theme variable {k:?} must be string"))?;
        let len = s.chars().count();
        if len == 0 || len > 256 {
            return Err(format!("theme variable {k:?} must be 1..=256 chars"));
        }
    }
    for (req_key, _) in GRAPHITE_DARK_THEME_VARS {
        if !vars.contains_key(*req_key) {
            return Err(format!("missing required theme variable {req_key:?}"));
        }
    }
    Ok(())
}

fn validate_voice_member(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("voiceMember must be object")?;
    check_allowed_keys(
        obj,
        &[
            "userId",
            "displayName",
            "muted",
            "deafened",
            "serverMuted",
            "speaking",
            "gameLanActive",
            "virtualIpv4",
            "gameLanChannelId",
        ],
        "voiceMember",
    )?;
    let uid = obj
        .get("userId")
        .and_then(Value::as_str)
        .ok_or("voiceMember.userId required")?;
    if !is_valid_id_token(uid) {
        return Err("invalid voiceMember.userId".into());
    }
    let dn = obj
        .get("displayName")
        .and_then(Value::as_str)
        .ok_or("voiceMember.displayName required")?;
    if dn.chars().count() > 64 {
        return Err("voiceMember.displayName too long".into());
    }
    for bfield in ["muted", "deafened", "serverMuted", "speaking"] {
        if !obj.get(bfield).is_some_and(Value::is_boolean) {
            return Err(format!("voiceMember.{bfield} must be boolean"));
        }
    }
    if let Some(active) = obj.get("gameLanActive") {
        if !active.is_boolean() {
            return Err("voiceMember.gameLanActive must be boolean".into());
        }
    }
    if let Some(ip) = obj.get("virtualIpv4") {
        match ip {
            Value::Null => {}
            Value::String(s) if is_valid_dotted_quad_ipv4(s) => {}
            _ => return Err("voiceMember.virtualIpv4 must be dotted-quad IPv4 or null".into()),
        }
    }
    if let Some(cid) = obj.get("gameLanChannelId") {
        match cid {
            Value::Null => {}
            Value::String(s) if is_valid_id_token(s) => {}
            _ => return Err("voiceMember.gameLanChannelId must be entityId or null".into()),
        }
    }
    Ok(())
}

fn validate_voice_state(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("voiceState must be object")?;
    check_allowed_keys(
        obj,
        &["inVoice", "channelId", "activeTransport", "self", "members"],
        "voiceState",
    )?;
    if !obj.get("inVoice").is_some_and(Value::is_boolean) {
        return Err("voiceState.inVoice must be boolean".into());
    }
    match obj.get("channelId") {
        Some(Value::Null) => {}
        Some(Value::String(s)) if is_valid_id_token(s) => {}
        _ => return Err("voiceState.channelId must be entityId or null".into()),
    }
    match obj.get("activeTransport") {
        Some(Value::Null) => {}
        Some(Value::String(s)) if matches!(s.as_str(), "sfu" | "p2p_direct" | "p2p_relayed") => {}
        _ => return Err("voiceState.activeTransport invalid".into()),
    }
    match obj.get("self") {
        Some(Value::Null) => {}
        Some(other) => validate_voice_member(other)?,
        None => return Err("voiceState.self required".into()),
    }
    let members = obj
        .get("members")
        .and_then(Value::as_array)
        .ok_or("voiceState.members must be array")?;
    if members.len() > 256 {
        return Err("voiceState.members exceeds 256".into());
    }
    for m in members {
        validate_voice_member(m)?;
    }
    Ok(())
}

fn validate_channel_summary(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("channelSummary must be object")?;
    check_allowed_keys(
        obj,
        &["id", "name", "kind", "parentId", "userLimit", "hasPassword"],
        "channelSummary",
    )?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or("channelSummary.id required")?;
    if !is_valid_id_token(id) {
        return Err("invalid channelSummary.id".into());
    }
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or("channelSummary.name required")?;
    let nlen = name.chars().count();
    if nlen == 0 || nlen > 64 {
        return Err("channelSummary.name must be 1..=64 chars".into());
    }
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("channelSummary.kind required")?;
    if !matches!(kind, "category" | "voice" | "text") {
        return Err("invalid channelSummary.kind".into());
    }
    match obj.get("parentId") {
        Some(Value::Null) => {}
        Some(Value::String(s)) if is_valid_id_token(s) => {}
        _ => return Err("channelSummary.parentId must be entityId or null".into()),
    }
    if let Some(ul) = obj.get("userLimit") {
        let n = require_exact_i64(ul, "userLimit")?;
        if n < 0 {
            return Err("channelSummary.userLimit must be >= 0".into());
        }
    }
    if !obj.get("hasPassword").is_some_and(Value::is_boolean) {
        return Err("channelSummary.hasPassword must be boolean".into());
    }
    Ok(())
}

fn validate_message_summary(v: &Value) -> Result<(), String> {
    let obj = v.as_object().ok_or("messageSummary must be object")?;
    check_allowed_keys(
        obj,
        &[
            "id",
            "channelId",
            "authorId",
            "authorDisplayName",
            "content",
            "pinned",
            "attachments",
            "createdAt",
            "editedAt",
        ],
        "messageSummary",
    )?;
    for f in ["id", "channelId", "authorId"] {
        let s = obj
            .get(f)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("messageSummary.{f} required"))?;
        if !is_valid_id_token(s) {
            return Err(format!("invalid messageSummary.{f}"));
        }
    }
    let author = obj
        .get("authorDisplayName")
        .and_then(Value::as_str)
        .ok_or("messageSummary.authorDisplayName required")?;
    if author.chars().count() > 64 {
        return Err("messageSummary.authorDisplayName too long".into());
    }
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or("messageSummary.content required")?;
    if content.chars().count() > 4000 {
        return Err("messageSummary.content too long".into());
    }
    if !obj.get("pinned").is_some_and(Value::is_boolean) {
        return Err("messageSummary.pinned must be boolean".into());
    }
    let atts = obj
        .get("attachments")
        .and_then(Value::as_array)
        .ok_or("messageSummary.attachments must be array")?;
    for a in atts {
        let ao = a.as_object().ok_or("attachment must be object")?;
        check_allowed_keys(
            ao,
            &["id", "filename", "contentType", "size", "isImage"],
            "messageSummary.attachment",
        )?;
        let aid = ao
            .get("id")
            .and_then(Value::as_str)
            .ok_or("attachment.id required")?;
        if !is_valid_id_token(aid) {
            return Err("invalid attachment.id".into());
        }
        for sf in ["filename", "contentType"] {
            let s = ao
                .get(sf)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("attachment.{sf} required"))?;
            if s.chars().count() > 255 {
                return Err(format!("attachment.{sf} too long"));
            }
        }
        let sz = ao
            .get("size")
            .ok_or_else(|| "attachment.size required".to_string())
            .and_then(|x| require_exact_i64(x, "attachment.size"))?;
        if sz < 0 {
            return Err("attachment.size must be >= 0".into());
        }
        if !ao.get("isImage").is_some_and(Value::is_boolean) {
            return Err("attachment.isImage must be boolean".into());
        }
    }
    let created = obj
        .get("createdAt")
        .and_then(Value::as_str)
        .ok_or("messageSummary.createdAt required")?;
    if !is_valid_rfc3339_datetime(created) {
        return Err("invalid messageSummary.createdAt".into());
    }
    if let Some(ed) = obj.get("editedAt") {
        match ed {
            Value::Null => {}
            Value::String(s) if is_valid_rfc3339_datetime(s) => {}
            _ => return Err("invalid messageSummary.editedAt".into()),
        }
    }
    Ok(())
}

/// Validates request `params` strictly against `plugin-bridge-message.schema.json`.
pub fn validate_method_params_schema(
    method: BridgeMethod,
    params_present: bool,
    params: &Map<String, Value>,
) -> Result<(), String> {
    match method {
        BridgeMethod::HostGetContext
        | BridgeMethod::WindowClose
        | BridgeMethod::VoiceGetState
        | BridgeMethod::ChannelGetCurrent
        | BridgeMethod::ChannelList => {
            if !params.is_empty() {
                return Err(format!("{} does not accept params", method.as_str()));
            }
            Ok(())
        }
        BridgeMethod::BridgeCancel => {
            if !params_present {
                return Err("bridge.cancel requires params".into());
            }
            check_allowed_keys(params, &["id"], "params.bridge.cancel")?;
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or("bridge.cancel requires string id")?;
            if !is_valid_id_token(id) {
                return Err("invalid bridge.cancel id".into());
            }
            Ok(())
        }
        BridgeMethod::WindowSetTitle => {
            if !params_present {
                return Err("window.setTitle requires params".into());
            }
            check_allowed_keys(params, &["title"], "params.window.setTitle")?;
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .ok_or("window.setTitle requires string title")?;
            let len = title.chars().count();
            if len == 0 || len > 80 {
                return Err("window.setTitle title must be 1..=80 chars".into());
            }
            Ok(())
        }
        BridgeMethod::VoicePlayClip => {
            if !params_present {
                return Err("voice.playClip requires params".into());
            }
            check_allowed_keys(
                params,
                &["pcm16Base64", "sampleRate", "channels", "gain", "clipId"],
                "params.voice.playClip",
            )?;
            let b64 = params
                .get("pcm16Base64")
                .and_then(Value::as_str)
                .ok_or("voice.playClip requires string pcm16Base64")?;
            if !is_valid_padded_base64(b64) {
                return Err("voice.playClip.pcm16Base64 must be standard padded Base64 (4..=700000 chars)".into());
            }
            let sr = params
                .get("sampleRate")
                .ok_or_else(|| "voice.playClip requires sampleRate".to_string())
                .and_then(|v| require_exact_i64(v, "sampleRate"))?;
            if sr != PLAY_CLIP_SAMPLE_RATE {
                return Err("voice.playClip.sampleRate must be 48000".into());
            }
            let ch = params
                .get("channels")
                .ok_or_else(|| "voice.playClip requires channels".to_string())
                .and_then(|v| require_exact_i64(v, "channels"))?;
            if ch != 1 && ch != 2 {
                return Err("voice.playClip.channels must be 1 or 2".into());
            }
            if let Some(gain_val) = params.get("gain") {
                let g = gain_val
                    .as_f64()
                    .ok_or("voice.playClip.gain must be a number")?;
                if !g.is_finite() || !(0.0..=1.0).contains(&g) {
                    return Err("voice.playClip.gain must be in 0..=1".into());
                }
            }
            if let Some(cid_val) = params.get("clipId") {
                let cid = cid_val
                    .as_str()
                    .ok_or("voice.playClip.clipId must be a string")?;
                if !is_valid_clip_id(cid) {
                    return Err("invalid voice.playClip.clipId".into());
                }
            }
            Ok(())
        }
        BridgeMethod::MessageList => {
            check_allowed_keys(params, &["before", "limit"], "params.message.list")?;
            if let Some(b) = params.get("before") {
                let s = b.as_str().ok_or("message.list.before must be string")?;
                if !is_valid_id_token(s) {
                    return Err("invalid message.list.before".into());
                }
            }
            if let Some(l) = params.get("limit") {
                let n = require_exact_i64(l, "message.list.limit")?;
                if !(1..=50).contains(&n) {
                    return Err("message.list.limit must be 1..=50".into());
                }
            }
            Ok(())
        }
        BridgeMethod::MessageSend => {
            if !params_present {
                return Err("message.send requires params".into());
            }
            check_allowed_keys(params, &["content"], "params.message.send")?;
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .ok_or("message.send requires string content")?;
            let len = content.chars().count();
            if len == 0 || len > 2000 {
                return Err("message.send content must be 1..=2000 chars".into());
            }
            Ok(())
        }
        BridgeMethod::StorageGet | BridgeMethod::StorageDelete => {
            if !params_present {
                return Err(format!("{} requires params", method.as_str()));
            }
            check_allowed_keys(params, &["key"], "params.storage.key")?;
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .ok_or("storage key must be string")?;
            if !is_valid_storage_key(key) {
                return Err("invalid storage key".into());
            }
            Ok(())
        }
        BridgeMethod::StorageSet => {
            if !params_present {
                return Err("storage.set requires params".into());
            }
            check_allowed_keys(params, &["key", "value"], "params.storage.set")?;
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .ok_or("storage.set key must be string")?;
            if !is_valid_storage_key(key) {
                return Err("invalid storage key".into());
            }
            if !params.contains_key("value") {
                return Err("storage.set requires value".into());
            }
            Ok(())
        }
        BridgeMethod::StorageKeys => {
            check_allowed_keys(params, &["prefix"], "params.storage.keys")?;
            if let Some(p) = params.get("prefix") {
                let s = p.as_str().ok_or("storage.keys.prefix must be string")?;
                if !is_valid_storage_prefix(s) {
                    return Err("invalid storage.keys.prefix".into());
                }
            }
            Ok(())
        }
        BridgeMethod::UiUpdateSlot => {
            if !params_present {
                return Err("ui.updateSlot requires params".into());
            }
            check_allowed_keys(
                params,
                &["slot", "label", "tooltip", "badge"],
                "params.ui.updateSlot",
            )?;
            let slot = params
                .get("slot")
                .and_then(Value::as_str)
                .ok_or("ui.updateSlot requires string slot")?;
            if !ALLOWED_UI_SLOTS.contains(&slot) {
                return Err(format!("unknown ui slot {slot:?}"));
            }
            if params.len() < 2 {
                return Err("ui.updateSlot requires at least one update field".into());
            }
            if let Some(lbl) = params.get("label") {
                let s = lbl.as_str().ok_or("ui.updateSlot.label must be string")?;
                let len = s.chars().count();
                if len == 0 || len > 40 {
                    return Err("ui.updateSlot.label must be 1..=40 chars".into());
                }
            }
            if let Some(tt) = params.get("tooltip") {
                let s = tt.as_str().ok_or("ui.updateSlot.tooltip must be string")?;
                if s.chars().count() > 120 {
                    return Err("ui.updateSlot.tooltip exceeds 120 chars".into());
                }
            }
            if let Some(badge) = params.get("badge") {
                match badge {
                    Value::Null => {}
                    Value::String(s) if s.chars().count() <= 8 => {}
                    _ => return Err("ui.updateSlot.badge must be string (<=8) or null".into()),
                }
            }
            Ok(())
        }
        BridgeMethod::UiToast => {
            if !params_present {
                return Err("ui.toast requires params".into());
            }
            check_allowed_keys(params, &["message", "level"], "params.ui.toast")?;
            let msg = params
                .get("message")
                .and_then(Value::as_str)
                .ok_or("ui.toast requires string message")?;
            let len = msg.chars().count();
            if len == 0 || len > 200 {
                return Err("ui.toast.message must be 1..=200 chars".into());
            }
            if let Some(lv) = params.get("level") {
                let s = lv.as_str().ok_or("ui.toast.level must be string")?;
                if !matches!(s, "info" | "success" | "warning" | "error") {
                    return Err(format!("invalid ui.toast.level {s:?}"));
                }
            }
            Ok(())
        }
        BridgeMethod::NetFetch => {
            if !params_present {
                return Err("net.fetch requires params".into());
            }
            check_allowed_keys(
                params,
                &["url", "method", "headers", "body", "bodyEncoding", "timeoutMs"],
                "params.net.fetch",
            )?;
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .ok_or("net.fetch requires string url")?;
            if !is_valid_net_fetch_url_pattern(url) {
                return Err("invalid net.fetch url".into());
            }
            if let Some(m) = params.get("method") {
                let s = m.as_str().ok_or("net.fetch.method must be string")?;
                if !matches!(s, "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE") {
                    return Err(format!("unsupported net.fetch method {s:?}"));
                }
            }
            if let Some(hdrs) = params.get("headers") {
                let ho = hdrs
                    .as_object()
                    .ok_or("net.fetch.headers must be object")?;
                if ho.len() > 32 {
                    return Err("net.fetch.headers exceeds 32 entries".into());
                }
                for (k, v) in ho {
                    if !is_valid_http_header_name(k) {
                        return Err(format!("invalid HTTP header name {k:?}"));
                    }
                    let vs = v
                        .as_str()
                        .ok_or_else(|| format!("header {k:?} value must be string"))?;
                    if vs.chars().count() > 4096 {
                        return Err(format!("header {k:?} value exceeds 4096 chars"));
                    }
                }
            }
            if let Some(body) = params.get("body") {
                let s = body.as_str().ok_or("net.fetch.body must be string")?;
                if s.chars().count() > 1_398_104 {
                    return Err("net.fetch.body exceeds max length".into());
                }
            }
            if let Some(enc) = params.get("bodyEncoding") {
                let s = enc.as_str().ok_or("net.fetch.bodyEncoding must be string")?;
                if !matches!(s, "utf8" | "base64") {
                    return Err(format!("invalid net.fetch.bodyEncoding {s:?}"));
                }
            }
            if let Some(t) = params.get("timeoutMs") {
                let n = require_exact_i64(t, "net.fetch.timeoutMs")?;
                if !(1000..=30_000).contains(&n) {
                    return Err("net.fetch.timeoutMs must be 1000..=30000".into());
                }
            }
            Ok(())
        }
    }
}

/// Validates an arbitrary wire message against `plugin-bridge-message.schema.json`.
pub fn validate_bridge_message(value: &Value) -> Result<BridgeMessageKind, String> {
    let obj = value
        .as_object()
        .ok_or("bridge message must be a JSON object")?;
    let rhb = obj
        .get("rhb")
        .ok_or_else(|| "missing rhb".to_string())
        .and_then(|v| require_exact_i64(v, "rhb"))?;
    if rhb != BRIDGE_PROTOCOL_VERSION {
        return Err(format!("unsupported rhb version {rhb}"));
    }
    let msg_type = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or("missing or non-string type")?;
    match msg_type {
        "request" => {
            check_allowed_keys(
                obj,
                &["rhb", "type", "id", "method", "params", "timeoutMs"],
                "request",
            )?;
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .ok_or("request.id required")?;
            if !is_valid_id_token(id) {
                return Err("invalid request.id".into());
            }
            let method_str = obj
                .get("method")
                .and_then(Value::as_str)
                .ok_or("request.method required")?;
            let method = BridgeMethod::from_str_checked(method_str)
                .ok_or_else(|| format!("unknown method {method_str:?}"))?;
            if let Some(tm) = obj.get("timeoutMs") {
                let n = require_exact_i64(tm, "timeoutMs")?;
                if !(100..=60_000).contains(&n) {
                    return Err("timeoutMs must be 100..=60000".into());
                }
            }
            let empty = Map::new();
            let (present, params) = match obj.get("params") {
                None => (false, &empty),
                Some(Value::Object(m)) => (true, m),
                Some(_) => return Err("request.params must be an object".into()),
            };
            validate_method_params_schema(method, present, params)?;
            Ok(BridgeMessageKind::Request)
        }
        "response" => {
            check_allowed_keys(
                obj,
                &["rhb", "type", "id", "ok", "result", "error"],
                "response",
            )?;
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .ok_or("response.id required")?;
            if !is_valid_id_token(id) {
                return Err("invalid response.id".into());
            }
            let ok = obj
                .get("ok")
                .and_then(Value::as_bool)
                .ok_or("response.ok must be boolean")?;
            if ok {
                if !obj.contains_key("result") {
                    return Err("response with ok=true requires result".into());
                }
                if obj.contains_key("error") {
                    return Err("response with ok=true forbids error".into());
                }
            } else {
                if obj.contains_key("result") {
                    return Err("response with ok=false forbids result".into());
                }
                let err = obj
                    .get("error")
                    .and_then(Value::as_object)
                    .ok_or("response with ok=false requires error object")?;
                check_allowed_keys(err, &["code", "message", "retryable", "details"], "error")?;
                let code = err
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or("error.code required")?;
                if !is_valid_error_code(code) {
                    return Err(format!("invalid error.code {code:?}"));
                }
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or("error.message required")?;
                if msg.chars().count() > 1000 {
                    return Err("error.message exceeds 1000 chars".into());
                }
                if let Some(r) = err.get("retryable") {
                    if !r.is_boolean() {
                        return Err("error.retryable must be boolean".into());
                    }
                }
                if let Some(d) = err.get("details") {
                    if !d.is_object() {
                        return Err("error.details must be object".into());
                    }
                }
            }
            Ok(BridgeMessageKind::Response)
        }
        "event" => {
            check_allowed_keys(obj, &["rhb", "type", "event", "seq", "data"], "event")?;
            let ev_name = obj
                .get("event")
                .and_then(Value::as_str)
                .ok_or("event.event required")?;
            let ev_kind = BridgeEventKind::from_str_checked(ev_name)
                .ok_or_else(|| format!("unknown event {ev_name:?}"))?;
            let seq = obj
                .get("seq")
                .ok_or_else(|| "event.seq required".to_string())
                .and_then(|v| require_exact_i64(v, "seq"))?;
            if !(1..=MAX_SAFE_SEQ).contains(&seq) {
                return Err("event.seq must be 1..=2^53-1".into());
            }
            let data = obj.get("data").ok_or("event.data required")?;
            validate_event_data_schema(ev_kind, data)?;
            Ok(BridgeMessageKind::Event)
        }
        other => Err(format!("unknown bridge message type {other:?}")),
    }
}

pub fn validate_event_data_schema(ev: BridgeEventKind, data: &Value) -> Result<(), String> {
    let obj = data.as_object().ok_or("event.data must be object")?;
    match ev {
        BridgeEventKind::ThemeChanged => validate_theme_obj(data),
        BridgeEventKind::WindowVisibilityChanged => {
            check_allowed_keys(obj, &["visible", "focused"], "window.visibilityChanged")?;
            if !obj.get("visible").is_some_and(Value::is_boolean)
                || !obj.get("focused").is_some_and(Value::is_boolean)
            {
                return Err("window.visibilityChanged requires boolean visible & focused".into());
            }
            Ok(())
        }
        BridgeEventKind::BridgeClosing => {
            check_allowed_keys(obj, &["reason"], "bridge.closing")?;
            let r = obj
                .get("reason")
                .and_then(Value::as_str)
                .ok_or("bridge.closing requires string reason")?;
            if ClosingReason::from_str_checked(r).is_none() {
                return Err(format!("invalid bridge.closing reason {r:?}"));
            }
            Ok(())
        }
        BridgeEventKind::VoiceStateChanged => validate_voice_state(data),
        BridgeEventKind::VoiceSpeakingChanged => {
            check_allowed_keys(obj, &["channelId", "speakerIds"], "voice.speakingChanged")?;
            let cid = obj
                .get("channelId")
                .and_then(Value::as_str)
                .ok_or("voice.speakingChanged.channelId required")?;
            if !is_valid_id_token(cid) {
                return Err("invalid voice.speakingChanged.channelId".into());
            }
            let ids = obj
                .get("speakerIds")
                .and_then(Value::as_array)
                .ok_or("voice.speakingChanged.speakerIds must be array")?;
            if ids.len() > 256 {
                return Err("voice.speakingChanged.speakerIds exceeds 256".into());
            }
            let mut seen = BTreeSet::new();
            for item in ids {
                let s = item
                    .as_str()
                    .ok_or("voice.speakingChanged speakerId must be string")?;
                if !is_valid_id_token(s) || !seen.insert(s) {
                    return Err("invalid or duplicate speakerId".into());
                }
            }
            Ok(())
        }
        BridgeEventKind::ChannelCurrentChanged => {
            check_allowed_keys(obj, &["channel"], "channel.currentChanged")?;
            match obj.get("channel") {
                Some(Value::Null) => Ok(()),
                Some(other) => validate_channel_summary(other),
                None => Err("channel.currentChanged requires channel".into()),
            }
        }
        BridgeEventKind::MessageCreated | BridgeEventKind::MessageUpdated => {
            check_allowed_keys(obj, &["message"], ev.as_str())?;
            let m = obj.get("message").ok_or("message event requires message")?;
            validate_message_summary(m)
        }
        BridgeEventKind::UiSlotActivated => {
            check_allowed_keys(obj, &["slot", "context"], "ui.slotActivated")?;
            let slot = obj
                .get("slot")
                .and_then(Value::as_str)
                .ok_or("ui.slotActivated requires slot")?;
            if !ALLOWED_UI_SLOTS.contains(&slot) {
                return Err(format!("invalid ui.slotActivated slot {slot:?}"));
            }
            if let Some(ctx) = obj.get("context") {
                let co = ctx
                    .as_object()
                    .ok_or("ui.slotActivated.context must be object")?;
                check_allowed_keys(co, &["channelId", "userId"], "ui.slotActivated.context")?;
                for k in ["channelId", "userId"] {
                    if let Some(v) = co.get(k) {
                        let s = v.as_str().ok_or("context id must be string")?;
                        if !is_valid_id_token(s) {
                            return Err(format!("invalid ui.slotActivated.context.{k}"));
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 10-step Host Enforcement Session (`BridgeSession`, §7)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BridgeSessionConfig {
    pub plugin_id: String,
    pub plugin_version: String,
    pub plugin_name: String,
    pub expected_origin: String,
    /// Approved permissions from the verified signed manifest (full subset of
    /// the 7 bridge-exposed permissions). Any sidecar-only permission triggers
    /// `PLUGIN_MANIFEST_INVALID`.
    pub granted_permissions: Vec<String>,
    /// Declared `ui.slots` from the verified signed manifest.
    pub declared_ui_slots: Vec<String>,
    pub launch_source: LaunchSource,
    pub launch_slot: Option<String>,
    pub host_version: String,
    pub locale: String,
    /// Fixed channel for `roomPlugin`, or current active channel for `user`.
    pub context_channel_id: Option<String>,
}

/// Typed action emitted by [`BridgeSession`] after Steps 1–8 succeed.
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeAction {
    WindowSetTitle {
        requested_title: String,
        prefixed_title: String,
    },
    WindowClose,
    VoiceGetState,
    VoicePlayClip {
        pcm16_le: Vec<u8>,
        channels: u8,
        gain: f32,
        clip_id: Option<String>,
        duration_ms: u32,
    },
    ChannelGetCurrent,
    ChannelList,
    MessageList {
        channel_id: String,
        before: Option<String>,
        limit: u32,
    },
    MessageSend {
        channel_id: String,
        content: String,
    },
    StorageGet {
        key: String,
    },
    StorageSet {
        key: String,
        value: Value,
    },
    StorageDelete {
        key: String,
    },
    StorageKeys {
        prefix: Option<String>,
    },
    UiUpdateSlot {
        slot: String,
        label: Option<String>,
        tooltip: Option<String>,
        badge: Option<Option<String>>,
    },
    UiToast {
        message: String,
        level: String,
    },
    NetFetch(NetFetchRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetFetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout_ms: u64,
}

/// Outcome of feeding a raw IPC message from the WebView into [`BridgeSession`].
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeIncomingOutcome {
    /// Ignored silently (missing/bad `rhb`, malformed without `id`, or already closing).
    Drop,
    /// Handled immediately without host side effects (errors, `host.getContext`, `bridge.cancel`).
    /// May contain two responses when `bridge.cancel` cancels an active in-flight request.
    ImmediateResponses {
        responses: Vec<String>,
        cancelled_req_id: Option<String>,
    },
    /// Passed Steps 1–8; host should execute `action` and then call `complete_request_at`.
    Execute {
        req_id: String,
        method: BridgeMethod,
        action: BridgeAction,
        effective_timeout_ms: u64,
    },
    /// Step 1 origin mismatch: host MUST log security violation and destroy window.
    SecurityViolation {
        closing_event_json: String,
        detail: String,
    },
}

/// Per-window audit log entry (§7: method, result code, duration; NEVER logs params).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeAuditEntry {
    pub timestamp: String,
    pub method: String,
    pub result_code: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
struct InFlightRequest {
    method: BridgeMethod,
    started_at: Instant,
    effective_timeout_ms: u64,
}

#[derive(Debug, Default)]
struct RateBucket {
    hits: VecDeque<Instant>,
}

impl RateBucket {
    fn check_and_record(&mut self, now: Instant, limit: usize, window: Duration) -> Result<(), u64> {
        while let Some(&front) = self.hits.front() {
            if now.saturating_duration_since(front) >= window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
        if self.hits.len() >= limit {
            let oldest = *self.hits.front().unwrap();
            let elapsed = now.saturating_duration_since(oldest);
            let retry_ms = window
                .saturating_sub(elapsed)
                .as_millis()
                .max(1) as u64;
            return Err(retry_ms);
        }
        self.hits.push_back(now);
        Ok(())
    }
}

/// Per-window stateful Bridge session enforcing all 10 normative rules (§7).
pub struct BridgeSession {
    config: BridgeSessionConfig,
    granted: BTreeSet<String>,
    declared_slots: BTreeSet<String>,
    ready: bool,
    closing: bool,
    next_event_seq: i64,
    in_flight: HashMap<String, InFlightRequest>,
    rate_message_send: RateBucket,
    rate_ui_toast: RateBucket,
    rate_ui_update_slot: RateBucket,
    rate_net_fetch: RateBucket,
    rate_storage_write: RateBucket,
    rate_play_clip: RateBucket,
    last_play_clip_accepted_at: Option<Instant>,
    audit_log: VecDeque<BridgeAuditEntry>,
    theme: BridgeTheme,
}

impl BridgeSession {
    pub fn new(config: BridgeSessionConfig) -> Result<Self, PluginError> {
        if !is_valid_v2_plugin_id(&config.plugin_id) {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                format!("invalid plugin id {:?}", config.plugin_id),
            ));
        }
        let mut granted = BTreeSet::new();
        for perm in &config.granted_permissions {
            if BRIDGE_UNEXPOSED_PERMISSIONS.contains(&perm.as_str()) {
                return Err(PluginError::new(
                    PluginErrorCode::PluginManifestInvalid,
                    format!("permission {perm:?} is forbidden for kind=web-extension"),
                ));
            }
            if BRIDGE_EXPOSED_PERMISSIONS.contains(&perm.as_str()) {
                granted.insert(perm.clone());
            }
        }
        let declared_slots: BTreeSet<String> = config
            .declared_ui_slots
            .iter()
            .filter(|s| ALLOWED_UI_SLOTS.contains(&s.as_str()))
            .cloned()
            .collect();
        Ok(Self {
            config,
            granted,
            declared_slots,
            ready: false,
            closing: false,
            next_event_seq: 1,
            in_flight: HashMap::new(),
            rate_message_send: RateBucket::default(),
            rate_ui_toast: RateBucket::default(),
            rate_ui_update_slot: RateBucket::default(),
            rate_net_fetch: RateBucket::default(),
            rate_storage_write: RateBucket::default(),
            rate_play_clip: RateBucket::default(),
            last_play_clip_accepted_at: None,
            audit_log: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            theme: BridgeTheme::graphite_dark(),
        })
    }

    pub fn plugin_id(&self) -> &str {
        &self.config.plugin_id
    }

    pub fn plugin_name(&self) -> &str {
        &self.config.plugin_name
    }

    pub fn plugin_version(&self) -> &str {
        &self.config.plugin_version
    }

    pub fn expected_origin(&self) -> &str {
        &self.config.expected_origin
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn is_closing(&self) -> bool {
        self.closing
    }

    pub fn launch_source(&self) -> LaunchSource {
        self.config.launch_source
    }

    pub fn context_channel_id(&self) -> Option<&str> {
        self.config.context_channel_id.as_deref()
    }

    /// Updates the context channel (for `launch.source == "user"` only;
    /// `roomPlugin` windows stay pinned to their declaring channel per §1).
    pub fn set_user_context_channel(&mut self, channel_id: Option<String>) {
        if self.config.launch_source == LaunchSource::User {
            self.config.context_channel_id = channel_id;
        }
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn theme(&self) -> &BridgeTheme {
        &self.theme
    }

    pub fn format_window_title(&self, requested: &str) -> String {
        format!("{} — {}", self.config.plugin_name, requested)
    }

    pub fn audit_logs(&self) -> Vec<BridgeAuditEntry> {
        self.audit_log.iter().cloned().collect()
    }

    pub fn host_context(&self) -> HostContext {
        let os = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        HostContext {
            bridge_version: BRIDGE_PROTOCOL_VERSION,
            plugin: HostContextPlugin {
                id: self.config.plugin_id.clone(),
                version: self.config.plugin_version.clone(),
                name: self.config.plugin_name.clone(),
            },
            granted_permissions: self.granted.iter().cloned().collect(),
            launch: HostContextLaunch {
                source: self.config.launch_source,
                slot: self.config.launch_slot.clone(),
            },
            host: HostContextHost {
                app: "rushhush-desktop".to_string(),
                version: self.config.host_version.clone(),
                os: os.to_string(),
            },
            locale: self.config.locale.clone(),
            theme: self.theme.clone(),
        }
    }

    fn record_audit(&mut self, method: &str, result_code: &str, duration_ms: u64) {
        if self.audit_log.len() >= MAX_AUDIT_ENTRIES {
            self.audit_log.pop_front();
        }
        self.audit_log.push_back(BridgeAuditEntry {
            timestamp: utc_now_rfc3339(),
            method: method.to_string(),
            result_code: result_code.to_string(),
            duration_ms,
        });
    }

    /// Processes an incoming plugin message using `Instant::now()`.
    pub fn handle_incoming(&mut self, source_url: &str, raw_json: &str) -> BridgeIncomingOutcome {
        self.handle_incoming_at(source_url, raw_json, Instant::now())
    }

    /// Processes an incoming plugin message at explicit `now` (deterministic for tests).
    /// Enforces §7 Steps 1–8 in exact order.
    pub fn handle_incoming_at(
        &mut self,
        source_url: &str,
        raw_json: &str,
        now: Instant,
    ) -> BridgeIncomingOutcome {
        // Step 1: Origin check (top-level document URL from WebView, NEVER payload).
        if !is_same_plugin_origin(source_url, &self.config.expected_origin) {
            let detail = format!(
                "bridge origin mismatch: expected {}, got {:?}",
                self.config.expected_origin, source_url
            );
            self.record_audit("<origin>", "ORIGIN_MISMATCH", 0);
            let closing_event_json = self.begin_closing(ClosingReason::PluginDisabled);
            return BridgeIncomingOutcome::SecurityViolation {
                closing_event_json,
                detail,
            };
        }

        if self.closing {
            return BridgeIncomingOutcome::Drop;
        }

        // Step 2: Size cap & strict JSON parse (floats allowed, no dup keys / BOM / NaN).
        if raw_json.len() > MAX_PLUGIN_TO_HOST_BYTES {
            self.record_audit("<frame>", BridgeErrorCode::PayloadTooLarge.as_str(), 0);
            if let Some(id) = peek_request_id_from_oversized(raw_json) {
                let err = BridgeError::new(
                    BridgeErrorCode::PayloadTooLarge,
                    "bridge request exceeds 2 MiB limit",
                );
                return BridgeIncomingOutcome::ImmediateResponses {
                    responses: vec![err.to_response_json(&id)],
                    cancelled_req_id: None,
                };
            }
            return BridgeIncomingOutcome::Drop;
        }

        let value = match parse_bridge_json(raw_json.as_bytes()) {
            Ok(v) => v,
            Err(_) => {
                self.record_audit("<parse>", BridgeErrorCode::BadMessage.as_str(), 0);
                return BridgeIncomingOutcome::Drop;
            }
        };

        // Step 3: Envelope validation.
        let Some(obj) = value.as_object() else {
            self.record_audit("<envelope>", BridgeErrorCode::BadMessage.as_str(), 0);
            return BridgeIncomingOutcome::Drop;
        };

        // `rhb` must be exact 1; missing or other values are dropped silently (§3.1).
        if obj.get("rhb").and_then(Value::as_i64) != Some(BRIDGE_PROTOCOL_VERSION) {
            self.record_audit("<rhb>", "DROPPED_BAD_RHB", 0);
            return BridgeIncomingOutcome::Drop;
        }

        // If `id` cannot be parsed as a valid requestId, drop without reply (§3.3).
        let Some(req_id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| is_valid_id_token(s))
            .map(str::to_string)
        else {
            self.record_audit("<envelope>", BridgeErrorCode::BadMessage.as_str(), 0);
            return BridgeIncomingOutcome::Drop;
        };

        let bad_msg = |sess: &mut Self, msg: &str| {
            sess.record_audit("<envelope>", BridgeErrorCode::BadMessage.as_str(), 0);
            BridgeIncomingOutcome::ImmediateResponses {
                responses: vec![
                    BridgeError::new(BridgeErrorCode::BadMessage, msg).to_response_json(&req_id)
                ],
                cancelled_req_id: None,
            }
        };

        // Plugins may only send `type == "request"` (§3.1, §7 rule 3).
        if obj.get("type").and_then(Value::as_str) != Some("request") {
            return bad_msg(self, "plugins may only send type='request' messages");
        }
        if check_allowed_keys(
            obj,
            &["rhb", "type", "id", "method", "params", "timeoutMs"],
            "request",
        )
        .is_err()
        {
            return bad_msg(self, "unknown top-level field in bridge request");
        }

        let req_timeout_ms = if let Some(tm) = obj.get("timeoutMs") {
            let Some(n) = tm.as_i64() else {
                return bad_msg(self, "timeoutMs must be an integer");
            };
            if !(100..=60_000).contains(&n) {
                return bad_msg(self, "timeoutMs must be in 100..=60000");
            }
            n as u64
        } else {
            DEFAULT_SDK_TIMEOUT_MS
        };

        let (params_present, params_map) = match obj.get("params") {
            None => (false, Map::new()),
            Some(Value::Object(m)) => (true, m.clone()),
            Some(_) => return bad_msg(self, "request.params must be an object"),
        };

        let Some(method_str) = obj.get("method").and_then(Value::as_str) else {
            return bad_msg(self, "request.method must be a string");
        };

        // Reject duplicate in-flight request id (§3.2).
        if self.in_flight.contains_key(&req_id) {
            return bad_msg(self, "duplicate in-flight request id");
        }

        // Step 4: Ready check (§3.5: before `host.getContext`, all other requests fail).
        if !self.ready && method_str != "host.getContext" {
            self.record_audit(method_str, BridgeErrorCode::NotReady.as_str(), 0);
            let err = BridgeError::new(
                BridgeErrorCode::NotReady,
                "bridge handshake (host.getContext) has not completed",
            );
            return BridgeIncomingOutcome::ImmediateResponses {
                responses: vec![err.to_response_json(&req_id)],
                cancelled_req_id: None,
            };
        }

        // Step 5: Method lookup (§7 rule 5).
        let Some(method) = BridgeMethod::from_str_checked(method_str) else {
            self.record_audit(method_str, BridgeErrorCode::UnknownMethod.as_str(), 0);
            let err = BridgeError::new(
                BridgeErrorCode::UnknownMethod,
                format!("unknown bridge method '{method_str}'"),
            );
            return BridgeIncomingOutcome::ImmediateResponses {
                responses: vec![err.to_response_json(&req_id)],
                cancelled_req_id: None,
            };
        };

        // Step 6: Permission enforcement (§7 rule 6).
        if let Some(perm) = method.required_permission() {
            if !self.granted.contains(perm) {
                self.record_audit(method.as_str(), BridgeErrorCode::PermissionDenied.as_str(), 0);
                let mut details = Map::new();
                details.insert("method".into(), Value::String(method.as_str().to_string()));
                details.insert("permission".into(), Value::String(perm.to_string()));
                let err = BridgeError::new(
                    BridgeErrorCode::PermissionDenied,
                    format!("permission '{perm}' was not granted"),
                )
                .with_details(details);
                return BridgeIncomingOutcome::ImmediateResponses {
                    responses: vec![err.to_response_json(&req_id)],
                    cancelled_req_id: None,
                };
            }
        }

        // Step 7: Parameter schema + semantic validation (§7 rule 7).
        let parsed = match self.validate_and_build_action(method, params_present, &params_map) {
            Ok(p) => p,
            Err(err) => {
                self.record_audit(method.as_str(), err.code.as_str(), 0);
                return BridgeIncomingOutcome::ImmediateResponses {
                    responses: vec![err.to_response_json(&req_id)],
                    cancelled_req_id: None,
                };
            }
        };

        // Step 8: In-flight concurrency & per-method rate limits (§4.10).
        if method != BridgeMethod::BridgeCancel {
            if self.in_flight.len() >= MAX_IN_FLIGHT_REQUESTS {
                return self.rate_limited_outcome(&req_id, method, 250);
            }
            if let Err(retry_ms) = self.check_rate_limit(method, now) {
                return self.rate_limited_outcome(&req_id, method, retry_ms);
            }
        }

        // Immediate core methods (`host.getContext`, `bridge.cancel`).
        match parsed {
            ParsedRequest::HostGetContext => {
                self.ready = true;
                let ctx_val = serde_json::to_value(self.host_context()).unwrap_or(Value::Null);
                let resp = match ok_response_json(&req_id, ctx_val) {
                    Ok(s) => {
                        self.record_audit(method.as_str(), "OK", 0);
                        s
                    }
                    Err(e) => {
                        self.record_audit(method.as_str(), e.code.as_str(), 0);
                        e.to_response_json(&req_id)
                    }
                };
                BridgeIncomingOutcome::ImmediateResponses {
                    responses: vec![resp],
                    cancelled_req_id: None,
                }
            }
            ParsedRequest::BridgeCancel { target_id } => {
                let mut responses = Vec::with_capacity(2);
                let mut cancelled = None;
                if let Some(cancel_resp) = self.cancel_request_at(&target_id, now) {
                    responses.push(cancel_resp);
                    cancelled = Some(target_id);
                }
                let ok = ok_response_json(&req_id, json!({}))
                    .unwrap_or_else(|e| e.to_response_json(&req_id));
                responses.push(ok);
                self.record_audit(method.as_str(), "OK", 0);
                BridgeIncomingOutcome::ImmediateResponses {
                    responses,
                    cancelled_req_id: cancelled,
                }
            }
            ParsedRequest::Action {
                action,
                method_timeout_cap_ms,
            } => {
                // Enforce per-plugin voice.playClip cooldown (§4.3, §4.10):
                // return `{ accepted: false, durationMs, cooldownMs }` with ok: true.
                if let BridgeAction::VoicePlayClip { duration_ms, .. } = &action {
                    let inflight_clip = self
                        .in_flight
                        .values()
                        .any(|r| r.method == BridgeMethod::VoicePlayClip);
                    let cooldown_rem_ms = if inflight_clip {
                        PLAY_CLIP_COOLDOWN_MS
                    } else if let Some(last) = self.last_play_clip_accepted_at {
                        let elapsed = now.saturating_duration_since(last);
                        let min_cd = Duration::from_millis(PLAY_CLIP_COOLDOWN_MS);
                        if elapsed < min_cd {
                            min_cd.saturating_sub(elapsed).as_millis().max(1) as u64
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    if cooldown_rem_ms > 0 {
                        let result = json!({
                            "accepted": false,
                            "durationMs": *duration_ms,
                            "cooldownMs": cooldown_rem_ms,
                        });
                        let resp = match ok_response_json(&req_id, result) {
                            Ok(s) => {
                                self.record_audit(method.as_str(), "COOLDOWN", 0);
                                s
                            }
                            Err(e) => {
                                self.record_audit(method.as_str(), e.code.as_str(), 0);
                                e.to_response_json(&req_id)
                            }
                        };
                        return BridgeIncomingOutcome::ImmediateResponses {
                            responses: vec![resp],
                            cancelled_req_id: None,
                        };
                    }
                }
                let effective_timeout_ms = req_timeout_ms.min(method_timeout_cap_ms);
                self.in_flight.insert(
                    req_id.clone(),
                    InFlightRequest {
                        method,
                        started_at: now,
                        effective_timeout_ms,
                    },
                );
                BridgeIncomingOutcome::Execute {
                    req_id,
                    method,
                    action,
                    effective_timeout_ms,
                }
            }
        }
    }

    fn rate_limited_outcome(
        &mut self,
        req_id: &str,
        method: BridgeMethod,
        retry_after_ms: u64,
    ) -> BridgeIncomingOutcome {
        self.record_audit(method.as_str(), BridgeErrorCode::RateLimited.as_str(), 0);
        let mut details = Map::new();
        details.insert(
            "retryAfterMs".into(),
            Value::Number(Number::from(retry_after_ms)),
        );
        let err = BridgeError::new(
            BridgeErrorCode::RateLimited,
            format!("rate limit exceeded for '{}'", method.as_str()),
        )
        .with_details(details);
        BridgeIncomingOutcome::ImmediateResponses {
            responses: vec![err.to_response_json(req_id)],
            cancelled_req_id: None,
        }
    }

    fn check_rate_limit(&mut self, method: BridgeMethod, now: Instant) -> Result<(), u64> {
        match method {
            BridgeMethod::MessageSend => {
                self.rate_message_send
                    .check_and_record(now, 5, Duration::from_secs(10))
            }
            BridgeMethod::UiToast => {
                self.rate_ui_toast
                    .check_and_record(now, 3, Duration::from_secs(10))
            }
            BridgeMethod::UiUpdateSlot => {
                self.rate_ui_update_slot
                    .check_and_record(now, 10, Duration::from_secs(1))
            }
            BridgeMethod::NetFetch => {
                let inflight_net = self
                    .in_flight
                    .values()
                    .filter(|r| r.method == BridgeMethod::NetFetch)
                    .count();
                if inflight_net >= MAX_CONCURRENT_NET_FETCH {
                    return Err(250);
                }
                self.rate_net_fetch
                    .check_and_record(now, 60, Duration::from_secs(60))
            }
            BridgeMethod::StorageSet | BridgeMethod::StorageDelete => {
                self.rate_storage_write
                    .check_and_record(now, 60, Duration::from_secs(60))
            }
            BridgeMethod::VoicePlayClip => {
                // Flood protection distinct from the 1500ms accepted-clip cooldown.
                self.rate_play_clip
                    .check_and_record(now, 10, Duration::from_secs(10))
            }
            _ => Ok(()),
        }
    }

    fn validate_and_build_action(
        &self,
        method: BridgeMethod,
        params_present: bool,
        params: &Map<String, Value>,
    ) -> Result<ParsedRequest, BridgeError> {
        if method == BridgeMethod::NetFetch {
            return parse_net_fetch_params(params_present, params);
        }

        if let Err(msg) = validate_method_params_schema(method, params_present, params) {
            return Err(BridgeError::new(BridgeErrorCode::InvalidParams, msg));
        }

        match method {
            BridgeMethod::HostGetContext => Ok(ParsedRequest::HostGetContext),
            BridgeMethod::BridgeCancel => Ok(ParsedRequest::BridgeCancel {
                target_id: params["id"].as_str().unwrap().to_string(),
            }),
            BridgeMethod::WindowSetTitle => {
                let req = params["title"].as_str().unwrap().to_string();
                let prefixed = self.format_window_title(&req);
                Ok(ParsedRequest::Action {
                    action: BridgeAction::WindowSetTitle {
                        requested_title: req,
                        prefixed_title: prefixed,
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::WindowClose => Ok(ParsedRequest::Action {
                action: BridgeAction::WindowClose,
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::VoiceGetState => Ok(ParsedRequest::Action {
                action: BridgeAction::VoiceGetState,
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::VoicePlayClip => {
                let b64 = params["pcm16Base64"].as_str().unwrap();
                let channels = params["channels"].as_i64().unwrap() as u8;
                let gain = params
                    .get("gain")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0) as f32;
                let clip_id = params
                    .get("clipId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let pcm16_le = BASE64_STD.decode(b64).map_err(|_| {
                    BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        "voice.playClip.pcm16Base64 failed standard Base64 decoding",
                    )
                })?;
                if pcm16_le.len() > MAX_PLAY_CLIP_BYTES {
                    return Err(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        format!(
                            "voice.playClip decoded size {} exceeds {} byte limit",
                            pcm16_le.len(),
                            MAX_PLAY_CLIP_BYTES
                        ),
                    ));
                }
                let frame_bytes = (channels as usize) * 2;
                if pcm16_le.is_empty() || pcm16_le.len() % frame_bytes != 0 {
                    return Err(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        format!(
                            "voice.playClip decoded size {} is not aligned to {frame_bytes}-byte frames",
                            pcm16_le.len()
                        ),
                    ));
                }
                let frames = pcm16_le.len() / frame_bytes;
                if frames > crate::native_audio::MAX_PLUGIN_CLIP_SAMPLES {
                    return Err(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        format!("voice.playClip duration exceeds {MAX_PLAY_CLIP_DURATION_MS}ms"),
                    ));
                }
                let duration_ms = ((frames as u64 * 1000 + 47_999) / 48_000)
                    .min(MAX_PLAY_CLIP_DURATION_MS as u64) as u32;
                Ok(ParsedRequest::Action {
                    action: BridgeAction::VoicePlayClip {
                        pcm16_le,
                        channels,
                        gain: gain.clamp(0.0, 1.0),
                        clip_id,
                        duration_ms,
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::ChannelGetCurrent => Ok(ParsedRequest::Action {
                action: BridgeAction::ChannelGetCurrent,
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::ChannelList => Ok(ParsedRequest::Action {
                action: BridgeAction::ChannelList,
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::MessageList => {
                let Some(ch_id) = self.config.context_channel_id.clone() else {
                    return Err(BridgeError::new(
                        BridgeErrorCode::Unavailable,
                        "no active context channel",
                    ));
                };
                let before = params
                    .get("before")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let limit = params
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(50) as u32;
                Ok(ParsedRequest::Action {
                    action: BridgeAction::MessageList {
                        channel_id: ch_id,
                        before,
                        limit,
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::MessageSend => {
                let Some(ch_id) = self.config.context_channel_id.clone() else {
                    return Err(BridgeError::new(
                        BridgeErrorCode::Unavailable,
                        "no active context channel",
                    ));
                };
                Ok(ParsedRequest::Action {
                    action: BridgeAction::MessageSend {
                        channel_id: ch_id,
                        content: params["content"].as_str().unwrap().to_string(),
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::StorageGet => Ok(ParsedRequest::Action {
                action: BridgeAction::StorageGet {
                    key: params["key"].as_str().unwrap().to_string(),
                },
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::StorageSet => {
                let value = params["value"].clone();
                let serialized_len = serde_json::to_vec(&value)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if serialized_len > MAX_STORAGE_VALUE_BYTES {
                    return Err(BridgeError::new(
                        BridgeErrorCode::StorageQuota,
                        "storage value exceeds 64 KiB limit",
                    ));
                }
                Ok(ParsedRequest::Action {
                    action: BridgeAction::StorageSet {
                        key: params["key"].as_str().unwrap().to_string(),
                        value,
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::StorageDelete => Ok(ParsedRequest::Action {
                action: BridgeAction::StorageDelete {
                    key: params["key"].as_str().unwrap().to_string(),
                },
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::StorageKeys => Ok(ParsedRequest::Action {
                action: BridgeAction::StorageKeys {
                    prefix: params
                        .get("prefix")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::UiUpdateSlot => {
                let slot = params["slot"].as_str().unwrap().to_string();
                if !self.declared_slots.contains(&slot) {
                    return Err(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        format!("ui slot '{slot}' is not declared in manifest ui.slots"),
                    ));
                }
                let label = params
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tooltip = params
                    .get("tooltip")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let badge = params.get("badge").map(|v| match v {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                });
                Ok(ParsedRequest::Action {
                    action: BridgeAction::UiUpdateSlot {
                        slot,
                        label,
                        tooltip,
                        badge,
                    },
                    method_timeout_cap_ms: method.max_timeout_ms(),
                })
            }
            BridgeMethod::UiToast => Ok(ParsedRequest::Action {
                action: BridgeAction::UiToast {
                    message: params["message"].as_str().unwrap().to_string(),
                    level: params
                        .get("level")
                        .and_then(Value::as_str)
                        .unwrap_or("info")
                        .to_string(),
                },
                method_timeout_cap_ms: method.max_timeout_ms(),
            }),
            BridgeMethod::NetFetch => unreachable!(),
        }
    }

    /// Completes an in-flight request and returns the serialized JSON response,
    /// or `None` if the request was already cancelled / timed out / closed.
    pub fn complete_request(
        &mut self,
        req_id: &str,
        outcome: Result<Value, BridgeError>,
    ) -> Option<String> {
        self.complete_request_at(req_id, outcome, Instant::now())
    }

    pub fn complete_request_at(
        &mut self,
        req_id: &str,
        outcome: Result<Value, BridgeError>,
        now: Instant,
    ) -> Option<String> {
        if self.closing {
            self.in_flight.remove(req_id);
            return None;
        }
        let meta = self.in_flight.remove(req_id)?;
        let dur_ms = now.saturating_duration_since(meta.started_at).as_millis() as u64;
        match outcome {
            Ok(val) => {
                if meta.method == BridgeMethod::VoicePlayClip
                    && val.get("accepted").and_then(Value::as_bool) == Some(true)
                {
                    self.last_play_clip_accepted_at = Some(now);
                }
                match ok_response_json(req_id, val) {
                    Ok(json_str) => {
                        self.record_audit(meta.method.as_str(), "OK", dur_ms);
                        Some(json_str)
                    }
                    Err(err) => {
                        self.record_audit(meta.method.as_str(), err.code.as_str(), dur_ms);
                        Some(err.to_response_json(req_id))
                    }
                }
            }
            Err(err) => {
                self.record_audit(meta.method.as_str(), err.code.as_str(), dur_ms);
                Some(err.to_response_json(req_id))
            }
        }
    }

    /// Cancels an in-flight request, returning its `PLUGIN_BRIDGE_CANCELLED` response if active.
    pub fn cancel_request_at(&mut self, target_id: &str, now: Instant) -> Option<String> {
        let meta = self.in_flight.remove(target_id)?;
        let dur_ms = now.saturating_duration_since(meta.started_at).as_millis() as u64;
        self.record_audit(meta.method.as_str(), BridgeErrorCode::Cancelled.as_str(), dur_ms);
        let err = BridgeError::new(BridgeErrorCode::Cancelled, "request cancelled by caller");
        Some(err.to_response_json(target_id))
    }

    /// Sweeps any in-flight requests past their `effective_timeout_ms` and returns
    /// their `PLUGIN_BRIDGE_TIMEOUT` responses.
    pub fn expire_timeouts_at(&mut self, now: Instant) -> Vec<(String, String)> {
        if self.closing {
            return Vec::new();
        }
        let expired: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, m)| {
                now.saturating_duration_since(m.started_at).as_millis() as u64
                    >= m.effective_timeout_ms
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::with_capacity(expired.len());
        for id in expired {
            if let Some(meta) = self.in_flight.remove(&id) {
                let dur_ms = now.saturating_duration_since(meta.started_at).as_millis() as u64;
                self.record_audit(meta.method.as_str(), BridgeErrorCode::Timeout.as_str(), dur_ms);
                let err = BridgeError::new(BridgeErrorCode::Timeout, "bridge request timed out");
                out.push((id.clone(), err.to_response_json(&id)));
            }
        }
        out
    }

    /// Step 10: Filters & formats an event for delivery to the plugin window.
    /// Returns `None` if not ready (except `bridge.closing`), unpermitted,
    /// mismatched context channel, or over 8 MiB.
    pub fn prepare_event(
        &mut self,
        event: BridgeEventKind,
        data: Value,
        event_channel_id: Option<&str>,
    ) -> Option<String> {
        if event != BridgeEventKind::BridgeClosing {
            if !self.ready || self.closing {
                return None;
            }
        }
        if let Some(perm) = event.required_permission() {
            if !self.granted.contains(perm) {
                return None;
            }
        }
        if matches!(
            event,
            BridgeEventKind::MessageCreated | BridgeEventKind::MessageUpdated
        ) {
            let ctx = self.config.context_channel_id.as_deref()?;
            if event_channel_id != Some(ctx) {
                return None;
            }
        }
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        let envelope = json!({
            "rhb": BRIDGE_PROTOCOL_VERSION,
            "type": "event",
            "event": event.as_str(),
            "seq": seq,
            "data": data,
        });
        let text = serde_json::to_string(&envelope).ok()?;
        if text.len() > MAX_HOST_TO_PLUGIN_BYTES {
            return None;
        }
        Some(text)
    }

    /// Enters closing state, drops all in-flight requests without replying (§3.6),
    /// and returns the `bridge.closing` event JSON to push before destroying the WebView.
    pub fn begin_closing(&mut self, reason: ClosingReason) -> String {
        self.closing = true;
        self.in_flight.clear();
        self.prepare_event(
            BridgeEventKind::BridgeClosing,
            json!({ "reason": reason.as_str() }),
            None,
        )
        .unwrap_or_else(|| {
            format!(
                "{{\"rhb\":1,\"type\":\"event\",\"event\":\"bridge.closing\",\"seq\":{},\"data\":{{\"reason\":\"{}\"}}}}",
                self.next_event_seq,
                reason.as_str()
            )
        })
    }
}

enum ParsedRequest {
    HostGetContext,
    BridgeCancel { target_id: String },
    Action {
        action: BridgeAction,
        method_timeout_cap_ms: u64,
    },
}

/// Best-effort extraction of `"id": "..."` from the prefix of an oversized (>2 MiB)
/// request so the host can still reply with `PLUGIN_BRIDGE_PAYLOAD_TOO_LARGE`.
fn peek_request_id_from_oversized(raw: &str) -> Option<String> {
    let prefix_len = raw.len().min(4096);
    // Walk back to UTF-8 char boundary.
    let mut end = prefix_len;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &raw[..end];
    let key_idx = slice.find("\"id\"")?;
    let after_key = &slice[key_idx + 4..];
    let colon_idx = after_key.find(':')?;
    let after_colon = after_key[colon_idx + 1..].trim_start();
    let rest = after_colon.strip_prefix('"')?;
    let close_quote = rest.find('"')?;
    let candidate = &rest[..close_quote];
    if is_valid_id_token(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// `net.fetch` validation, SSRF IP guard & async executor (§4.8)
// ---------------------------------------------------------------------------

/// Forbidden request headers (§4.8 rule 4).
pub fn is_forbidden_net_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "host"
            | "cookie"
            | "cookie2"
            | "origin"
            | "referer"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "te"
            | "upgrade"
            | "expect"
            | "keep-alive"
    ) || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
}

/// Returns `true` if `ip` MUST be blocked for `net.fetch` SSRF protection (§4.8 rule 2):
/// loopback, RFC 1918 private, IPv6 ULA, link-local (cloud metadata `169.254.169.254`),
/// CGNAT `100.64.0.0/10`, multicast, unspecified, broadcast, documentation/reserved,
/// IPv4-mapped IPv6, and NAT64 well-known prefix.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8 ("this network" / unspecified)
    if o[0] == 0 {
        return true;
    }
    // 127.0.0.0/8 loopback, 10/8, 172.16/12, 192.168/16 private, 169.254/16 link-local,
    // 224/4 multicast, 255.255.255.255 broadcast
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
    {
        return true;
    }
    // 100.64.0.0/10 CGNAT (RFC 6598)
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return true;
    }
    // 192.0.0.0/24 IETF protocol assignments
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return true;
    }
    // Documentation ranges: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
    if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        return true;
    }
    // 198.18.0.0/15 benchmarking
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return true;
    }
    // 240.0.0.0/4 reserved for future use
    if o[0] >= 240 {
        return true;
    }
    false
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return true;
    }
    let segs = ip.segments();
    // IPv4-compatible `::a.b.c.d`
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_ipv4(v4);
    }
    // NAT64 well-known prefix `64:ff9b::/96` & local-use `64:ff9b:1::/48`
    if segs[0] == 0x0064 && segs[1] == 0xff9b {
        if segs[2..6] == [0, 0, 0, 0] {
            let v4 = Ipv4Addr::new(
                (segs[6] >> 8) as u8,
                (segs[6] & 0xff) as u8,
                (segs[7] >> 8) as u8,
                (segs[7] & 0xff) as u8,
            );
            return is_blocked_ipv4(v4);
        }
        if segs[2] == 1 {
            return true;
        }
    }
    // ULA `fc00::/7`
    if (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local `fe80::/10`
    if (segs[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Deprecated site-local `fec0::/10`
    if (segs[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // Documentation `2001:db8::/32`
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return true;
    }
    // Discard-only `100::/64`
    if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 {
        return true;
    }
    false
}

/// Validates a `net.fetch` target URL under §4.8 rule 1 (and literal IP check).
pub fn validate_net_fetch_url(raw: &str) -> Result<url::Url, BridgeError> {
    if !is_valid_net_fetch_url_pattern(raw) {
        return Err(BridgeError::new(
            BridgeErrorCode::NetBlocked,
            "net.fetch only permits clean https:// URLs without userinfo, fragment, or backslash",
        ));
    }
    let parsed = url::Url::parse(raw).map_err(|_| {
        BridgeError::new(BridgeErrorCode::NetBlocked, "invalid https:// target URL")
    })?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(BridgeError::new(
            BridgeErrorCode::NetBlocked,
            "net.fetch requires https:// without userinfo",
        ));
    }
    let Some(host) = parsed.host() else {
        return Err(BridgeError::new(
            BridgeErrorCode::NetBlocked,
            "net.fetch target URL missing host",
        ));
    };
    match host {
        url::Host::Ipv4(v4) if is_blocked_ipv4(v4) => {
            return Err(BridgeError::new(
                BridgeErrorCode::NetBlocked,
                "net.fetch blocked private, loopback, or reserved IPv4 target",
            ));
        }
        url::Host::Ipv6(v6) if is_blocked_ipv6(v6) => {
            return Err(BridgeError::new(
                BridgeErrorCode::NetBlocked,
                "net.fetch blocked private, loopback, or reserved IPv6 target",
            ));
        }
        url::Host::Domain(dom) => {
            let lower = dom.trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                return Err(BridgeError::new(
                    BridgeErrorCode::NetBlocked,
                    "net.fetch blocked localhost target",
                ));
            }
        }
        _ => {}
    }
    Ok(parsed)
}

fn parse_net_fetch_params(
    params_present: bool,
    params: &Map<String, Value>,
) -> Result<ParsedRequest, BridgeError> {
    if !params_present {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "net.fetch requires params",
        ));
    }
    if let Err(m) = check_allowed_keys(
        params,
        &["url", "method", "headers", "body", "bodyEncoding", "timeoutMs"],
        "params.net.fetch",
    ) {
        return Err(BridgeError::new(BridgeErrorCode::InvalidParams, m));
    }
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| BridgeError::new(BridgeErrorCode::InvalidParams, "net.fetch requires string url"))?;
    validate_net_fetch_url(url)?;

    let method = if let Some(mv) = params.get("method") {
        let s = mv.as_str().ok_or_else(|| {
            BridgeError::new(BridgeErrorCode::InvalidParams, "net.fetch.method must be string")
        })?;
        if !matches!(s, "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE") {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                format!("unsupported net.fetch method '{s}'"),
            ));
        }
        s.to_string()
    } else {
        "GET".to_string()
    };

    let mut headers = Vec::new();
    if let Some(hv) = params.get("headers") {
        let ho = hv.as_object().ok_or_else(|| {
            BridgeError::new(BridgeErrorCode::InvalidParams, "net.fetch.headers must be object")
        })?;
        if ho.len() > 32 {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "net.fetch.headers exceeds 32 entries",
            ));
        }
        for (k, v) in ho {
            if !is_valid_http_header_name(k) {
                return Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    format!("invalid HTTP header name '{k}'"),
                ));
            }
            let vs = v.as_str().ok_or_else(|| {
                BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    format!("header '{k}' value must be string"),
                )
            })?;
            if vs.chars().count() > 4096 {
                return Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    format!("header '{k}' value exceeds 4096 chars"),
                ));
            }
            if is_forbidden_net_header(k) || vs.contains('\r') || vs.contains('\n') {
                return Err(BridgeError::new(
                    BridgeErrorCode::NetBlocked,
                    format!("header '{k}' is forbidden for net.fetch"),
                ));
            }
            // User-Agent is overridden by host to `RushHushPlugin/<id>@<version>`.
            if !k.eq_ignore_ascii_case("user-agent") {
                headers.push((k.clone(), vs.to_string()));
            }
        }
    }

    let encoding = if let Some(ev) = params.get("bodyEncoding") {
        let s = ev.as_str().ok_or_else(|| {
            BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "net.fetch.bodyEncoding must be string",
            )
        })?;
        if !matches!(s, "utf8" | "base64") {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                format!("invalid net.fetch.bodyEncoding '{s}'"),
            ));
        }
        s
    } else {
        "utf8"
    };

    let body = if let Some(bv) = params.get("body") {
        let s = bv.as_str().ok_or_else(|| {
            BridgeError::new(BridgeErrorCode::InvalidParams, "net.fetch.body must be string")
        })?;
        if s.chars().count() > 1_398_104 {
            return Err(BridgeError::new(
                BridgeErrorCode::PayloadTooLarge,
                "net.fetch request body exceeds 1 MiB limit",
            ));
        }
        let bytes = if encoding == "base64" {
            BASE64_STD.decode(s).map_err(|_| {
                BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "net.fetch base64 body is invalid",
                )
            })?
        } else {
            s.as_bytes().to_vec()
        };
        if bytes.len() > MAX_NET_FETCH_REQ_BODY_BYTES {
            return Err(BridgeError::new(
                BridgeErrorCode::PayloadTooLarge,
                "net.fetch decoded request body exceeds 1 MiB limit",
            ));
        }
        Some(bytes)
    } else {
        None
    };

    let timeout_ms = if let Some(tv) = params.get("timeoutMs") {
        let n = tv.as_i64().ok_or_else(|| {
            BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "net.fetch.timeoutMs must be integer",
            )
        })?;
        if !(1000..=30_000).contains(&n) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "net.fetch.timeoutMs must be 1000..=30000",
            ));
        }
        n as u64
    } else {
        DEFAULT_NET_FETCH_TIMEOUT_MS
    };

    Ok(ParsedRequest::Action {
        action: BridgeAction::NetFetch(NetFetchRequest {
            url: url.to_string(),
            method,
            headers,
            body,
            timeout_ms,
        }),
        method_timeout_cap_ms: timeout_ms.min(MAX_NET_FETCH_TIMEOUT_MS),
    })
}

fn is_text_content_type(ct: &str) -> bool {
    let media = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media.starts_with("text/")
        || media == "application/json"
        || media == "application/xml"
        || media.ends_with("+json")
        || media.ends_with("+xml")
}

/// Resolves `host:port` via DNS and enforces [`is_blocked_ip`] on EVERY returned IP.
pub async fn resolve_and_check_public_addrs(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, BridgeError> {
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(BridgeError::new(
                BridgeErrorCode::NetBlocked,
                "net.fetch blocked private, loopback, or reserved IP",
            ));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| BridgeError::new(BridgeErrorCode::NetFailed, "DNS resolution failed"))?
        .collect();
    if resolved.is_empty() {
        return Err(BridgeError::new(
            BridgeErrorCode::NetFailed,
            "DNS resolution returned no addresses",
        ));
    }
    for addr in &resolved {
        if is_blocked_ip(addr.ip()) {
            return Err(BridgeError::new(
                BridgeErrorCode::NetBlocked,
                "net.fetch DNS resolved to a blocked private/loopback/reserved IP",
            ));
        }
    }
    Ok(resolved)
}

/// Executes an SSRF-protected `net.fetch` request (§4.8).
pub async fn execute_net_fetch(
    req: &NetFetchRequest,
    plugin_id: &str,
    plugin_version: &str,
) -> Result<FetchResult, BridgeError> {
    let mut current_url = validate_net_fetch_url(&req.url)?;
    let mut current_method = req.method.clone();
    let mut current_body = req.body.clone();
    let mut current_headers = req.headers.clone();
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.min(MAX_NET_FETCH_TIMEOUT_MS));
    let user_agent = format!("RushHushPlugin/{plugin_id}@{plugin_version}");

    for hop in 0..=MAX_NET_FETCH_REDIRECTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BridgeError::new(
                BridgeErrorCode::Timeout,
                "net.fetch request timed out",
            ));
        }
        let host = current_url
            .host_str()
            .ok_or_else(|| BridgeError::new(BridgeErrorCode::NetBlocked, "missing host"))?
            .to_string();
        let port = current_url.port_or_known_default().unwrap_or(443);

        // Rule 2: resolve DNS and reject any private/loopback/link-local/CGNAT/multicast IP,
        // then pin the exact validated socket addresses into reqwest to prevent DNS rebinding.
        let addrs = tokio::time::timeout(remaining, resolve_and_check_public_addrs(&host, port))
            .await
            .map_err(|_| BridgeError::new(BridgeErrorCode::Timeout, "DNS lookup timed out"))??;

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BridgeError::new(
                BridgeErrorCode::Timeout,
                "net.fetch request timed out",
            ));
        }

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .timeout(remaining)
            .build()
            .map_err(|_| {
                BridgeError::new(BridgeErrorCode::HostError, "failed to construct HTTP client")
            })?;

        let method = reqwest::Method::from_bytes(current_method.as_bytes()).map_err(|_| {
            BridgeError::new(BridgeErrorCode::InvalidParams, "invalid HTTP method")
        })?;
        let mut builder = client
            .request(method, current_url.as_str())
            .header(reqwest::header::USER_AGENT, &user_agent);
        for (k, v) in &current_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if let Some(body_bytes) = &current_body {
            builder = builder.body(body_bytes.clone());
        }

        let resp = builder.send().await.map_err(|e| {
            if e.is_timeout() {
                BridgeError::new(BridgeErrorCode::Timeout, "net.fetch timed out")
            } else {
                BridgeError::new(BridgeErrorCode::NetFailed, "net.fetch network error")
            }
        })?;

        let status = resp.status();
        // Rule 3: manual redirect handling (max 3 hops, no https -> http downgrade).
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_NET_FETCH_REDIRECTS {
                return Err(BridgeError::new(
                    BridgeErrorCode::NetBlocked,
                    "net.fetch exceeded maximum 3 redirects",
                ));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    BridgeError::new(
                        BridgeErrorCode::NetFailed,
                        "redirect response missing Location header",
                    )
                })?;
            let next_url = current_url.join(loc).map_err(|_| {
                BridgeError::new(BridgeErrorCode::NetBlocked, "invalid redirect Location URL")
            })?;
            // Re-run Rule 1 (rejects http:// downgrade, userinfo, fragment, etc.)
            let validated_next = validate_net_fetch_url(next_url.as_str())?;
            let cross_origin = current_url.origin() != validated_next.origin();
            if cross_origin {
                current_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
            }
            if matches!(status.as_u16(), 301 | 302 | 303)
                && !matches!(current_method.as_str(), "GET" | "HEAD")
            {
                current_method = "GET".to_string();
                current_body = None;
            }
            current_url = validated_next;
            continue;
        }

        // Rule 5: strip Set-Cookie from response headers.
        let mut resp_headers = BTreeMap::new();
        for (name, val) in resp.headers() {
            if name.as_str().eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            if let Ok(s) = val.to_str() {
                let key = name.as_str().to_ascii_lowercase();
                resp_headers
                    .entry(key)
                    .and_modify(|existing: &mut String| {
                        existing.push_str(", ");
                        existing.push_str(s);
                    })
                    .or_insert_with(|| s.to_string());
            }
        }

        let content_type = resp_headers
            .get("content-type")
            .cloned()
            .unwrap_or_default();

        // Stream response body with strict 4 MiB hard cap (§4.8 rule 5).
        let mut resp = resp;
        let mut body_buf = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(BridgeError::new(
                    BridgeErrorCode::Timeout,
                    "net.fetch response body timed out",
                ));
            }
            let chunk_opt = tokio::time::timeout(rem, resp.chunk())
                .await
                .map_err(|_| {
                    BridgeError::new(
                        BridgeErrorCode::Timeout,
                        "net.fetch response body timed out",
                    )
                })?
                .map_err(|_| {
                    BridgeError::new(BridgeErrorCode::NetFailed, "failed reading response body")
                })?;
            let Some(chunk) = chunk_opt else {
                break;
            };
            if body_buf.len().saturating_add(chunk.len()) > MAX_NET_FETCH_RESP_BODY_BYTES {
                return Err(BridgeError::new(
                    BridgeErrorCode::PayloadTooLarge,
                    "net.fetch response body exceeds 4 MiB limit",
                ));
            }
            body_buf.extend_from_slice(&chunk);
        }

        let (body, body_encoding) = if is_text_content_type(&content_type) {
            match String::from_utf8(body_buf) {
                Ok(text) => (text, "utf8".to_string()),
                Err(e) => (BASE64_STD.encode(e.into_bytes()), "base64".to_string()),
            }
        } else {
            (BASE64_STD.encode(&body_buf), "base64".to_string())
        };

        return Ok(FetchResult {
            url: current_url.to_string(),
            status: status.as_u16(),
            headers: resp_headers,
            body,
            body_encoding,
        });
    }

    Err(BridgeError::new(
        BridgeErrorCode::NetBlocked,
        "net.fetch redirect limit exceeded",
    ))
}

// ---------------------------------------------------------------------------
// `storage.kv` scoped persistence (§4.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KvNamespaceFile {
    schema_version: u32,
    server_origin: String,
    plugin_id: String,
    entries: BTreeMap<String, Value>,
}

/// Scoped per-`(server_origin, plugin_id)` persistent key-value store (§4.6).
#[derive(Debug, Clone)]
pub struct PluginKvStore {
    root_dir: PathBuf,
}

impl PluginKvStore {
    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn default_user() -> Self {
        let cfg = config_store::config_path();
        let root_dir = match cfg.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("plugin_kv"),
            _ => PathBuf::from("plugin_kv"),
        };
        Self { root_dir }
    }

    fn normalize_server_origin(server_origin: &str) -> String {
        let trimmed = server_origin.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
            return "local".to_string();
        }
        extract_origin(trimmed).unwrap_or_else(|| trimmed.trim_end_matches('/').to_ascii_lowercase())
    }

    fn namespace_path(&self, server_origin: &str, plugin_id: &str) -> PathBuf {
        let norm = Self::normalize_server_origin(server_origin);
        let mut hasher = Sha256::new();
        hasher.update(norm.as_bytes());
        hasher.update(b"\0");
        hasher.update(plugin_id.as_bytes());
        let hash = hex::encode(hasher.finalize());
        self.root_dir.join(format!("{hash}.json"))
    }

    fn load_ns(&self, server_origin: &str, plugin_id: &str) -> KvNamespaceFile {
        let norm = Self::normalize_server_origin(server_origin);
        let path = self.namespace_path(&norm, plugin_id);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(file) = serde_json::from_str::<KvNamespaceFile>(&raw) {
                if file.schema_version == 1
                    && file.server_origin == norm
                    && file.plugin_id == plugin_id
                {
                    return file;
                }
            }
        }
        KvNamespaceFile {
            schema_version: 1,
            server_origin: norm,
            plugin_id: plugin_id.to_string(),
            entries: BTreeMap::new(),
        }
    }

    fn save_ns(&self, ns: &KvNamespaceFile) -> Result<(), BridgeError> {
        fs::create_dir_all(&self.root_dir).map_err(|_| {
            BridgeError::new(BridgeErrorCode::HostError, "failed to create storage directory")
        })?;
        let path = self.namespace_path(&ns.server_origin, &ns.plugin_id);
        let bytes = serde_json::to_vec(ns).map_err(|_| {
            BridgeError::new(BridgeErrorCode::HostError, "failed to serialize storage data")
        })?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, &bytes).map_err(|_| {
            BridgeError::new(BridgeErrorCode::HostError, "failed to write storage data")
        })?;
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
            fs::write(&path, &bytes).map_err(|_| {
                BridgeError::new(BridgeErrorCode::HostError, "failed to persist storage data")
            })?;
        }
        Ok(())
    }

    fn namespace_bytes(entries: &BTreeMap<String, Value>) -> usize {
        serde_json::to_vec(entries).map(|b| b.len()).unwrap_or(usize::MAX)
    }

    pub fn get(&self, server_origin: &str, plugin_id: &str, key: &str) -> Result<Value, BridgeError> {
        if !is_valid_storage_key(key) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "invalid storage key",
            ));
        }
        let ns = self.load_ns(server_origin, plugin_id);
        Ok(ns.entries.get(key).cloned().unwrap_or(Value::Null))
    }

    pub fn set(
        &self,
        server_origin: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), BridgeError> {
        if !is_valid_storage_key(key) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "invalid storage key",
            ));
        }
        let val_bytes = serde_json::to_vec(&value)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if val_bytes > MAX_STORAGE_VALUE_BYTES {
            return Err(BridgeError::new(
                BridgeErrorCode::StorageQuota,
                "storage value exceeds 64 KiB limit",
            ));
        }
        let mut ns = self.load_ns(server_origin, plugin_id);
        let is_new_key = !ns.entries.contains_key(key);
        if is_new_key && ns.entries.len() >= MAX_STORAGE_KEYS_PER_NAMESPACE {
            return Err(BridgeError::new(
                BridgeErrorCode::StorageQuota,
                "storage namespace exceeded 1024 key limit",
            ));
        }
        ns.entries.insert(key.to_string(), value);
        if Self::namespace_bytes(&ns.entries) > MAX_STORAGE_NAMESPACE_BYTES {
            return Err(BridgeError::new(
                BridgeErrorCode::StorageQuota,
                "storage namespace exceeded 1 MiB quota",
            ));
        }
        self.save_ns(&ns)
    }

    pub fn delete(&self, server_origin: &str, plugin_id: &str, key: &str) -> Result<(), BridgeError> {
        if !is_valid_storage_key(key) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "invalid storage key",
            ));
        }
        let mut ns = self.load_ns(server_origin, plugin_id);
        if ns.entries.remove(key).is_some() {
            self.save_ns(&ns)?;
        }
        Ok(())
    }

    pub fn keys(
        &self,
        server_origin: &str,
        plugin_id: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<String>, BridgeError> {
        let pfx = prefix.unwrap_or("");
        if !is_valid_storage_prefix(pfx) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "invalid storage prefix",
            ));
        }
        let ns = self.load_ns(server_origin, plugin_id);
        Ok(ns
            .entries
            .keys()
            .filter(|k| k.starts_with(pfx))
            .cloned()
            .collect())
    }

    /// Removes ALL namespaces belonging to `plugin_id` (called on uninstall, §4.6).
    pub fn delete_plugin_all_namespaces(&self, plugin_id: &str) -> usize {
        let Ok(read_dir) = fs::read_dir(&self.root_dir) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(ns) = serde_json::from_str::<KvNamespaceFile>(&raw) {
                    if ns.plugin_id == plugin_id && fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        removed
    }
}

// ---------------------------------------------------------------------------
// Bridge REST helpers with server error code pass-through (§3.7, §4.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ServerApiErrorBody {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

/// Proxies `message.list` against RushHush Server, stripping attachment URLs
/// and preserving server error codes verbatim.
pub async fn proxy_message_list(
    server_url: &str,
    access_token: &str,
    channel_id: &str,
    before: Option<&str>,
    limit: u32,
) -> Result<Vec<MessageSummary>, BridgeError> {
    if server_url.trim().is_empty() || access_token.trim().is_empty() {
        return Err(BridgeError::new(
            BridgeErrorCode::Unavailable,
            "not connected to server",
        ));
    }
    if !is_valid_id_token(channel_id) {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "invalid channelId",
        ));
    }
    if let Some(b) = before {
        if !is_valid_id_token(b) {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "invalid before cursor",
            ));
        }
    }
    let base = server_url.trim().trim_end_matches('/');
    let mut url = format!("{base}/api/v1/channels/{channel_id}/messages?limit={limit}");
    if let Some(b) = before {
        url.push_str("&before=");
        url.push_str(b);
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .no_proxy()
        .build()
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "HTTP client build failed"))?;
    let resp = client
        .get(&url)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                BridgeError::new(BridgeErrorCode::Timeout, "message.list timed out")
            } else {
                BridgeError::new(BridgeErrorCode::Unavailable, "server unreachable")
            }
        })?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "failed to read server response"))?;
    if !status.is_success() {
        return Err(map_server_rest_error(status.as_u16(), &text));
    }
    #[derive(Deserialize)]
    struct Res {
        messages: Vec<ChatMessage>,
    }
    let parsed: Res = serde_json::from_str(&text)
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "invalid server response"))?;
    Ok(parsed.messages.iter().map(MessageSummary::from).collect())
}

/// Proxies `message.send` against RushHush Server as the current user,
/// stripping attachment URLs and preserving server error codes verbatim.
pub async fn proxy_message_send(
    server_url: &str,
    access_token: &str,
    channel_id: &str,
    content: &str,
) -> Result<MessageSummary, BridgeError> {
    if server_url.trim().is_empty() || access_token.trim().is_empty() {
        return Err(BridgeError::new(
            BridgeErrorCode::Unavailable,
            "not connected to server",
        ));
    }
    if !is_valid_id_token(channel_id) {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "invalid channelId",
        ));
    }
    let base = server_url.trim().trim_end_matches('/');
    let url = format!("{base}/api/v1/channels/{channel_id}/messages");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .no_proxy()
        .build()
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "HTTP client build failed"))?;
    let resp = client
        .post(&url)
        .bearer_auth(access_token)
        .json(&json!({ "content": content }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                BridgeError::new(BridgeErrorCode::Timeout, "message.send timed out")
            } else {
                BridgeError::new(BridgeErrorCode::Unavailable, "server unreachable")
            }
        })?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "failed to read server response"))?;
    if !status.is_success() {
        return Err(map_server_rest_error(status.as_u16(), &text));
    }
    let msg: ChatMessage = serde_json::from_str(&text)
        .map_err(|_| BridgeError::new(BridgeErrorCode::HostError, "invalid server response"))?;
    Ok(MessageSummary::from(&msg))
}

fn map_server_rest_error(status: u16, body: &str) -> BridgeError {
    if let Ok(parsed) = serde_json::from_str::<ServerApiErrorBody>(body) {
        if is_valid_error_code(&parsed.code) {
            let retryable = status == 429 || status >= 500 || parsed.code == "RATE_LIMITED";
            let msg = if parsed.message.is_empty() {
                format!("server returned {}", parsed.code)
            } else {
                parsed.message
            };
            return BridgeError::pass_through(&parsed.code, msg, retryable);
        }
    }
    BridgeError::new(
        if status >= 500 {
            BridgeErrorCode::Unavailable
        } else {
            BridgeErrorCode::HostError
        },
        format!("server request failed with HTTP {status}"),
    )
}

// ---------------------------------------------------------------------------
// Frozen JS SDK & 37 CSS Variables Initialization Script (§2.3, §5, §6)
// ---------------------------------------------------------------------------

/// Generates a randomized, valid JS identifier for the internal host→plugin
/// dispatch callback (e.g. `__rhb_recv_a1b2c3d4...`).
pub fn generate_receiver_name() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes[..16].copy_from_slice(&nanos.to_le_bytes());
    }
    format!("__rhb_recv_{}", hex::encode(bytes))
}

/// Safely encodes a JSON payload string as a JavaScript string literal
/// (escaping U+2028/U+2029 as well) and builds the `evaluate_script` call (§2.3).
pub fn build_host_dispatch_js(receiver_name: &str, json_payload: &str) -> String {
    let escaped = serde_json::to_string(json_payload)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let recv_lit = serde_json::to_string(receiver_name).unwrap_or_else(|_| "\"\"".to_string());
    format!("window[{recv_lit}]&&window[{recv_lit}]({escaped});")
}

/// Builds the initialization script injected via `wry::with_initialization_script`
/// BEFORE any page script executes (§2.3, §5, §6):
/// - Injects all 37 `--rh-*` CSS variables onto `:root` via CSSOM + `data-rh-theme="graphite-dark"` + `color-scheme: dark`
/// - Hardens `navigator.mediaDevices` (defense-in-depth alongside WebView permission denial)
/// - Defines non-configurable, frozen `window.RushHushBridgeError` and `window.RushHushPluginBridge`
pub fn build_init_script(receiver_name: &str, theme: &BridgeTheme) -> String {
    let theme_json = serde_json::to_string(theme)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let recv_lit = serde_json::to_string(receiver_name).unwrap_or_else(|_| "\"__rhb_recv\"".to_string());

    format!(
        r#"(function() {{
  "use strict";
  const _freeze = Object.freeze;
  const _defineProperty = Object.defineProperty;
  const _keys = Object.keys;
  const _stringify = JSON.stringify;
  const _parse = JSON.parse;
  const _setTimeout = window.setTimeout.bind(window);
  const _clearTimeout = window.clearTimeout.bind(window);
  const _postIpc = (window.ipc && typeof window.ipc.postMessage === "function")
    ? window.ipc.postMessage.bind(window.ipc)
    : function() {{ throw new Error("RushHush IPC unavailable"); }};

  // Defense-in-depth: block WebView microphone/camera/screen capture APIs so
  // real-time voice audio stays 100% outside WebView.
  try {{
    const denyMedia = function() {{
      return Promise.reject(new DOMException("Media device access is disabled in RushHush plugin sandbox", "NotAllowedError"));
    }};
    if (navigator.mediaDevices) {{
      for (const fn of ["getUserMedia", "getDisplayMedia", "enumerateDevices"]) {{
        try {{
          _defineProperty(navigator.mediaDevices, fn, {{ value: denyMedia, writable: false, configurable: false }});
        }} catch (_) {{}}
      }}
    }}
  }} catch (_) {{}}

  const INITIAL_THEME = {theme_json};

  function applyTheme(themeObj) {{
    if (!themeObj || typeof themeObj !== "object") return;
    const applyToRoot = function() {{
      const root = document.documentElement;
      if (!root) return false;
      if (typeof themeObj.name === "string") {{
        root.setAttribute("data-rh-theme", themeObj.name);
      }}
      root.style.colorScheme = "dark";
      const vars = themeObj.variables;
      if (vars && typeof vars === "object") {{
        for (const k of _keys(vars)) {{
          if (k.startsWith("--rh-") && typeof vars[k] === "string") {{
            root.style.setProperty(k, vars[k]);
          }}
        }}
      }}
      return true;
    }};
    if (!applyToRoot()) {{
      const onReady = function() {{
        applyToRoot();
        document.removeEventListener("DOMContentLoaded", onReady);
      }};
      document.addEventListener("DOMContentLoaded", onReady);
      try {{
        const obs = new MutationObserver(function() {{
          if (applyToRoot()) obs.disconnect();
        }});
        obs.observe(document, {{ childList: true, subtree: true }});
      }} catch (_) {{}}
    }}
  }}
  applyTheme(INITIAL_THEME);

  class RushHushBridgeError extends Error {{
    constructor(code, message, retryable, details) {{
      super(typeof message === "string" ? message : String(code));
      this.name = "RushHushBridgeError";
      _defineProperty(this, "code", {{ value: String(code || "PLUGIN_BRIDGE_HOST_ERROR"), enumerable: true, writable: false, configurable: false }});
      _defineProperty(this, "retryable", {{ value: Boolean(retryable), enumerable: true, writable: false, configurable: false }});
      if (details !== undefined) {{
        _defineProperty(this, "details", {{ value: details, enumerable: true, writable: false, configurable: false }});
      }}
    }}
  }}

  let nextId = 1;
  const pending = new Map();
  const listeners = new Map();

  function emitEvent(eventName, data) {{
    if (eventName === "theme.changed") {{
      applyTheme(data);
    }}
    if (eventName === "bridge.closing") {{
      for (const [id, entry] of pending.entries()) {{
        _clearTimeout(entry.timer);
        pending.delete(id);
        entry.reject(new RushHushBridgeError("PLUGIN_BRIDGE_CANCELLED", "plugin window is closing", false));
      }}
    }}
    const set = listeners.get(eventName);
    if (!set) return;
    for (const fn of Array.from(set)) {{
      try {{
        fn(data);
      }} catch (_) {{}}
    }}
  }}

  function handleHostMessage(rawJson) {{
    if (typeof rawJson !== "string") return;
    let msg;
    try {{
      msg = _parse(rawJson);
    }} catch (_) {{
      return;
    }}
    if (!msg || typeof msg !== "object" || msg.rhb !== 1) return;
    if (msg.type === "response" && typeof msg.id === "string") {{
      const entry = pending.get(msg.id);
      if (!entry) return;
      pending.delete(msg.id);
      _clearTimeout(entry.timer);
      if (entry.onAbort && entry.signal) {{
        try {{ entry.signal.removeEventListener("abort", entry.onAbort); }} catch (_) {{}}
      }}
      if (msg.ok === true) {{
        entry.resolve(msg.result);
      }} else {{
        const err = msg.error || {{}};
        entry.reject(new RushHushBridgeError(err.code, err.message, err.retryable, err.details));
      }}
    }} else if (msg.type === "event" && typeof msg.event === "string") {{
      emitEvent(msg.event, msg.data);
    }}
  }}

  _defineProperty(window, {recv_lit}, {{
    value: handleHostMessage,
    writable: false,
    enumerable: false,
    configurable: false
  }});

  function sendCancelBestEffort(targetId) {{
    try {{
      const cid = "c-" + (nextId++);
      _postIpc(_stringify({{ rhb: 1, type: "request", id: cid, method: "bridge.cancel", params: {{ id: targetId }} }}));
    }} catch (_) {{}}
  }}

  function call(method, params, options) {{
    if (typeof method !== "string" || method.length === 0) {{
      return Promise.reject(new RushHushBridgeError("PLUGIN_BRIDGE_BAD_MESSAGE", "method must be a non-empty string", false));
    }}
    const opts = (options && typeof options === "object") ? options : {{}};
    const timeoutMs = (typeof opts.timeoutMs === "number" && Number.isInteger(opts.timeoutMs) && opts.timeoutMs >= 100 && opts.timeoutMs <= 60000)
      ? opts.timeoutMs
      : 10000;
    const signal = opts.signal;
    if (signal && signal.aborted) {{
      return Promise.reject(new RushHushBridgeError("PLUGIN_BRIDGE_CANCELLED", "request aborted", false));
    }}
    const id = "req-" + (nextId++);
    const envelope = {{ rhb: 1, type: "request", id: id, method: method, timeoutMs: timeoutMs }};
    if (params !== undefined) {{
      envelope.params = params;
    }}
    return new Promise(function(resolve, reject) {{
      const timer = _setTimeout(function() {{
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        if (entry.onAbort && entry.signal) {{
          try {{ entry.signal.removeEventListener("abort", entry.onAbort); }} catch (_) {{}}
        }}
        reject(new RushHushBridgeError("PLUGIN_BRIDGE_TIMEOUT", "bridge request timed out", true));
      }}, timeoutMs);

      let onAbort = null;
      if (signal && typeof signal.addEventListener === "function") {{
        onAbort = function() {{
          const entry = pending.get(id);
          if (!entry) return;
          pending.delete(id);
          _clearTimeout(entry.timer);
          sendCancelBestEffort(id);
          reject(new RushHushBridgeError("PLUGIN_BRIDGE_CANCELLED", "request aborted by signal", false));
        }};
        signal.addEventListener("abort", onAbort, {{ once: true }});
      }}

      pending.set(id, {{ resolve, reject, timer, signal, onAbort }});
      try {{
        _postIpc(_stringify(envelope));
      }} catch (e) {{
        pending.delete(id);
        _clearTimeout(timer);
        if (onAbort && signal) {{
          try {{ signal.removeEventListener("abort", onAbort); }} catch (_) {{}}
        }}
        reject(new RushHushBridgeError("PLUGIN_BRIDGE_HOST_ERROR", String(e), true));
      }}
    }});
  }}

  function on(event, handler) {{
    if (typeof event !== "string" || typeof handler !== "function") {{
      return function() {{}};
    }}
    let set = listeners.get(event);
    if (!set) {{
      set = new Set();
      listeners.set(event, set);
    }}
    set.add(handler);
    return function() {{ off(event, handler); }};
  }}

  function off(event, handler) {{
    const set = listeners.get(event);
    if (!set) return;
    set.delete(handler);
    if (set.size === 0) listeners.delete(event);
  }}

  const bridge = _freeze({{
    protocolVersion: 1,
    ready: function() {{ return call("host.getContext", {{}}); }},
    call: call,
    on: on,
    off: off,
    voice: _freeze({{
      getState: function() {{ return call("voice.getState", {{}}); }},
      playClip: function(p) {{ return call("voice.playClip", p); }}
    }}),
    channel: _freeze({{
      getCurrent: function() {{ return call("channel.getCurrent", {{}}); }},
      list: function() {{ return call("channel.list", {{}}); }}
    }}),
    message: _freeze({{
      list: function(p) {{ return call("message.list", p === undefined ? {{}} : p); }},
      send: function(p) {{ return call("message.send", p); }}
    }}),
    storage: _freeze({{
      get: function(key) {{ return call("storage.get", {{ key: key }}).then(function(r) {{ return r ? r.value : null; }}); }},
      set: function(key, value) {{ return call("storage.set", {{ key: key, value: value }}).then(function() {{}}); }},
      delete: function(key) {{ return call("storage.delete", {{ key: key }}).then(function() {{}}); }},
      keys: function(prefix) {{ return call("storage.keys", prefix === undefined ? {{}} : {{ prefix: prefix }}).then(function(r) {{ return r ? r.keys : []; }}); }}
    }}),
    ui: _freeze({{
      updateSlot: function(p) {{ return call("ui.updateSlot", p).then(function() {{}}); }},
      toast: function(message, level) {{
        const p = level === undefined ? {{ message: message }} : {{ message: message, level: level }};
        return call("ui.toast", p).then(function() {{}});
      }}
    }}),
    net: _freeze({{
      fetch: function(p) {{ return call("net.fetch", p); }}
    }}),
    window: _freeze({{
      setTitle: function(title) {{ return call("window.setTitle", {{ title: title }}).then(function() {{}}); }},
      close: function() {{ return call("window.close", {{}}).then(function() {{}}); }}
    }})
  }});

  _defineProperty(window, "RushHushBridgeError", {{
    value: RushHushBridgeError,
    writable: false,
    enumerable: true,
    configurable: false
  }});
  _defineProperty(window, "RushHushPluginBridge", {{
    value: bridge,
    writable: false,
    enumerable: true,
    configurable: false
  }});
}})();
"#
    )
}
