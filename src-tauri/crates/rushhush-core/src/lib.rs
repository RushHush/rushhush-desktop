//! `rushhush-core`: UI-agnostic RushHush desktop core library.
//!
//! Owns every real-time media / network / plugin-host capability so the
//! `iced` desktop shell (`rushhush-desktop`) and sidecar plugin binaries
//! (`rushhush-plugin-easytier`) can share it without pulling in any UI or
//! WebView dependency:
//!
//! - Audio: `native_audio` (cpal I/O), `audio_dsp` (DeepFilterNet3 / RNNoise),
//!   `audio_dsp_plugin` (V2.5 pluggable `audio-dsp` slot & MIT CLAP host boundary),
//!   `audio_frame`, `audio_quality`, `jitter_buffer`
//! - Transport & signaling: `sfu_client` (WebRTC SFU), `p2p_engine`,
//!   `p2p_bridge`, `api_client` (REST + WS)
//! - Runtime & config: `commands`, `config_store`, `easytier_config`, `sidecar`
//! - Plugin host: `plugin_manifest`, `plugin_ipc`, `plugin_ui`, `plugin_host`
//! - Platform helpers: `ptt`, `overlay`

use std::path::{Path, PathBuf};

pub mod api_client;
pub mod audio_dsp;
pub mod audio_dsp_plugin;
pub mod audio_frame;
pub mod audio_quality;
pub mod commands;
pub mod config_store;
pub mod easytier_config;
pub mod jitter_buffer;
pub mod native_audio;
pub mod overlay;
pub mod p2p_bridge;
pub mod p2p_engine;
pub mod plugin_bridge;
pub mod plugin_host;
pub mod plugin_ipc;
pub mod plugin_json;
pub mod plugin_manifest;
pub mod plugin_package;
pub mod plugin_registry;
pub mod plugin_room;
pub mod plugin_shm;
pub mod plugin_trust;
pub mod plugin_ui;
pub mod plugin_wasm;
pub mod plugin_zip;
pub mod ptt;
pub mod sfu_client;
pub mod sidecar;

/// Dev-time asset root: the Cargo workspace root (`src-tauri/`), which holds
/// `plugins/`, `binaries/` and `icons/`.
///
/// This crate lives at `src-tauri/crates/rushhush-core`, so its own
/// `CARGO_MANIFEST_DIR` is two levels below the workspace root. Only used as a
/// development fallback after the `<exe_dir>`-relative release lookups.
pub fn dev_asset_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::dev_asset_root;

    #[test]
    fn dev_asset_root_points_at_workspace_root() {
        let root = dev_asset_root();
        assert!(
            root.join("plugins")
                .join("rushhush.easytier")
                .join("manifest.json")
                .is_file(),
            "bundled EasyTier manifest not found under {}",
            root.display()
        );
        assert!(root.join("binaries").is_dir());
        assert!(root.join("icons").join("app.rc").is_file());
        assert!(root.join("Cargo.toml").is_file());
    }
}
