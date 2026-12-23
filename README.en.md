# RushHush Desktop

[简体中文](./README.md) · **English**

The native cross-platform desktop client for **RushHush** (Windows / Linux / macOS), built with **pure Rust `iced 0.14` GPU-accelerated multi-window UI** — **zero WebView, zero Electron, zero browser permission prompts**.

## Key Features

- **Pure Rust Native Audio & Multi-Tier AI Noise Suppression (`cpal 0.18`)**:
  - Native WASAPI / CoreAudio / ALSA capture and playback at 48kHz / 480 samples (10ms).
  - Built-in `off`, **`nnnoiseless` (RNNoise, BSD-3)**, and **`deep-filter-rt` (DeepFilterNet3, MIT/Apache-2.0)** with `80Hz` high-pass filter and VAD noise gate (250ms hangover).
  - 4-tier Opus multi-bitrate coexistence (`32k / 64k / 96k / 128k`) with live hot-switching and DSP bypass in `music` tier.
- **Dual-Mode Transport (WebRTC SFU + EasyTier P2P)**: Embedded `webrtc 0.17` SFU client alongside `p2p_bridge.rs` (Opus-over-UDP 16-byte header, jitter buffer, RTT probe), seamless path switching, and `privacyRelayOnly` relay enforcement.
- **Native Transparent In-Game Overlay (`overlay.rs`)**:
  - Independent frameless, always-on-top, transparent tool window powered by `iced::daemon` (hidden from taskbar/Alt+Tab, zero game injection).
  - Locked mode enables OS-level click-through and `WS_EX_NOACTIVATE`; unlocked mode displays a `30px` drag bar and sample rows for easy positioning.
  - Corner presets, speaking-only filter, member limit, opacity, auto-visibility, global hotkeys **`Alt+F9`** (toggle) and **`Alt+F10`** (lock/drag), plus the plugin **`OverlayBadge`** slot.
- **V1 Out-of-Process Sidecar Plugin Host & Standalone EasyTier Plugin**:
  - **True hot-plug & crash isolation**: Windows Named Pipe (`first_pipe_instance` + `reject_remote_clients`) and Unix Domain Socket (`0600` + unlink on drop), 9-byte little-endian framing, and 256-bit `RUSHHUSH_PLUGIN_TOKEN` first-frame auth (`FrameKind` 7/8/9 reserved for V2 media/SHM).
  - **Bidirectional EOF cleanup & pipe deadlock prevention**: Plugin crashes clear UI slots and trigger `session.capabilities_update` SFU fallback; host exit/kill causes the plugin to stop its child processes immediately; `stdout/stderr` are drained asynchronously into a 120-line ring buffer.
  - **Standalone `rushhush-plugin-easytier` binary + Builtin Fallback**: Manages two independent `SidecarManager` slots — `voice` (`--no-tun`) and `game_lan` (`TUN`) — so enabling Game LAN never interrupts active voice P2P.
  - **Declarative UI hot-plugging**: Adds **Settings → Plugins**, `VoiceDockAction` and `OverlayBadge` slots, 12 UI primitives (capped at 256 nodes / 16 depth), and optimistic local draft state (`PluginUiDrafts`).
- **Channel-Synced EasyTier Configuration Page (`easytier_config.rs`)**:
  - Room identity (`networkName`, `networkSecret`, base `bootstrapPeers`, ticket `virtualIpv4`) always follows the active RushHush channel `MeshTicket`.
  - Game LAN screen features two sub-tabs: **Console** and **EasyTier Config** (also reachable from the Plugins card), covering 5 collapsible groups aligned with `easytier-game` (basic/channel-synced, game acceleration & UDP broadcast relay, NAT/privacy/encryption, virtual NIC/subnet/port-forward, custom binary/log level/redacted CLI & TOML preview).
  - Voice P2P locks `enable_tun = false`, `private_mode = true`, and default encryption, inheriting only safe network-layer tuning options.
- **Full Client Capabilities**: Multi-instance manager, attachments (native picker, window drag-and-drop, thumbnail cache, lightbox & save-as), admin channel settings overlay, member right-click menu, and global Push-to-Talk (PTT).

## Directory Structure

```text
.github/workflows/
├── ci.yml                              # Windows / Linux / macOS cargo check + cargo test gate
└── release.yml                         # Win(.zip) / Linux(.tar.gz) / macOS(.app + .dmg) release builds
packaging/macos/
└── Info.plist.template                 # macOS .app metadata & microphone/local-network usage descriptions
scripts/
└── package-macos.sh                    # Builds RushHush.app, ad-hoc signs it, and creates the .dmg image
src-tauri/
├── Cargo.toml                          # Two binaries: rushhush-desktop + rushhush-plugin-easytier
├── plugins/rushhush.easytier/
│   └── manifest.json                   # External EasyTier plugin manifest
├── binaries/                           # Optional bundled easytier-core-<target-triple>[.exe]
├── icons/                              # App icons
├── tests/
│   └── plugin_easytier_ipc.rs          # Real subprocess E2E IPC / config RPC / crash test
└── src/
    ├── main.rs                         # iced 0.14 multi-window entrypoint & UI views
    ├── lib.rs                          # rushhush_desktop_core exports
    ├── ui_theme.rs                     # Graphite palette & iced widget styles
    ├── api_client.rs                   # REST / WS client (dynamic capabilities & attachments)
    ├── config_store.rs                 # App config persistence (disabled_plugins / overlay_*)
    ├── easytier_config.rs              # 5-group EasyTier config, validation & ticket merge
    ├── sidecar.rs                      # easytier-core lifecycle, CLI/TOML & 120-line drain
    ├── commands.rs                     # AppRuntime, ticket merging & audio wrappers
    ├── native_audio.rs                 # cpal 0.18 native capture/mixing/cues
    ├── audio_dsp.rs                    # DeepFilterNet3 + RNNoise + 80Hz HPF + VAD Gate
    ├── audio_quality.rs                # 4-tier Opus bitrate & adaptive cap logic
    ├── audio_frame.rs                  # 16-byte Opus-over-EasyTier frame codec
    ├── jitter_buffer.rs                # Reordering & key-revision filtering
    ├── p2p_engine.rs / p2p_bridge.rs   # P2P UDP bridge & RTT probing
    ├── sfu_client.rs                   # webrtc 0.17 SFU client
    ├── overlay.rs                      # Overlay layout, hotkey polling & Win32 tool styles
    ├── ptt.rs                          # Global Push-to-Talk
    ├── plugin_manifest.rs              # Discovery, ID sanitization & SHA-256 verification
    ├── plugin_ipc.rs                   # Named Pipe / UDS + 9B framing + token auth
    ├── plugin_ui.rs                    # Declarative UiNode, validation & PluginUiDrafts
    ├── plugin_host.rs                  # PluginHost, Builtin Fallback & typed RPCs
    └── bin/plugin_easytier.rs          # Standalone dual-session EasyTier plugin binary
```

## Plugin & Config Locations

- **Plugin discovery priority** (higher priority overrides matching `id`):
  1. User plugins dir: Windows `%APPDATA%\RushHush\plugins\<id>\manifest.json`; Unix `$XDG_CONFIG_HOME/rushhush/plugins/<id>/manifest.json` or `~/.config/rushhush/plugins/<id>/manifest.json`
  2. Bundled plugins dir: `<exe_dir>/plugins/<id>/manifest.json`, macOS `.app/Contents/Resources/plugins/<id>/manifest.json` (plus dev `src-tauri/plugins/` and `<exe_dir>` sibling binary probe)
  3. Builtin Fallback: activates automatically if no external `rushhush-plugin-easytier` binary is present
- **EasyTier config file**: `%APPDATA%\RushHush\plugins\rushhush.easytier\config.json` (Unix: `$XDG_CONFIG_HOME/rushhush/plugins/rushhush.easytier/config.json`; override in tests via `RUSHHUSH_EASYTIER_CONFIG_PATH`).

## Prerequisites

- **Rust**: stable toolchain
- **Linux system libraries**:
  ```bash
  sudo apt-get install -y --no-install-recommends \
    pkg-config libasound2-dev libgtk-3-dev \
    libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
  ```

## Build & Test

```bash
cd src-tauri

# Type-check all targets (app, plugin binary, integration tests)
cargo check --all-targets

# Run unit tests and real subprocess E2E IPC test
cargo test

# Build release binaries (rushhush-desktop & rushhush-plugin-easytier)
cargo build --release
```

> Release binaries are emitted under `src-tauri/target/release/`.

### macOS `.app` & `.dmg` Packaging

On macOS, run the packaging script to build the release binaries, generate `AppIcon.icns` from `icon.png`, assemble `RushHush.app` (including `Info.plist` with `NSMicrophoneUsageDescription` and `rushhush-plugin-easytier`), ad-hoc sign it, and create a drag-to-install `.dmg`:

```bash
bash scripts/package-macos.sh
# Outputs: dist/RushHush.app and dist/rushhush-desktop-macos-arm64.dmg
```

- When an Apple Developer certificate is available, pass `MACOS_SIGN_IDENTITY="Developer ID Application: ..."` to sign with hardened runtime and timestamp.
- **First launch note (ad-hoc signed builds)**: After dragging `RushHush.app` into `/Applications`, if macOS Gatekeeper warns about an unverified developer, right-click `RushHush.app` → **Open**, or run `xattr -cr /Applications/RushHush.app` once. Microphone permissions are attributed directly to **RushHush** rather than Terminal.

## GitHub Actions & Releases

- `.github/workflows/ci.yml` — Runs `cargo check --all-targets` and `cargo test` on `ubuntu-latest`, `windows-latest`, and `macos-latest`.
- `.github/workflows/release.yml` — Builds Windows (`.zip`), Linux (`.tar.gz`), and macOS (`.app` + `.dmg`) release artifacts with `rushhush-plugin-easytier` + `manifest.json` and publishes GitHub Releases with `SHA256SUMS.txt` on `v*` tags.

## LGPL-3.0 Compliance

`easytier-core` runs strictly as an isolated child process and is never statically linked into the client or plugin binary. Users can specify or replace a custom `easytier-core` executable directly inside **EasyTier Config → Core Binary & Logging**. See [`THIRD_PARTY_NOTICES.md`](https://github.com/RushHush/rushhush-docs/blob/main/THIRD_PARTY_NOTICES.md).

## Ecosystem

[`rushhush-docs`](https://github.com/RushHush/rushhush-docs) · [`rushhush-server`](https://github.com/RushHush/rushhush-server) · [`rushhush-web`](https://github.com/RushHush/rushhush-web) · [`rushhush-desktop`](https://github.com/RushHush/rushhush-desktop) · [`rushhush-mobile`](https://github.com/RushHush/rushhush-mobile) · [`rushhush-website`](https://github.com/RushHush/rushhush-website)
