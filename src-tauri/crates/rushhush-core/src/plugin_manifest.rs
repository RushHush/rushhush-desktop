//! Plugin manifest schema, platform resolution, SHA-256 verification, and discovery priority.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const EASYTIER_MANIFEST_ID: &str = "rushhush.easytier";
pub const SCREENSHARE_MANIFEST_ID: &str = "rushhush.screenshare";

fn default_api_version() -> u32 {
    1
}

fn default_auto_start() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub ui_slots: Vec<String>,
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
    /// Map from platform key (e.g. `"windows-x86_64"`) to relative binary path inside plugin dir.
    #[serde(default)]
    pub entrypoints: BTreeMap<String, String>,
    /// Optional map from platform key to expected hex SHA-256 digest of the entrypoint binary.
    #[serde(default)]
    pub sha256: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginSource {
    UserDir,
    BundledDir,
    BuiltinFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginDescriptor {
    pub manifest: PluginManifest,
    pub source: PluginSource,
    pub plugin_dir: PathBuf,
    pub binary_path: Option<PathBuf>,
    pub sha256_verified: bool,
}

/// Validates a plugin ID: 1..=64 ASCII chars in `[a-zA-Z0-9._-]`, no `..`, not `.`.
pub fn sanitize_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 {
        return false;
    }
    if id == "." || id.contains("..") {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Returns the normalized platform key matching manifest `entrypoints` and `sha256` maps.
pub fn current_platform_key() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows-x86_64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "windows-aarch64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x86_64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "macos-x86_64"
    } else {
        "unknown"
    }
}

/// Returns the per-user plugin directory.
pub fn user_plugins_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("RushHush").join("plugins");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("RushHush")
                .join("plugins");
        }
        PathBuf::from("plugins")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("rushhush").join("plugins");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("rushhush")
                .join("plugins");
        }
        PathBuf::from("plugins")
    }
}

/// Returns `<exe_dir>/plugins` if the current executable directory can be resolved.
pub fn bundled_plugins_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("plugins")))
}

/// Computes SHA-256 of `path` and compares against `expected_hex` (case-insensitive).
pub fn verify_binary_sha256(path: &Path, expected_hex: &str) -> Result<bool, String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid expected SHA-256 hex string: '{expected_hex}'"));
    }

    let file = File::open(path)
        .map_err(|e| format!("failed to open '{}' for SHA-256 check: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("failed to read '{}' for SHA-256 check: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    Ok(actual == expected)
}

fn safe_relative_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(base.join(rel_path))
}

fn apply_binary_and_hash(desc: &mut PluginDescriptor, candidate: PathBuf) {
    let platform = current_platform_key();
    if !candidate.is_file() {
        return;
    }
    if let Some(expected) = desc.manifest.sha256.get(platform) {
        match verify_binary_sha256(&candidate, expected) {
            Ok(true) => {
                desc.sha256_verified = true;
                desc.binary_path = Some(candidate);
            }
            Ok(false) | Err(_) => {
                desc.sha256_verified = false;
                desc.binary_path = None;
            }
        }
    } else {
        desc.sha256_verified = false;
        desc.binary_path = Some(candidate);
    }
}

/// Loads a single plugin descriptor from `<plugin_dir>/manifest.json`.
pub fn load_plugin_descriptor(plugin_dir: &Path, source: PluginSource) -> Option<PluginDescriptor> {
    let manifest_path = plugin_dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path).ok()?;
    let manifest: PluginManifest = serde_json::from_str(&raw).ok()?;
    if !sanitize_plugin_id(&manifest.id) {
        return None;
    }

    let mut desc = PluginDescriptor {
        manifest,
        source,
        plugin_dir: plugin_dir.to_path_buf(),
        binary_path: None,
        sha256_verified: false,
    };

    let platform = current_platform_key();
    if let Some(rel) = desc.manifest.entrypoints.get(platform).cloned() {
        if let Some(candidate) = safe_relative_join(plugin_dir, &rel) {
            apply_binary_and_hash(&mut desc, candidate);
        }
    }

    Some(desc)
}

fn scan_plugins_root(root: &Path, source: PluginSource, out: &mut Vec<PluginDescriptor>, seen: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    for dir in dirs {
        if let Some(desc) = load_plugin_descriptor(&dir, source) {
            if seen.insert(desc.manifest.id.clone()) {
                out.push(desc);
            }
        }
    }
}

fn sibling_plugin_binary(stem: &str) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    };
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let candidate = exe_dir.join(bin_name);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn sibling_easytier_plugin_binary() -> Option<PathBuf> {
    sibling_plugin_binary("rushhush-plugin-easytier")
}

fn sibling_screenshare_plugin_binary() -> Option<PathBuf> {
    sibling_plugin_binary("rushhush-plugin-screenshare")
}

/// Returns the Builtin Fallback descriptor for `rushhush.easytier`.
pub fn builtin_easytier_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        manifest: PluginManifest {
            id: EASYTIER_MANIFEST_ID.to_string(),
            name: "EasyTier Mesh".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: "Built-in fallback EasyTier manager (voice P2P mesh + Game LAN TUN)."
                .to_string(),
            api_version: 1,
            capabilities: vec!["mesh.easytier".to_string(), "game.lan".to_string()],
            ui_slots: vec![
                "SettingsPluginPanel".to_string(),
                "VoiceDockAction".to_string(),
                "OverlayBadge".to_string(),
            ],
            auto_start: true,
            entrypoints: BTreeMap::new(),
            sha256: BTreeMap::new(),
        },
        source: PluginSource::BuiltinFallback,
        plugin_dir: PathBuf::new(),
        binary_path: None,
        sha256_verified: true,
    }
}

/// Discovers plugins in priority order:
/// 1. User dir (`%APPDATA%\RushHush\plugins` or `$XDG_CONFIG_HOME/rushhush/plugins`)
/// 2. Bundled dir (`<exe_dir>/plugins`), dev `<workspace_root>/plugins` (`src-tauri/plugins`), and sibling `rushhush-plugin-easytier(.exe)`
/// 3. Builtin fallback for `rushhush.easytier` when no external binary is found.
pub fn discover_plugins() -> Vec<PluginDescriptor> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. User directory (highest priority).
    scan_plugins_root(&user_plugins_dir(), PluginSource::UserDir, &mut found, &mut seen);

    // 2a. Bundled directory next to executable.
    if let Some(bundled) = bundled_plugins_dir() {
        scan_plugins_root(&bundled, PluginSource::BundledDir, &mut found, &mut seen);
    }

    // 2b. Dev manifest directory.
    let dev_plugins = crate::dev_asset_root().join("plugins");
    scan_plugins_root(&dev_plugins, PluginSource::BundledDir, &mut found, &mut seen);

    // 2c. Sibling binary probe for rushhush-plugin-easytier(.exe).
    if let Some(sibling_bin) = sibling_easytier_plugin_binary() {
        if let Some(existing) = found
            .iter_mut()
            .find(|d| d.manifest.id == EASYTIER_MANIFEST_ID && d.binary_path.is_none())
        {
            if existing.source != PluginSource::UserDir
                || !existing
                    .manifest
                    .sha256
                    .contains_key(current_platform_key())
            {
                apply_binary_and_hash(existing, sibling_bin);
            }
        } else if !seen.contains(EASYTIER_MANIFEST_ID) {
            let mut desc = builtin_easytier_descriptor();
            desc.source = PluginSource::BundledDir;
            desc.plugin_dir = sibling_bin.parent().map(Path::to_path_buf).unwrap_or_default();
            desc.binary_path = Some(sibling_bin);
            desc.sha256_verified = false;
            seen.insert(EASYTIER_MANIFEST_ID.to_string());
            found.push(desc);
        }
    }

    // 2d. Sibling binary probe for rushhush-plugin-screenshare(.exe) (strictly out-of-process).
    if let Some(sibling_bin) = sibling_screenshare_plugin_binary() {
        if let Some(existing) = found
            .iter_mut()
            .find(|d| d.manifest.id == SCREENSHARE_MANIFEST_ID && d.binary_path.is_none())
        {
            if existing.source != PluginSource::UserDir
                || !existing
                    .manifest
                    .sha256
                    .contains_key(current_platform_key())
            {
                apply_binary_and_hash(existing, sibling_bin);
            }
        }
    }

    // 3. Builtin fallback if no external rushhush.easytier binary was resolved.
    let has_easytier_binary = found
        .iter()
        .any(|d| d.manifest.id == EASYTIER_MANIFEST_ID && d.binary_path.is_some());
    if !has_easytier_binary {
        found.retain(|d| d.manifest.id != EASYTIER_MANIFEST_ID);
        found.push(builtin_easytier_descriptor());
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_plugin_id_rules() {
        assert!(sanitize_plugin_id("rushhush.easytier"));
        assert!(sanitize_plugin_id("my_plugin-01"));
        assert!(!sanitize_plugin_id(""));
        assert!(!sanitize_plugin_id("."));
        assert!(!sanitize_plugin_id("foo..bar"));
        assert!(!sanitize_plugin_id("../evil"));
        assert!(!sanitize_plugin_id("a/b"));
        assert!(!sanitize_plugin_id("a\\b"));
        assert!(!sanitize_plugin_id("space name"));
        assert!(!sanitize_plugin_id(&"a".repeat(65)));
    }

    #[test]
    fn sha256_verification_matches_and_detects_tampering() {
        let tmp = std::env::temp_dir().join(format!(
            "rushhush-sha256-test-{}.bin",
            std::process::id()
        ));
        fs::write(&tmp, b"hello-plugin").expect("write temp file");
        let expected = hex::encode(Sha256::digest(b"hello-plugin"));
        assert_eq!(verify_binary_sha256(&tmp, &expected), Ok(true));
        assert_eq!(
            verify_binary_sha256(&tmp, &expected.to_ascii_uppercase()),
            Ok(true)
        );
        let wrong = "0".repeat(64);
        assert_eq!(verify_binary_sha256(&tmp, &wrong), Ok(false));
        assert!(verify_binary_sha256(&tmp, "not-hex").is_err());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn platform_key_is_known_string() {
        let key = current_platform_key();
        assert!(!key.is_empty());
        assert_ne!(key, "unknown");
    }
}
