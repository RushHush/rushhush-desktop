//! Plugin host supervisor managing external IPC plugins, capability registry,
//! declarative UI specs, crash isolation, and Builtin EasyTier Fallback.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::easytier_config::{load_easytier_config, save_easytier_config, EasyTierUserConfig};
use crate::plugin_ipc::{
    decode_json, decode_media_audio, decode_media_video, decode_shm_frame, encode_json,
    generate_ipc_token, ipc_endpoint_path, read_frame, verify_token_constant_time, write_frame,
    ControlReqPayload, ControlRespPayload, EventPayload, FrameKind, HelloPayload, MediaAudioFrame,
    MediaVideoFrame, PluginIpcServer, ShmFramePayload, UiActionPayload, UiSpecPayload,
    VideoCodecId, ENV_PLUGIN_ID, ENV_PLUGIN_IPC, ENV_PLUGIN_TOKEN, PLUGIN_API_VERSION,
};
use crate::plugin_manifest::{discover_plugins, PluginDescriptor, PluginManifest, PluginSource};
use crate::plugin_package::{
    InstalledPackageRecord, PluginKind, PluginPackageManager, PluginPlatform, PluginUiMode,
    SignatureStatus, VerifyOptions,
};
use crate::plugin_shm::{ShmRgbaSnapshot, ShmRingReader};
use crate::plugin_trust::TrustStore;
use crate::plugin_ui::{validate_ui_spec, PluginSlot, UiButtonStyle, UiNode, UiTone};
use crate::plugin_wasm::{
    plugin_kv_path, PluginKvStore, UiUpdateEffect, WasmCallEffects, WasmEventKind, WasmHostLimits,
    WasmPluginInstance, WasmStopHandle, EVENT_CUSTOM, MAX_RECENT_LOGS,
};
use crate::sidecar::{resolve_easytier_binary_with_override, MeshLaunchConfig, SidecarManager};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const EASYTIER_PLUGIN_ID: &str = "rushhush.easytier";
pub const SCREENSHARE_PLUGIN_ID: &str = "rushhush.screenshare";
pub const CAP_MESH_EASYTIER: &str = "mesh.easytier";
pub const CAP_GAME_LAN: &str = "game.lan";
pub const CAP_VOICE_OPUS: &str = "voice.opus";
pub const CAP_MEDIA_SCREEN: &str = "media.screen";

const MAX_HOST_EVENTS: usize = 256;
const MAX_SHM_CANVASES_PER_PLUGIN: usize = 16;
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "reason", rename_all = "camelCase")]
pub enum PluginRuntimeState {
    Stopped,
    Starting,
    Running,
    BuiltinActive,
    Disabled,
    Crashed(String),
}

fn default_snapshot_kind() -> PluginKind {
    PluginKind::Sidecar
}

fn default_snapshot_api_version() -> u32 {
    1
}

fn default_snapshot_ui_mode() -> PluginUiMode {
    PluginUiMode::None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginStatusSnapshot {
    pub id: String,
    pub name: String,
    pub version: String,
    pub source: PluginSource,
    pub plugin_dir: PathBuf,
    pub binary_path: Option<PathBuf>,
    pub sha256_verified: bool,
    pub enabled: bool,
    pub state: PluginRuntimeState,
    pub capabilities: Vec<String>,
    pub ui_slots: Vec<String>,
    pub error: Option<String>,
    pub ui_specs: BTreeMap<PluginSlot, Vec<UiNode>>,
    #[serde(default = "default_snapshot_kind")]
    pub kind: PluginKind,
    #[serde(default = "default_snapshot_api_version")]
    pub api_version: u32,
    #[serde(default = "default_snapshot_ui_mode")]
    pub ui_mode: PluginUiMode,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_status: Option<SignatureStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default)]
    pub recent_logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HostEvent {
    UiUpdated {
        plugin_id: String,
        slot: PluginSlot,
    },
    PluginCrashed {
        plugin_id: String,
        error: String,
    },
    CapabilitiesChanged {
        capabilities: Vec<String>,
    },
    HostAction {
        plugin_id: String,
        action: String,
        value: serde_json::Value,
    },
    ShmFrameReady {
        plugin_id: String,
        frame: ShmFramePayload,
    },
}

/// Capturable screen / window / synthetic test source advertised by `rushhush.screenshare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenCaptureSource {
    pub id: String,
    pub name: String,
    /// `"synthetic"` | `"display"` | `"window"`.
    pub kind: String,
    pub width: u32,
    pub height: u32,
    /// `"synthetic"` | `"dxgi"` | `"pipewire"` | `"screencapturekit"`.
    pub backend: String,
}

/// Parameters for `screenshare.start` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshareStartParams {
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub codec: Option<VideoCodecId>,
    #[serde(default)]
    pub include_audio: bool,
    #[serde(default)]
    pub canvas_id: Option<String>,
}

impl Default for ScreenshareStartParams {
    fn default() -> Self {
        Self {
            source_id: Some("synthetic-bars".to_string()),
            width: Some(640),
            height: Some(360),
            fps: Some(15),
            codec: Some(VideoCodecId::Vp8),
            include_audio: false,
            canvas_id: Some("screenshare_preview".to_string()),
        }
    }
}

/// Runtime status of `rushhush.screenshare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshareStatus {
    pub backend: String,
    pub sharing: bool,
    #[serde(default)]
    pub source_id: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodecId,
    pub include_audio: bool,
    pub canvas_id: String,
    #[serde(default)]
    pub shm_name: Option<String>,
    pub frames_sent: u64,
    #[serde(default)]
    pub recent_logs: Vec<String>,
}

impl ScreenshareStatus {
    pub fn idle() -> Self {
        Self {
            backend: "unavailable".to_string(),
            sharing: false,
            source_id: None,
            width: 640,
            height: 360,
            fps: 15,
            codec: VideoCodecId::Vp8,
            include_audio: false,
            canvas_id: "screenshare_preview".to_string(),
            shm_name: None,
            frames_sent: 0,
            recent_logs: Vec::new(),
        }
    }
}

/// Per-plugin counters for V2 high-throughput frames (`kind=7/8/9`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PluginMediaCounters {
    pub shm_frames: u64,
    pub media_video_frames: u64,
    pub media_audio_frames: u64,
}

/// Builds canonical declarative + `TextureCanvas` UI specs for `rushhush.screenshare`.
pub fn build_screenshare_ui_specs(
    status: &ScreenshareStatus,
) -> BTreeMap<PluginSlot, Vec<UiNode>> {
    let mut specs = BTreeMap::new();
    let preview_w = status.width.clamp(160, 1280);
    let preview_h = status.height.clamp(90, 720);

    let panel_nodes = vec![UiNode::Card {
        title: Some("Screen Share Sidecar Plugin".to_string()),
        children: vec![UiNode::Column {
            gap: 8,
            children: vec![
                UiNode::Row {
                    gap: 8,
                    children: vec![
                        UiNode::Badge {
                            text: if status.sharing {
                                format!("LIVE {}x{} @{}fps", status.width, status.height, status.fps)
                            } else {
                                "IDLE".to_string()
                            },
                            tone: if status.sharing {
                                UiTone::Success
                            } else {
                                UiTone::Muted
                            },
                        },
                        UiNode::Badge {
                            text: format!("Backend: {}", status.backend),
                            tone: UiTone::Secondary,
                        },
                        UiNode::Badge {
                            text: status.codec.mime_type().to_string(),
                            tone: UiTone::Primary,
                        },
                    ],
                },
                UiNode::TextureCanvas {
                    id: status.canvas_id.clone(),
                    width: preview_w,
                    height: preview_h,
                },
                UiNode::Divider,
                UiNode::Row {
                    gap: 8,
                    children: vec![
                        UiNode::Button {
                            id: "btn_start_screenshare".to_string(),
                            label: "Start Screen Share".to_string(),
                            style: UiButtonStyle::Primary,
                            disabled: status.sharing,
                        },
                        UiNode::Button {
                            id: "btn_stop_screenshare".to_string(),
                            label: "Stop Screen Share".to_string(),
                            style: UiButtonStyle::Danger,
                            disabled: !status.sharing,
                        },
                    ],
                },
            ],
        }],
    }];

    let dock_nodes = vec![UiNode::Button {
        id: "btn_toggle_screenshare".to_string(),
        label: if status.sharing {
            "停止共享".to_string()
        } else {
            "共享屏幕".to_string()
        },
        style: if status.sharing {
            UiButtonStyle::Danger
        } else {
            UiButtonStyle::Secondary
        },
        disabled: false,
    }];

    let overlay_nodes = vec![UiNode::Badge {
        text: if status.sharing {
            "SCREEN LIVE".to_string()
        } else {
            "SCREEN IDLE".to_string()
        },
        tone: if status.sharing {
            UiTone::Success
        } else {
            UiTone::Muted
        },
    }];

    let workspace_nodes = vec![UiNode::Card {
        title: Some("屏幕共享预览（ShmFrame TextureCanvas）".to_string()),
        children: vec![UiNode::TextureCanvas {
            id: status.canvas_id.clone(),
            width: preview_w,
            height: preview_h,
        }],
    }];

    specs.insert(PluginSlot::SettingsPluginPanel, panel_nodes);
    specs.insert(PluginSlot::VoiceDockAction, dock_nodes);
    specs.insert(PluginSlot::OverlayBadge, overlay_nodes);
    specs.insert(PluginSlot::WorkspaceCustomTab, workspace_nodes);
    specs
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EasyTierSessionStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub active_network: Option<String>,
    pub virtual_ipv4: Option<String>,
    pub enable_tun: bool,
    pub recent_logs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EasyTierPluginStatus {
    /// `"external"` | `"builtin"` | `"unavailable"`.
    pub backend: String,
    pub easytier_path: String,
    pub easytier_available: bool,
    pub voice: EasyTierSessionStatus,
    pub game_lan: EasyTierSessionStatus,
}

impl EasyTierPluginStatus {
    pub fn unavailable() -> Self {
        Self {
            backend: "unavailable".to_string(),
            easytier_path: String::new(),
            easytier_available: false,
            voice: EasyTierSessionStatus::default(),
            game_lan: EasyTierSessionStatus::default(),
        }
    }
}

/// Builds the canonical declarative UI specs for the EasyTier plugin (shared by
/// both Builtin Fallback and the standalone `rushhush-plugin-easytier` binary).
pub fn build_easytier_ui_specs(status: &EasyTierPluginStatus) -> BTreeMap<PluginSlot, Vec<UiNode>> {
    let mut specs = BTreeMap::new();

    let backend_tone = match status.backend.as_str() {
        "external" => UiTone::Success,
        "builtin" => UiTone::Warning,
        _ => UiTone::Danger,
    };

    let lan_text = if status.game_lan.running {
        format!(
            "Game LAN (TUN): Running ({})",
            status.game_lan.virtual_ipv4.as_deref().unwrap_or("active")
        )
    } else {
        "Game LAN (TUN): Idle (开启后支持同频道语音 P2P 直连)".to_string()
    };

    let panel_nodes = vec![UiNode::Card {
        title: Some("EasyTier Game LAN Plugin".to_string()),
        children: vec![UiNode::Column {
            gap: 8,
            children: vec![
                UiNode::Row {
                    gap: 8,
                    children: vec![
                        UiNode::Badge {
                            text: format!("Backend: {}", status.backend),
                            tone: backend_tone,
                        },
                        UiNode::Badge {
                            text: if status.easytier_available {
                                "Binary Ready".to_string()
                            } else {
                                "Binary Missing".to_string()
                            },
                            tone: if status.easytier_available {
                                UiTone::Success
                            } else {
                                UiTone::Danger
                            },
                        },
                    ],
                },
                UiNode::Text {
                    text: lan_text,
                    tone: if status.game_lan.running {
                        UiTone::Success
                    } else {
                        UiTone::Muted
                    },
                },
                UiNode::Divider,
                UiNode::Row {
                    gap: 8,
                    children: vec![
                        UiNode::Button {
                            id: "btn_open_game_lan".to_string(),
                            label: "Open Game LAN".to_string(),
                            style: UiButtonStyle::Secondary,
                            disabled: false,
                        },
                        UiNode::Button {
                            id: "btn_open_config".to_string(),
                            label: "配置 EasyTier".to_string(),
                            style: UiButtonStyle::Secondary,
                            disabled: false,
                        },
                        UiNode::Button {
                            id: "btn_start_game_lan".to_string(),
                            label: "Start Game LAN".to_string(),
                            style: UiButtonStyle::Primary,
                            disabled: status.game_lan.running,
                        },
                        UiNode::Button {
                            id: "btn_stop_game_lan".to_string(),
                            label: "Stop Game LAN".to_string(),
                            style: UiButtonStyle::Danger,
                            disabled: !status.game_lan.running,
                        },
                        UiNode::Button {
                            id: "btn_refresh".to_string(),
                            label: "Refresh".to_string(),
                            style: UiButtonStyle::Secondary,
                            disabled: false,
                        },
                    ],
                },
            ],
        }],
    }];

    let dock_badge = if status.game_lan.running {
        UiNode::Badge {
            text: "LAN ON".to_string(),
            tone: UiTone::Success,
        }
    } else {
        UiNode::Badge {
            text: "LAN".to_string(),
            tone: UiTone::Muted,
        }
    };

    let dock_nodes = vec![UiNode::Row {
        gap: 6,
        children: vec![
            dock_badge,
            UiNode::Button {
                id: "btn_open_game_lan".to_string(),
                label: "LAN".to_string(),
                style: UiButtonStyle::Secondary,
                disabled: false,
            },
        ],
    }];

    let overlay_nodes = vec![UiNode::Badge {
        text: if status.game_lan.running {
            "LAN ON".to_string()
        } else {
            "LAN OFF".to_string()
        },
        tone: if status.game_lan.running {
            UiTone::Success
        } else {
            UiTone::Muted
        },
    }];

    specs.insert(PluginSlot::SettingsPluginPanel, panel_nodes);
    specs.insert(PluginSlot::VoiceDockAction, dock_nodes);
    specs.insert(PluginSlot::OverlayBadge, overlay_nodes);
    specs
}

type PendingMap = Arc<Mutex<HashMap<u32, oneshot::Sender<ControlRespPayload>>>>;

enum OutboundCmd {
    Frame {
        kind: FrameKind,
        req_id: u32,
        payload: Vec<u8>,
    },
}

enum WasmWorkerCmd {
    Event { kind: u32, payload: Vec<u8> },
    UiAction(UiActionPayload),
    Stop,
}

struct WasmRunningHandle {
    cmd_tx: std_mpsc::SyncSender<WasmWorkerCmd>,
    cancelled: Arc<AtomicBool>,
    stop_handle: Arc<Mutex<Option<WasmStopHandle>>>,
    join: Option<JoinHandle<()>>,
}

impl WasmRunningHandle {
    /// Signals immediate stop (interrupting any in-flight Wasm via epoch) and
    /// returns the worker `JoinHandle` without blocking the caller.
    fn signal_stop(mut self) -> Option<JoinHandle<()>> {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.stop_handle.lock() {
            if let Some(h) = guard.as_ref() {
                h.interrupt();
            }
        }
        let _ = self.cmd_tx.try_send(WasmWorkerCmd::Stop);
        drop(self.cmd_tx);
        self.join.take()
    }
}

enum PluginBackend {
    V1Sidecar,
    V2Wasm {
        record: InstalledPackageRecord,
        active_signature_status: SignatureStatus,
        active_key_id: Option<String>,
        permissions: Vec<String>,
        ui_mode: PluginUiMode,
        running: Option<WasmRunningHandle>,
        prev_joins: Vec<JoinHandle<()>>,
    },
}

struct PluginEntry {
    descriptor: PluginDescriptor,
    backend: PluginBackend,
    enabled: bool,
    state: PluginRuntimeState,
    active_capabilities: Vec<String>,
    error: Option<String>,
    ui_specs: BTreeMap<PluginSlot, Vec<UiNode>>,
    recent_logs: VecDeque<String>,
    generation: u64,
    pid: Option<u32>,
    stop_tx: Option<oneshot::Sender<()>>,
    outbound_tx: Option<mpsc::UnboundedSender<OutboundCmd>>,
    pending: PendingMap,
}

impl PluginEntry {
    fn new(descriptor: PluginDescriptor, enabled: bool) -> Self {
        let caps = descriptor.manifest.capabilities.clone();
        let state = if enabled {
            PluginRuntimeState::Stopped
        } else {
            PluginRuntimeState::Disabled
        };
        Self {
            descriptor,
            backend: PluginBackend::V1Sidecar,
            enabled,
            state,
            active_capabilities: caps,
            error: None,
            ui_specs: BTreeMap::new(),
            recent_logs: VecDeque::new(),
            generation: 0,
            pid: None,
            stop_tx: None,
            outbound_tx: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn new_v2_wasm(record: InstalledPackageRecord, enabled: bool) -> Self {
        let descriptor = PluginDescriptor {
            manifest: PluginManifest {
                id: record.id.clone(),
                name: record.name.clone(),
                version: record.version.clone(),
                description: record.description.clone(),
                api_version: record.api_version,
                capabilities: record.capabilities.clone(),
                ui_slots: record.ui_slots.clone(),
                auto_start: true,
                entrypoints: BTreeMap::new(),
                sha256: BTreeMap::new(),
            },
            source: PluginSource::UserDir,
            plugin_dir: record.package_dir.clone(),
            binary_path: None,
            sha256_verified: true,
        };
        let state = if enabled {
            PluginRuntimeState::Stopped
        } else {
            PluginRuntimeState::Disabled
        };
        let caps = record.capabilities.clone();
        let active_signature_status = record.signature_status;
        let active_key_id = record.key_id.clone();
        let permissions = record.permissions.clone();
        let ui_mode = record.ui_mode;
        Self {
            descriptor,
            backend: PluginBackend::V2Wasm {
                record,
                active_signature_status,
                active_key_id,
                permissions,
                ui_mode,
                running: None,
                prev_joins: Vec::new(),
            },
            enabled,
            state,
            active_capabilities: caps,
            error: None,
            ui_specs: BTreeMap::new(),
            recent_logs: VecDeque::new(),
            generation: 0,
            pid: None,
            stop_tx: None,
            outbound_tx: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn is_v2_wasm(&self) -> bool {
        matches!(self.backend, PluginBackend::V2Wasm { .. })
    }

    fn push_log_lines(&mut self, lines: Vec<String>) {
        for line in lines {
            if self.recent_logs.len() >= MAX_RECENT_LOGS {
                self.recent_logs.pop_front();
            }
            self.recent_logs.push_back(line);
        }
    }

    fn snapshot(&self) -> PluginStatusSnapshot {
        let (kind, api_version, ui_mode, permissions, signature_status, key_id) = match &self.backend
        {
            PluginBackend::V1Sidecar => {
                let ui_mode = if self.descriptor.manifest.ui_slots.is_empty() {
                    PluginUiMode::None
                } else {
                    PluginUiMode::Declarative
                };
                (
                    PluginKind::Sidecar,
                    self.descriptor.manifest.api_version,
                    ui_mode,
                    Vec::new(),
                    None,
                    None,
                )
            }
            PluginBackend::V2Wasm {
                record,
                active_signature_status,
                active_key_id,
                permissions,
                ui_mode,
                ..
            } => (
                PluginKind::Wasm,
                record.api_version,
                *ui_mode,
                permissions.clone(),
                Some(*active_signature_status),
                active_key_id.clone(),
            ),
        };
        PluginStatusSnapshot {
            id: self.descriptor.manifest.id.clone(),
            name: self.descriptor.manifest.name.clone(),
            version: self.descriptor.manifest.version.clone(),
            source: self.descriptor.source,
            plugin_dir: self.descriptor.plugin_dir.clone(),
            binary_path: self.descriptor.binary_path.clone(),
            sha256_verified: self.descriptor.sha256_verified,
            enabled: self.enabled,
            state: self.state.clone(),
            capabilities: self.active_capabilities.clone(),
            ui_slots: self.descriptor.manifest.ui_slots.clone(),
            error: self.error.clone(),
            ui_specs: self.ui_specs.clone(),
            kind,
            api_version,
            ui_mode,
            permissions,
            signature_status,
            key_id,
            recent_logs: self.recent_logs.iter().cloned().collect(),
        }
    }
}

struct HostState {
    plugins: BTreeMap<String, PluginEntry>,
    disabled_ids: BTreeSet<String>,
    events: VecDeque<HostEvent>,
    easytier_cached: EasyTierPluginStatus,
    screenshare_cached: ScreenshareStatus,
}

#[derive(Default)]
struct MediaPlaneState {
    latest_shm: HashMap<(String, String), ShmFramePayload>,
    shm_readers: HashMap<(String, String), ShmRingReader>,
    video_sink: Option<mpsc::Sender<(String, MediaVideoFrame)>>,
    audio_sink: Option<mpsc::Sender<(String, MediaAudioFrame)>>,
    counts: HashMap<String, PluginMediaCounters>,
}

impl MediaPlaneState {
    fn clear_plugin(&mut self, plugin_id: &str) {
        self.latest_shm.retain(|(pid, _), _| pid != plugin_id);
        self.shm_readers.retain(|(pid, _), _| pid != plugin_id);
    }

    fn clear_all(&mut self) {
        self.latest_shm.clear();
        self.shm_readers.clear();
    }
}

impl HostState {
    fn push_event(&mut self, ev: HostEvent) {
        if self.events.len() >= MAX_HOST_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(ev);
    }

    fn push_shm_ready_coalesced(&mut self, plugin_id: String, frame: ShmFramePayload) {
        for ev in self.events.iter_mut().rev() {
            if let HostEvent::ShmFrameReady {
                plugin_id: pid,
                frame: existing,
            } = ev
            {
                if *pid == plugin_id && existing.canvas_id == frame.canvas_id {
                    *existing = frame;
                    return;
                }
            }
        }
        self.push_event(HostEvent::ShmFrameReady { plugin_id, frame });
    }

    fn emit_cleared_slots(&mut self, plugin_id: &str, slots: Vec<PluginSlot>) {
        for slot in slots {
            self.push_event(HostEvent::UiUpdated {
                plugin_id: plugin_id.to_string(),
                slot,
            });
        }
    }

    fn active_capabilities(&self) -> Vec<String> {
        let mut caps = BTreeSet::new();
        caps.insert(CAP_VOICE_OPUS.to_string());
        for entry in self.plugins.values() {
            if matches!(
                entry.state,
                PluginRuntimeState::Running | PluginRuntimeState::BuiltinActive
            ) {
                for cap in &entry.active_capabilities {
                    caps.insert(cap.clone());
                }
            }
        }
        caps.into_iter().collect()
    }

    fn emit_capabilities_changed(&mut self) {
        let caps = self.active_capabilities();
        self.push_event(HostEvent::CapabilitiesChanged { capabilities: caps });
    }
}

struct BuiltinEasyTier {
    binary_path: PathBuf,
    user_config: EasyTierUserConfig,
    game_lan: SidecarManager,
    game_lan_network: Option<String>,
    game_lan_ipv4: Option<String>,
}

impl BuiltinEasyTier {
    fn new() -> Self {
        let user_config = load_easytier_config();
        let bin = resolve_easytier_binary_with_override(Some(&user_config.custom_binary_path), &[]);
        Self {
            game_lan: SidecarManager::new(&bin),
            binary_path: bin,
            user_config,
            game_lan_network: None,
            game_lan_ipv4: None,
        }
    }

    fn refresh_binary(&mut self) {
        self.binary_path =
            resolve_easytier_binary_with_override(Some(&self.user_config.custom_binary_path), &[]);
        self.game_lan.set_binary_path(&self.binary_path);
    }

    fn status(&mut self) -> EasyTierPluginStatus {
        let lan_running = self.game_lan.is_running();
        if !lan_running {
            self.game_lan_network = None;
            self.game_lan_ipv4 = None;
        }
        EasyTierPluginStatus {
            backend: "builtin".to_string(),
            easytier_path: self.binary_path.display().to_string(),
            easytier_available: self.binary_path.exists(),
            voice: EasyTierSessionStatus::default(),
            game_lan: EasyTierSessionStatus {
                running: lan_running,
                pid: if lan_running {
                    self.game_lan.pid()
                } else {
                    None
                },
                active_network: self.game_lan_network.clone(),
                virtual_ipv4: self.game_lan_ipv4.clone(),
                enable_tun: true,
                recent_logs: self.game_lan.recent_logs(),
            },
        }
    }

    fn start_voice(&mut self, _cfg: MeshLaunchConfig) -> Result<EasyTierPluginStatus, String> {
        // Voice P2P attaches to the single Game LAN easytier-core instance; never spawn a second process.
        Ok(self.status())
    }

    fn stop_voice(&mut self) -> EasyTierPluginStatus {
        self.status()
    }

    fn start_game_lan(&mut self, cfg: MeshLaunchConfig) -> Result<EasyTierPluginStatus, String> {
        self.refresh_binary();
        self.game_lan
            .start(&cfg)
            .map_err(|e| format!("failed to start builtin EasyTier Game LAN sidecar: {e}"))?;
        self.game_lan_network = Some(cfg.network_name);
        self.game_lan_ipv4 = Some(cfg.virtual_ipv4);
        Ok(self.status())
    }

    fn stop_game_lan(&mut self) -> EasyTierPluginStatus {
        self.game_lan.stop();
        self.game_lan_network = None;
        self.game_lan_ipv4 = None;
        self.status()
    }

    fn stop_all(&mut self) -> EasyTierPluginStatus {
        self.game_lan.stop();
        self.game_lan_network = None;
        self.game_lan_ipv4 = None;
        self.status()
    }
}

#[derive(Clone)]
struct V2SecurityState {
    package_manager: Option<PluginPackageManager>,
    trust_store: TrustStore,
    index_revoked: BTreeSet<String>,
    dev_mode: bool,
    wasm_limits: WasmHostLimits,
}

impl Default for V2SecurityState {
    fn default() -> Self {
        Self {
            package_manager: None,
            trust_store: TrustStore::default(),
            index_revoked: BTreeSet::new(),
            dev_mode: false,
            wasm_limits: WasmHostLimits::default(),
        }
    }
}

struct RuntimeCore {
    state: Mutex<HostState>,
    builtin_easytier: Mutex<BuiltinEasyTier>,
    v2_security: Mutex<V2SecurityState>,
    media_plane: Mutex<MediaPlaneState>,
    next_req_id: AtomicU32,
}

impl RuntimeCore {
    fn stop_all_internal(&self) {
        let mut stops = Vec::new();
        let mut wasm_joins: Vec<JoinHandle<()>> = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let mut cleared_events: Vec<(String, Vec<PluginSlot>)> = Vec::new();
            for (id, entry) in st.plugins.iter_mut() {
                entry.generation = entry.generation.wrapping_add(1);
                if let Some(tx) = entry.stop_tx.take() {
                    stops.push(tx);
                }
                entry.outbound_tx = None;
                entry.pid = None;
                if !entry.ui_specs.is_empty() {
                    cleared_events.push((id.clone(), entry.ui_specs.keys().copied().collect()));
                    entry.ui_specs.clear();
                }
                if let Ok(mut pending) = entry.pending.lock() {
                    pending.clear();
                }
                if let PluginBackend::V2Wasm {
                    running,
                    prev_joins,
                    ..
                } = &mut entry.backend
                {
                    if let Some(h) = running.take() {
                        if let Some(j) = h.signal_stop() {
                            wasm_joins.push(j);
                        }
                    }
                    wasm_joins.extend(prev_joins.drain(..));
                }
                entry.state = if entry.enabled {
                    PluginRuntimeState::Stopped
                } else {
                    PluginRuntimeState::Disabled
                };
            }
            for (pid, slots) in cleared_events {
                st.emit_cleared_slots(&pid, slots);
            }
            st.easytier_cached = EasyTierPluginStatus::unavailable();
            st.screenshare_cached = ScreenshareStatus::idle();
            st.emit_capabilities_changed();
        }
        if let Ok(mut mp) = self.media_plane.lock() {
            mp.clear_all();
        }
        for tx in stops {
            let _ = tx.send(());
        }
        for j in wasm_joins {
            let _ = j.join();
        }
        if let Ok(mut bt) = self.builtin_easytier.lock() {
            bt.stop_all();
        }
    }

    fn activate_builtin_easytier(&self) {
        let status = {
            let mut bt = self.builtin_easytier.lock().unwrap();
            bt.status()
        };
        let specs = build_easytier_ui_specs(&status);
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.plugins.get_mut(EASYTIER_PLUGIN_ID) {
            entry.generation = entry.generation.wrapping_add(1);
            entry.state = PluginRuntimeState::BuiltinActive;
            entry.error = None;
            entry.pid = None;
            entry.ui_specs = specs.clone();
            st.easytier_cached = status;
            for slot in specs.keys().copied() {
                st.push_event(HostEvent::UiUpdated {
                    plugin_id: EASYTIER_PLUGIN_ID.to_string(),
                    slot,
                });
            }
            st.emit_capabilities_changed();
        }
    }

    fn start_wasm_plugin(self: &Arc<Self>, id: &str) {
        let queue_size = {
            let sec = self.v2_security.lock().unwrap();
            sec.wasm_limits.queue_size.max(1)
        };
        let (cmd_tx, cmd_rx) = std_mpsc::sync_channel::<WasmWorkerCmd>(queue_size);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop_handle: Arc<Mutex<Option<WasmStopHandle>>> = Arc::new(Mutex::new(None));

        let (generation, record, prev_joins) = {
            let mut st = self.state.lock().unwrap();
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            if !entry.enabled {
                return;
            }
            let PluginBackend::V2Wasm {
                record,
                running,
                prev_joins,
                ..
            } = &mut entry.backend
            else {
                return;
            };

            let mut joins_to_wait = std::mem::take(prev_joins);
            if let Some(old) = running.take() {
                if let Some(j) = old.signal_stop() {
                    joins_to_wait.push(j);
                }
            }

            entry.generation = entry.generation.wrapping_add(1);
            let cleared_slots: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
            entry.ui_specs.clear();
            entry.error = None;
            entry.pid = None;
            entry.state = PluginRuntimeState::Starting;
            let gen = entry.generation;
            let rec = record.clone();

            *running = Some(WasmRunningHandle {
                cmd_tx,
                cancelled: Arc::clone(&cancelled),
                stop_handle: Arc::clone(&stop_handle),
                join: None,
            });
            st.emit_cleared_slots(id, cleared_slots);
            (gen, rec, joins_to_wait)
        };

        let core = Arc::clone(self);
        let plugin_id = id.to_string();
        let thread_name = format!("rh-wasm-{plugin_id}");
        let spawn_res = thread::Builder::new().name(thread_name).spawn(move || {
            run_wasm_plugin_worker(
                core,
                plugin_id,
                record,
                generation,
                cmd_rx,
                cancelled,
                stop_handle,
                prev_joins,
            );
        });

        match spawn_res {
            Ok(join_handle) => {
                let mut st = self.state.lock().unwrap();
                if let Some(entry) = st.plugins.get_mut(id) {
                    if entry.generation == generation {
                        if let PluginBackend::V2Wasm {
                            running: Some(h), ..
                        } = &mut entry.backend
                        {
                            h.join = Some(join_handle);
                            return;
                        }
                    }
                    // Generation was already superseded before we stored JoinHandle:
                    // stash join handle so unload/stop_all can wait cleanly.
                    if let PluginBackend::V2Wasm { prev_joins, .. } = &mut entry.backend {
                        prev_joins.push(join_handle);
                    }
                }
            }
            Err(e) => {
                mark_crashed_if_current(
                    self,
                    id,
                    generation,
                    format!("failed to spawn wasm worker thread: {e}"),
                );
            }
        }
    }

    fn start_plugin_by_id(self: &Arc<Self>, id: &str) {
        let (is_v2_wasm, binary_path, source, is_easytier, enabled) = {
            let st = self.state.lock().unwrap();
            let Some(entry) = st.plugins.get(id) else {
                return;
            };
            (
                entry.is_v2_wasm(),
                entry.descriptor.binary_path.clone(),
                entry.descriptor.source,
                entry.descriptor.manifest.id == EASYTIER_PLUGIN_ID,
                entry.enabled,
            )
        };
        if !enabled {
            return;
        }
        if is_v2_wasm {
            self.start_wasm_plugin(id);
            return;
        }
        if source == PluginSource::BuiltinFallback && is_easytier {
            self.activate_builtin_easytier();
            return;
        }
        let Some(binary_path) = binary_path else {
            if is_easytier {
                self.activate_builtin_easytier();
            } else {
                let mut st = self.state.lock().unwrap();
                if let Some(entry) = st.plugins.get_mut(id) {
                    let msg = "plugin binary missing or failed SHA-256 verification".to_string();
                    entry.state = PluginRuntimeState::Crashed(msg.clone());
                    entry.error = Some(msg.clone());
                    st.push_event(HostEvent::PluginCrashed {
                        plugin_id: id.to_string(),
                        error: msg,
                    });
                }
            }
            return;
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            let mut st = self.state.lock().unwrap();
            if let Some(entry) = st.plugins.get_mut(id) {
                let msg = "no active Tokio runtime to spawn external plugin".to_string();
                entry.state = PluginRuntimeState::Crashed(msg.clone());
                entry.error = Some(msg);
            }
            return;
        };

        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let (generation, pending, old_stop) = {
            let mut st = self.state.lock().unwrap();
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            entry.generation = entry.generation.wrapping_add(1);
            let old_stop = entry.stop_tx.take();
            entry.stop_tx = Some(stop_tx);
            entry.outbound_tx = Some(outbound_tx);
            entry.ui_specs.clear();
            entry.error = None;
            entry.pid = None;
            entry.state = PluginRuntimeState::Starting;
            let pending = Arc::clone(&entry.pending);
            (entry.generation, pending, old_stop)
        };
        if let Some(tx) = old_stop {
            let _ = tx.send(());
        }

        let core = Arc::clone(self);
        let plugin_id = id.to_string();
        handle.spawn(async move {
            run_external_plugin(
                core,
                plugin_id,
                binary_path,
                generation,
                outbound_rx,
                stop_rx,
                pending,
            )
            .await;
        });
    }
}

struct HostHandle {
    core: Arc<RuntimeCore>,
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.core.stop_all_internal();
    }
}

/// Cheaply cloneable supervisor for RushHush desktop plugins.
/// When the last `PluginHost` clone is dropped, all plugins and sidecars are stopped cleanly.
#[derive(Clone)]
pub struct PluginHost {
    handle: Arc<HostHandle>,
}

impl PluginHost {
    /// Creates a host using `discover_plugins()` (V1 sidecar / builtin fallback).
    pub fn new(disabled_plugins: Vec<String>) -> Self {
        Self::with_descriptors(discover_plugins(), disabled_plugins)
    }

    /// Creates a host using `discover_plugins()` plus installed V2 `.rhplugin` Wasm packages.
    pub fn new_with_v2(
        disabled_plugins: Vec<String>,
        package_manager: PluginPackageManager,
        trust_store: TrustStore,
        dev_mode: bool,
    ) -> Self {
        Self::with_descriptors_and_v2(
            discover_plugins(),
            disabled_plugins,
            package_manager,
            trust_store,
            dev_mode,
            WasmHostLimits::default(),
        )
    }

    /// Creates a host with explicit V1 descriptors (used in tests and custom embeds).
    pub fn with_descriptors(
        descriptors: Vec<PluginDescriptor>,
        disabled_plugins: Vec<String>,
    ) -> Self {
        let disabled: BTreeSet<String> = disabled_plugins.into_iter().collect();
        let mut plugins = BTreeMap::new();
        for desc in descriptors {
            let enabled = !disabled.contains(&desc.manifest.id);
            let id = desc.manifest.id.clone();
            plugins.insert(id, PluginEntry::new(desc, enabled));
        }
        let core = Arc::new(RuntimeCore {
            state: Mutex::new(HostState {
                plugins,
                disabled_ids: disabled,
                events: VecDeque::with_capacity(MAX_HOST_EVENTS),
                easytier_cached: EasyTierPluginStatus::unavailable(),
                screenshare_cached: ScreenshareStatus::idle(),
            }),
            builtin_easytier: Mutex::new(BuiltinEasyTier::new()),
            v2_security: Mutex::new(V2SecurityState::default()),
            media_plane: Mutex::new(MediaPlaneState::default()),
            next_req_id: AtomicU32::new(1),
        });
        Self {
            handle: Arc::new(HostHandle { core }),
        }
    }

    /// Creates a host combining explicit V1 descriptors and a V2 `.rhplugin` package manager.
    pub fn with_descriptors_and_v2(
        descriptors: Vec<PluginDescriptor>,
        disabled_plugins: Vec<String>,
        package_manager: PluginPackageManager,
        trust_store: TrustStore,
        dev_mode: bool,
        wasm_limits: WasmHostLimits,
    ) -> Self {
        let host = Self::with_descriptors(descriptors, disabled_plugins);
        {
            let mut sec = host.core().v2_security.lock().unwrap();
            sec.package_manager = Some(package_manager);
            sec.trust_store = trust_store;
            sec.dev_mode = dev_mode;
            sec.wasm_limits = wasm_limits;
        }
        host.sync_installed_wasm_plugins();
        host
    }

    fn core(&self) -> &Arc<RuntimeCore> {
        &self.handle.core
    }

    /// Updates V2 trust store, index revocation set, and developer mode at runtime.
    /// Any currently running Wasm plugin whose signing key was revoked or is no longer
    /// permitted (e.g. developer mode turned off for an unsigned/untrusted package) is
    /// immediately stopped and marked `Crashed`.
    pub fn set_v2_security_context(
        &self,
        trust_store: TrustStore,
        index_revoked: BTreeSet<String>,
        dev_mode: bool,
    ) {
        {
            let mut sec = self.core().v2_security.lock().unwrap();
            sec.trust_store = trust_store.clone();
            sec.index_revoked = index_revoked.clone();
            sec.dev_mode = dev_mode;
        }

        let mut st = self.core().state.lock().unwrap();
        let mut to_invalidate: Vec<(String, String)> = Vec::new();
        for (id, entry) in st.plugins.iter_mut() {
            if !matches!(
                entry.state,
                PluginRuntimeState::Running | PluginRuntimeState::Starting
            ) {
                continue;
            }
            let PluginBackend::V2Wasm {
                record,
                active_signature_status,
                active_key_id,
                ..
            } = &mut entry.backend
            else {
                continue;
            };
            let ks = trust_store
                .effective_keyset_for_installed(record.server_url.as_deref(), &index_revoked);
            if let Some(kid) = active_key_id.as_deref() {
                if ks.revoked_keys.contains(kid) {
                    to_invalidate.push((
                        id.clone(),
                        format!("PLUGIN_SIGNATURE_KEY_REVOKED: signing key {kid} was revoked"),
                    ));
                    continue;
                }
                let still_trusted = ks.trusted_keys.contains_key(kid);
                if !still_trusted {
                    if *active_signature_status == SignatureStatus::Verified {
                        *active_signature_status = SignatureStatus::Untrusted;
                    }
                    if !dev_mode {
                        to_invalidate.push((
                            id.clone(),
                            format!(
                                "PLUGIN_SIGNATURE_UNTRUSTED_KEY: signing key {kid} is no longer trusted"
                            ),
                        ));
                        continue;
                    }
                }
            }
            if !dev_mode && *active_signature_status != SignatureStatus::Verified {
                to_invalidate.push((
                    id.clone(),
                    "developer mode disabled: unsigned or untrusted Wasm plugin stopped"
                        .to_string(),
                ));
            }
        }

        let had_invalidations = !to_invalidate.is_empty();
        for (id, reason) in to_invalidate {
            if let Some(entry) = st.plugins.get_mut(&id) {
                entry.generation = entry.generation.wrapping_add(1);
                if let PluginBackend::V2Wasm {
                    running,
                    prev_joins,
                    ..
                } = &mut entry.backend
                {
                    if let Some(h) = running.take() {
                        if let Some(j) = h.signal_stop() {
                            prev_joins.push(j);
                        }
                    }
                }
                let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
                entry.ui_specs.clear();
                entry.error = Some(reason.clone());
                entry.state = PluginRuntimeState::Crashed(reason.clone());
                st.emit_cleared_slots(&id, cleared);
                st.push_event(HostEvent::PluginCrashed {
                    plugin_id: id,
                    error: reason,
                });
            }
        }
        if had_invalidations {
            st.emit_capabilities_changed();
        }
    }

    /// Scans the configured `PluginPackageManager` for installed desktop `kind: "wasm"`
    /// packages and synchronizes them into the live host without restarting.
    pub fn sync_installed_wasm_plugins(&self) {
        let pkg_mgr = {
            let sec = self.core().v2_security.lock().unwrap();
            sec.package_manager.clone()
        };
        let Some(pkg_mgr) = pkg_mgr else {
            return;
        };

        let installed: BTreeMap<String, InstalledPackageRecord> = pkg_mgr
            .list_installed()
            .into_iter()
            .filter(|r| {
                r.kind == PluginKind::Wasm && r.platforms.contains(&PluginPlatform::Desktop)
            })
            .map(|r| (r.id.clone(), r))
            .collect();

        let mut to_restart: Vec<String> = Vec::new();
        {
            let mut st = self.core().state.lock().unwrap();
            let mut changed = false;

            // Remove V2 Wasm entries that were uninstalled from disk.
            // Signal epoch-interrupt + channel close without blocking the caller (may be UI thread).
            let stale_ids: Vec<String> = st
                .plugins
                .iter()
                .filter(|(id, e)| e.is_v2_wasm() && !installed.contains_key(*id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale_ids {
                if let Some(mut entry) = st.plugins.remove(&id) {
                    changed = true;
                    let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
                    entry.ui_specs.clear();
                    if let PluginBackend::V2Wasm {
                        running,
                        prev_joins,
                        ..
                    } = &mut entry.backend
                    {
                        if let Some(h) = running.take() {
                            let _ = h.signal_stop();
                        }
                        prev_joins.clear();
                    }
                    st.emit_cleared_slots(&id, cleared);
                }
            }

            // Insert newly installed Wasm packages or hot-update upgraded versions.
            for (id, rec) in installed {
                if let Some(existing) = st.plugins.get_mut(&id) {
                    if !existing.is_v2_wasm() {
                        continue;
                    }
                    let version_changed = match &existing.backend {
                        PluginBackend::V2Wasm { record, .. } => {
                            record.version != rec.version
                                || record.package_dir != rec.package_dir
                                || record.package_sha256 != rec.package_sha256
                        }
                        PluginBackend::V1Sidecar => false,
                    };
                    if version_changed {
                        let was_running = matches!(
                            existing.state,
                            PluginRuntimeState::Running | PluginRuntimeState::Starting
                        );
                        let enabled = existing.enabled;
                        let mut carries_joins = Vec::new();
                        if let PluginBackend::V2Wasm {
                            running,
                            prev_joins,
                            ..
                        } = &mut existing.backend
                        {
                            if let Some(h) = running.take() {
                                if let Some(j) = h.signal_stop() {
                                    carries_joins.push(j);
                                }
                            }
                            carries_joins.extend(prev_joins.drain(..));
                        }
                        let cleared: Vec<PluginSlot> = existing.ui_specs.keys().copied().collect();
                        let mut updated = PluginEntry::new_v2_wasm(rec, enabled);
                        updated.generation = existing.generation.wrapping_add(1);
                        if let PluginBackend::V2Wasm { prev_joins, .. } = &mut updated.backend {
                            *prev_joins = carries_joins;
                        }
                        *existing = updated;
                        st.emit_cleared_slots(&id, cleared);
                        changed = true;
                        if was_running && enabled {
                            to_restart.push(id);
                        }
                    }
                } else {
                    let enabled = !st.disabled_ids.contains(&id);
                    st.plugins.insert(id, PluginEntry::new_v2_wasm(rec, enabled));
                    changed = true;
                }
            }

            if changed {
                st.emit_capabilities_changed();
            }
        }

        for id in to_restart {
            self.core().start_plugin_by_id(&id);
        }
    }

    /// Hot-loads (or upgrades) an installed V2 `.rhplugin` Wasm plugin into the live host
    /// without restarting the application. When `start_if_enabled` is true and the plugin is
    /// enabled, immediately starts its sandboxed worker thread (which re-verifies the package
    /// on disk before execution).
    pub fn load_wasm_plugin(
        &self,
        plugin_id: &str,
        start_if_enabled: bool,
    ) -> Result<PluginStatusSnapshot, String> {
        let pkg_mgr = {
            let sec = self.core().v2_security.lock().unwrap();
            sec.package_manager.clone()
        }
        .ok_or_else(|| "V2 package manager is not configured on PluginHost".to_string())?;

        let rec = pkg_mgr
            .get_installed(plugin_id)
            .ok_or_else(|| format!("installed plugin '{plugin_id}' not found"))?;
        if rec.kind != PluginKind::Wasm {
            return Err(format!(
                "plugin '{plugin_id}' has kind '{}', expected 'wasm'",
                rec.kind.as_str()
            ));
        }
        if !rec.platforms.contains(&PluginPlatform::Desktop) {
            return Err(format!(
                "plugin '{plugin_id}' does not target platform 'desktop'"
            ));
        }

        let should_start = {
            let mut st = self.core().state.lock().unwrap();
            if let Some(existing) = st.plugins.get(plugin_id) {
                if !existing.is_v2_wasm() {
                    return Err(format!(
                        "plugin '{plugin_id}' is managed by the V1 sidecar host"
                    ));
                }
            }
            let enabled = !st.disabled_ids.contains(plugin_id);
            let mut carries_joins = Vec::new();
            let mut next_gen = 1u64;
            let mut cleared = Vec::new();
            if let Some(mut old) = st.plugins.remove(plugin_id) {
                next_gen = old.generation.wrapping_add(1);
                cleared = old.ui_specs.keys().copied().collect();
                if let PluginBackend::V2Wasm {
                    running,
                    prev_joins,
                    ..
                } = &mut old.backend
                {
                    if let Some(h) = running.take() {
                        if let Some(j) = h.signal_stop() {
                            carries_joins.push(j);
                        }
                    }
                    carries_joins.extend(prev_joins.drain(..));
                }
            }
            let mut entry = PluginEntry::new_v2_wasm(rec, enabled);
            entry.generation = next_gen;
            if let PluginBackend::V2Wasm { prev_joins, .. } = &mut entry.backend {
                *prev_joins = carries_joins;
            }
            st.plugins.insert(plugin_id.to_string(), entry);
            st.emit_cleared_slots(plugin_id, cleared);
            st.emit_capabilities_changed();
            start_if_enabled && enabled
        };

        if should_start {
            self.core().start_plugin_by_id(plugin_id);
        }

        self.plugin_snapshot(plugin_id)
            .ok_or_else(|| format!("plugin '{plugin_id}' disappeared after load"))
    }

    /// Hot-unloads a V2 Wasm plugin: interrupts & stops its sandbox worker, clears all
    /// `UiSpec` slots, removes it from the runtime registry, and waits for the worker thread
    /// to exit so all memory and file handles are released before uninstalling files on disk.
    pub fn unload_plugin(&self, plugin_id: &str) -> bool {
        let mut joins: Vec<JoinHandle<()>> = Vec::new();
        let removed = {
            let mut st = self.core().state.lock().unwrap();
            let is_wasm = st
                .plugins
                .get(plugin_id)
                .map(PluginEntry::is_v2_wasm)
                .unwrap_or(false);
            if !is_wasm {
                return false;
            }
            if let Some(mut entry) = st.plugins.remove(plugin_id) {
                let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
                entry.ui_specs.clear();
                if let PluginBackend::V2Wasm {
                    running,
                    prev_joins,
                    ..
                } = &mut entry.backend
                {
                    if let Some(h) = running.take() {
                        if let Some(j) = h.signal_stop() {
                            joins.push(j);
                        }
                    }
                    joins.extend(prev_joins.drain(..));
                }
                st.emit_cleared_slots(plugin_id, cleared);
                st.emit_capabilities_changed();
                true
            } else {
                false
            }
        };
        for j in joins {
            let _ = j.join();
        }
        removed
    }

    /// Starts all enabled plugins (V1 plugins with `auto_start == true`, plus all enabled
    /// installed V2 Wasm plugins).
    pub fn start_enabled_plugins(&self) {
        let to_start: Vec<String> = {
            let st = self.core().state.lock().unwrap();
            st.plugins
                .values()
                .filter(|e| e.enabled && (e.is_v2_wasm() || e.descriptor.manifest.auto_start))
                .map(|e| e.descriptor.manifest.id.clone())
                .collect()
        };
        for id in to_start {
            self.core().start_plugin_by_id(&id);
        }
    }

    pub fn enable_plugin(&self, id: &str) {
        let found = {
            let mut st = self.core().state.lock().unwrap();
            st.disabled_ids.remove(id);
            if let Some(entry) = st.plugins.get_mut(id) {
                entry.enabled = true;
                entry.error = None;
                if entry.state == PluginRuntimeState::Disabled {
                    entry.state = PluginRuntimeState::Stopped;
                }
                true
            } else {
                false
            }
        };
        if found {
            self.core().start_plugin_by_id(id);
        } else {
            let _ = self.load_wasm_plugin(id, true);
        }
    }

    pub fn disable_plugin(&self, id: &str) {
        let stop_tx = {
            let mut st = self.core().state.lock().unwrap();
            st.disabled_ids.insert(id.to_string());
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            entry.enabled = false;
            entry.generation = entry.generation.wrapping_add(1);
            entry.outbound_tx = None;
            entry.pid = None;
            let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
            entry.ui_specs.clear();
            entry.error = None;
            entry.state = PluginRuntimeState::Disabled;
            if let Ok(mut pending) = entry.pending.lock() {
                pending.clear();
            }
            if let PluginBackend::V2Wasm {
                running,
                prev_joins,
                ..
            } = &mut entry.backend
            {
                if let Some(h) = running.take() {
                    if let Some(j) = h.signal_stop() {
                        prev_joins.push(j);
                    }
                }
            }
            let tx = entry.stop_tx.take();
            if id == EASYTIER_PLUGIN_ID {
                st.easytier_cached = EasyTierPluginStatus::unavailable();
            }
            if id == SCREENSHARE_PLUGIN_ID {
                st.screenshare_cached = ScreenshareStatus::idle();
            }
            st.emit_cleared_slots(id, cleared);
            st.emit_capabilities_changed();
            tx
        };
        if let Ok(mut mp) = self.core().media_plane.lock() {
            mp.clear_plugin(id);
        }
        if let Some(tx) = stop_tx {
            let _ = tx.send(());
        }
        if id == EASYTIER_PLUGIN_ID {
            if let Ok(mut bt) = self.core().builtin_easytier.lock() {
                bt.stop_all();
            }
        }
    }

    pub fn reload_plugin(&self, id: &str) {
        let (stop_tx, should_start) = {
            let mut st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            entry.generation = entry.generation.wrapping_add(1);
            entry.outbound_tx = None;
            entry.pid = None;
            let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
            entry.ui_specs.clear();
            entry.error = None;
            if let Ok(mut pending) = entry.pending.lock() {
                pending.clear();
            }
            if let PluginBackend::V2Wasm {
                running,
                prev_joins,
                ..
            } = &mut entry.backend
            {
                if let Some(h) = running.take() {
                    if let Some(j) = h.signal_stop() {
                        prev_joins.push(j);
                    }
                }
            }
            let tx = entry.stop_tx.take();
            let enabled = entry.enabled;
            entry.state = if enabled {
                PluginRuntimeState::Stopped
            } else {
                PluginRuntimeState::Disabled
            };
            st.emit_cleared_slots(id, cleared);
            st.emit_capabilities_changed();
            (tx, enabled)
        };
        if let Ok(mut mp) = self.core().media_plane.lock() {
            mp.clear_plugin(id);
        }
        if let Some(tx) = stop_tx {
            let _ = tx.send(());
        }
        if id == EASYTIER_PLUGIN_ID {
            if let Ok(mut bt) = self.core().builtin_easytier.lock() {
                bt.stop_all();
            }
        }
        if should_start {
            self.core().start_plugin_by_id(id);
        }
    }

    /// Restarts a plugin (re-verifying from disk for V2 Wasm plugins).
    pub fn restart_plugin(&self, id: &str) {
        self.reload_plugin(id);
    }

    pub fn stop_all(&self) {
        self.core().stop_all_internal();
    }

    pub fn snapshots(&self) -> Vec<PluginStatusSnapshot> {
        let st = self.core().state.lock().unwrap();
        st.plugins.values().map(PluginEntry::snapshot).collect()
    }

    pub fn plugin_snapshot(&self, id: &str) -> Option<PluginStatusSnapshot> {
        let st = self.core().state.lock().unwrap();
        st.plugins.get(id).map(PluginEntry::snapshot)
    }

    /// Reads a persisted `storage.kv` key for a V2 Wasm plugin (for tooling/tests).
    pub fn wasm_kv_get(&self, plugin_id: &str, key: &str) -> Option<Vec<u8>> {
        let pkg_mgr = {
            let sec = self.core().v2_security.lock().unwrap();
            sec.package_manager.clone()
        }?;
        let path = plugin_kv_path(pkg_mgr.plugins_dir(), plugin_id);
        let store = PluginKvStore::open(path).ok()?;
        store.get(key).map(|b| b.to_vec())
    }

    /// Fans an event out to all running V2 Wasm plugins holding the required permission.
    /// Non-blocking: drops the event for any plugin whose bounded queue is full.
    pub fn dispatch_wasm_event(&self, kind: WasmEventKind, payload: serde_json::Value) {
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            return;
        };
        let req_perm = kind.required_permission();
        let targets: Vec<std_mpsc::SyncSender<WasmWorkerCmd>> = {
            let st = self.core().state.lock().unwrap();
            st.plugins
                .values()
                .filter_map(|e| {
                    if e.state != PluginRuntimeState::Running {
                        return None;
                    }
                    let PluginBackend::V2Wasm {
                        permissions,
                        running: Some(h),
                        ..
                    } = &e.backend
                    else {
                        return None;
                    };
                    if let Some(perm) = req_perm {
                        if !permissions.iter().any(|p| p == perm) {
                            return None;
                        }
                    }
                    Some(h.cmd_tx.clone())
                })
                .collect()
        };
        let code = kind.code();
        for tx in targets {
            let _ = tx.try_send(WasmWorkerCmd::Event {
                kind: code,
                payload: bytes.clone(),
            });
        }
    }

    pub fn ui_nodes_for_slot(&self, slot: PluginSlot) -> Vec<(String, Vec<UiNode>)> {
        let st = self.core().state.lock().unwrap();
        st.plugins
            .values()
            .filter_map(|e| {
                e.ui_specs
                    .get(&slot)
                    .map(|nodes| (e.descriptor.manifest.id.clone(), nodes.clone()))
            })
            .collect()
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.active_capabilities().iter().any(|c| c == cap)
    }

    pub fn active_capabilities(&self) -> Vec<String> {
        let st = self.core().state.lock().unwrap();
        st.active_capabilities()
    }

    pub fn plugin_pid(&self, id: &str) -> Option<u32> {
        let st = self.core().state.lock().unwrap();
        st.plugins.get(id).and_then(|e| e.pid)
    }

    pub fn drain_events(&self) -> Vec<HostEvent> {
        let mut st = self.core().state.lock().unwrap();
        st.events.drain(..).collect()
    }

    pub fn send_ui_action(
        &self,
        plugin_id: &str,
        slot: PluginSlot,
        control_id: &str,
        action: &str,
        value: serde_json::Value,
    ) {
        let (outbound, wasm_tx, is_builtin_easytier) = {
            let st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get(plugin_id) else {
                return;
            };
            let wasm_tx = match &entry.backend {
                PluginBackend::V2Wasm {
                    running: Some(h), ..
                } if entry.state == PluginRuntimeState::Running => Some(h.cmd_tx.clone()),
                _ => None,
            };
            (
                entry.outbound_tx.clone(),
                wasm_tx,
                plugin_id == EASYTIER_PLUGIN_ID
                    && entry.state == PluginRuntimeState::BuiltinActive,
            )
        };

        if let Some(tx) = wasm_tx {
            let payload = UiActionPayload {
                slot,
                control_id: control_id.to_string(),
                action: action.to_string(),
                value,
            };
            let _ = tx.try_send(WasmWorkerCmd::UiAction(payload));
            return;
        }

        if let Some(tx) = outbound {
            let payload = UiActionPayload {
                slot,
                control_id: control_id.to_string(),
                action: action.to_string(),
                value,
            };
            if let Ok(bytes) = encode_json(&payload) {
                let _ = tx.send(OutboundCmd::Frame {
                    kind: FrameKind::UiAction,
                    req_id: 0,
                    payload: bytes,
                });
            }
            return;
        }

        if is_builtin_easytier {
            let (host_action, new_status) = match control_id {
                "btn_open_game_lan" => (Some("open_game_lan"), None),
                "btn_open_config" => (Some("open_easytier_config"), None),
                "btn_start_game_lan" => (Some("start_game_lan"), None),
                "btn_stop_voice" => {
                    let s = self.core().builtin_easytier.lock().unwrap().stop_voice();
                    (Some("stop_voice"), Some(s))
                }
                "btn_stop_game_lan" => {
                    let s = self.core().builtin_easytier.lock().unwrap().stop_game_lan();
                    (Some("stop_game_lan"), Some(s))
                }
                "btn_refresh" => {
                    let s = self.core().builtin_easytier.lock().unwrap().status();
                    (Some("refresh_status"), Some(s))
                }
                _ => (None, None),
            };
            let mut st = self.core().state.lock().unwrap();
            if let Some(status) = new_status {
                self.apply_builtin_easytier_status_locked(&mut st, status);
            }
            if let Some(act) = host_action {
                st.push_event(HostEvent::HostAction {
                    plugin_id: plugin_id.to_string(),
                    action: act.to_string(),
                    value,
                });
            }
        }
    }

    pub fn send_event(&self, plugin_id: &str, event: &str, payload: serde_json::Value) {
        let (tx, wasm_tx) = {
            let st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get(plugin_id) else {
                return;
            };
            let wasm_tx = match &entry.backend {
                PluginBackend::V2Wasm {
                    running: Some(h), ..
                } if entry.state == PluginRuntimeState::Running => Some(h.cmd_tx.clone()),
                _ => None,
            };
            (entry.outbound_tx.clone(), wasm_tx)
        };
        if let Some(tx) = wasm_tx {
            let envelope = serde_json::json!({
                "type": event,
                "payload": payload,
            });
            if let Ok(bytes) = serde_json::to_vec(&envelope) {
                let _ = tx.try_send(WasmWorkerCmd::Event {
                    kind: EVENT_CUSTOM,
                    payload: bytes,
                });
            }
            return;
        }
        if let Some(tx) = tx {
            let msg = EventPayload {
                event: event.to_string(),
                payload,
            };
            if let Ok(bytes) = encode_json(&msg) {
                let _ = tx.send(OutboundCmd::Frame {
                    kind: FrameKind::Event,
                    req_id: 0,
                    payload: bytes,
                });
            }
        }
    }

    /// Registers a non-blocking bounded sink for incoming `FrameKind::MediaVideo (8)` frames.
    pub fn set_media_video_sink(&self, sink: Option<mpsc::Sender<(String, MediaVideoFrame)>>) {
        if let Ok(mut mp) = self.core().media_plane.lock() {
            mp.video_sink = sink;
        }
    }

    /// Registers a non-blocking bounded sink for incoming `FrameKind::MediaAudio (7)` frames.
    pub fn set_media_audio_sink(&self, sink: Option<mpsc::Sender<(String, MediaAudioFrame)>>) {
        if let Ok(mut mp) = self.core().media_plane.lock() {
            mp.audio_sink = sink;
        }
    }

    /// Returns the latest `ShmFramePayload` metadata announced for `(plugin_id, canvas_id)`.
    pub fn latest_shm_frame(&self, plugin_id: &str, canvas_id: &str) -> Option<ShmFramePayload> {
        let mp = self.core().media_plane.lock().ok()?;
        mp.latest_shm
            .get(&(plugin_id.to_string(), canvas_id.to_string()))
            .cloned()
    }

    /// Reads an untorn RGBA8 frame snapshot directly from the OS shared-memory ring announced by
    /// `plugin_id` for `canvas_id` (read-only mapping + seqlock guard).
    pub fn read_shm_frame_rgba(
        &self,
        plugin_id: &str,
        canvas_id: &str,
    ) -> std::io::Result<Option<ShmRgbaSnapshot>> {
        let mut mp = self
            .core()
            .media_plane
            .lock()
            .map_err(|_| std::io::Error::other("media_plane lock poisoned"))?;
        let Some(frame) = mp
            .latest_shm
            .get(&(plugin_id.to_string(), canvas_id.to_string()))
            .cloned()
        else {
            return Ok(None);
        };
        let reader_key = (plugin_id.to_string(), frame.shm_name.clone());
        if !mp.shm_readers.contains_key(&reader_key) {
            // Evict stale mappings for the same plugin when it rotates shm_name.
            mp.shm_readers
                .retain(|(pid, name), _| pid != plugin_id || *name == frame.shm_name);
            let reader = ShmRingReader::open(&frame.shm_name)?;
            mp.shm_readers.insert(reader_key.clone(), reader);
        }
        let Some(reader) = mp.shm_readers.get(&reader_key) else {
            return Ok(None);
        };
        match reader.read_slot_rgba(frame.slot_id) {
            Ok(snap) => Ok(Some(snap)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => {
                // Drop cached reader on error so next frame can re-open cleanly if rotated.
                mp.shm_readers.remove(&reader_key);
                Err(e)
            }
        }
    }

    /// Returns V2 high-throughput frame counters for diagnostics and integration tests.
    pub fn media_frame_counts(&self, plugin_id: &str) -> PluginMediaCounters {
        self.core()
            .media_plane
            .lock()
            .ok()
            .and_then(|mp| mp.counts.get(plugin_id).copied())
            .unwrap_or_default()
    }

    /// Sends a generic `ControlReq` RPC to any running sidecar plugin.
    pub async fn call_plugin_rpc(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.send_control_req(plugin_id, method, params).await
    }

    /// Returns the latest cached status of `rushhush.screenshare` without blocking on IPC.
    pub fn screenshare_cached_status(&self) -> ScreenshareStatus {
        let st = self.core().state.lock().unwrap();
        st.screenshare_cached.clone()
    }

    pub async fn screenshare_list_sources(&self) -> Result<Vec<ScreenCaptureSource>, String> {
        let val = self
            .send_control_req(
                SCREENSHARE_PLUGIN_ID,
                "screenshare.list_sources",
                serde_json::Value::Null,
            )
            .await?;
        if let Some(arr) = val.get("sources") {
            serde_json::from_value(arr.clone())
                .map_err(|e| format!("invalid screenshare sources response: {e}"))
        } else {
            serde_json::from_value(val)
                .map_err(|e| format!("invalid screenshare sources response: {e}"))
        }
    }

    pub async fn screenshare_start(
        &self,
        params: ScreenshareStartParams,
    ) -> Result<ScreenshareStatus, String> {
        let raw = serde_json::to_value(&params).map_err(|e| e.to_string())?;
        let val = self
            .send_control_req(SCREENSHARE_PLUGIN_ID, "screenshare.start", raw)
            .await?;
        let status: ScreenshareStatus = serde_json::from_value(val)
            .map_err(|e| format!("invalid ScreenshareStatus response: {e}"))?;
        let mut st = self.core().state.lock().unwrap();
        st.screenshare_cached = status.clone();
        Ok(status)
    }

    pub async fn screenshare_stop(&self) -> Result<ScreenshareStatus, String> {
        let val = self
            .send_control_req(
                SCREENSHARE_PLUGIN_ID,
                "screenshare.stop",
                serde_json::Value::Null,
            )
            .await?;
        let status: ScreenshareStatus = serde_json::from_value(val)
            .map_err(|e| format!("invalid ScreenshareStatus response: {e}"))?;
        let mut st = self.core().state.lock().unwrap();
        st.screenshare_cached = status.clone();
        drop(st);
        if let Ok(mut mp) = self.core().media_plane.lock() {
            mp.clear_plugin(SCREENSHARE_PLUGIN_ID);
        }
        Ok(status)
    }

    pub async fn screenshare_status(&self) -> Result<ScreenshareStatus, String> {
        let val = self
            .send_control_req(
                SCREENSHARE_PLUGIN_ID,
                "screenshare.status",
                serde_json::Value::Null,
            )
            .await?;
        let status: ScreenshareStatus = serde_json::from_value(val)
            .map_err(|e| format!("invalid ScreenshareStatus response: {e}"))?;
        let mut st = self.core().state.lock().unwrap();
        st.screenshare_cached = status.clone();
        Ok(status)
    }

    /// Returns the latest EasyTier status without blocking on IPC.
    pub fn easytier_cached_status(&self) -> EasyTierPluginStatus {
        let is_builtin = {
            let st = self.core().state.lock().unwrap();
            matches!(
                st.plugins.get(EASYTIER_PLUGIN_ID).map(|e| &e.state),
                Some(PluginRuntimeState::BuiltinActive)
            )
        };
        if is_builtin {
            let status = self.core().builtin_easytier.lock().unwrap().status();
            let mut st = self.core().state.lock().unwrap();
            st.easytier_cached = status.clone();
            return status;
        }
        let st = self.core().state.lock().unwrap();
        st.easytier_cached.clone()
    }

    fn apply_builtin_easytier_status_locked(
        &self,
        st: &mut HostState,
        status: EasyTierPluginStatus,
    ) {
        let specs = build_easytier_ui_specs(&status);
        st.easytier_cached = status;
        if let Some(entry) = st.plugins.get_mut(EASYTIER_PLUGIN_ID) {
            entry.ui_specs = specs.clone();
            for slot in specs.keys().copied() {
                st.push_event(HostEvent::UiUpdated {
                    plugin_id: EASYTIER_PLUGIN_ID.to_string(),
                    slot,
                });
            }
        }
    }

    fn easytier_backend_mode(&self) -> EasyTierBackendMode {
        let st = self.core().state.lock().unwrap();
        match st.plugins.get(EASYTIER_PLUGIN_ID) {
            Some(entry)
                if entry.state == PluginRuntimeState::Running && entry.outbound_tx.is_some() =>
            {
                EasyTierBackendMode::External
            }
            Some(entry) if entry.state == PluginRuntimeState::BuiltinActive => {
                EasyTierBackendMode::Builtin
            }
            _ => EasyTierBackendMode::Unavailable,
        }
    }

    async fn send_control_req(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.send_control_req_with_timeout(plugin_id, method, params, RPC_TIMEOUT)
            .await
    }

    async fn send_control_req_with_timeout(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let (outbound_tx, pending) = {
            let st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get(plugin_id) else {
                return Err(format!("plugin '{plugin_id}' not found"));
            };
            if entry.state != PluginRuntimeState::Running {
                return Err(format!("plugin '{plugin_id}' is not running"));
            }
            let Some(tx) = entry.outbound_tx.clone() else {
                return Err(format!("plugin '{plugin_id}' IPC channel closed"));
            };
            (tx, Arc::clone(&entry.pending))
        };

        let req_id = self.core().next_req_id.fetch_add(1, Ordering::Relaxed);
        let req_payload = ControlReqPayload {
            method: method.to_string(),
            params,
        };
        let bytes = encode_json(&req_payload).map_err(|e| format!("encode RPC failed: {e}"))?;

        let (resp_tx, resp_rx) = oneshot::channel();
        pending.lock().unwrap().insert(req_id, resp_tx);
        if outbound_tx
            .send(OutboundCmd::Frame {
                kind: FrameKind::ControlReq,
                req_id,
                payload: bytes,
            })
            .is_err()
        {
            pending.lock().unwrap().remove(&req_id);
            return Err(format!("plugin '{plugin_id}' disconnected"));
        }

        let resp = match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => return Err(format!("plugin '{plugin_id}' dropped RPC response")),
            Err(_) => {
                pending.lock().unwrap().remove(&req_id);
                return Err(format!("RPC '{method}' timed out"));
            }
        };

        if resp.ok {
            Ok(resp.result.unwrap_or(serde_json::Value::Null))
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| format!("RPC '{method}' failed")))
        }
    }

    async fn call_easytier_status_rpc(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<EasyTierPluginStatus, String> {
        self.call_easytier_status_rpc_with_timeout(method, params, RPC_TIMEOUT)
            .await
    }

    async fn call_easytier_status_rpc_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<EasyTierPluginStatus, String> {
        let value = self
            .send_control_req_with_timeout(EASYTIER_PLUGIN_ID, method, params, timeout)
            .await?;
        let status: EasyTierPluginStatus = serde_json::from_value(value)
            .map_err(|e| format!("invalid EasyTierPluginStatus response: {e}"))?;
        let mut st = self.core().state.lock().unwrap();
        st.easytier_cached = status.clone();
        Ok(status)
    }

    pub async fn easytier_start_voice(
        &self,
        cfg: MeshLaunchConfig,
    ) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let params = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
                self.call_easytier_status_rpc("mesh.voice.start", params)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self
                    .core()
                    .builtin_easytier
                    .lock()
                    .unwrap()
                    .start_voice(cfg)?;
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_stop_voice(&self) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                self.call_easytier_status_rpc("mesh.voice.stop", serde_json::Value::Null)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self.core().builtin_easytier.lock().unwrap().stop_voice();
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_start_game_lan(
        &self,
        cfg: MeshLaunchConfig,
    ) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let params = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
                // Allow up to 45s for the user to confirm a Windows UAC elevation prompt.
                let mut latest = self
                    .call_easytier_status_rpc_with_timeout(
                        "mesh.game_lan.start",
                        params,
                        Duration::from_secs(45),
                    )
                    .await?;
                if latest.game_lan.running {
                    // Check at 400ms and 800ms so immediate WinTun/adapter errors are caught reliably.
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if let Ok(refreshed) = self.easytier_refresh_status().await {
                            latest = refreshed;
                            if !latest.game_lan.running {
                                break;
                            }
                        }
                    }
                }
                Ok(latest)
            }
            EasyTierBackendMode::Builtin => {
                let core = Arc::clone(self.core());
                let initial = tokio::task::spawn_blocking(move || {
                    core.builtin_easytier.lock().unwrap().start_game_lan(cfg)
                })
                .await
                .map_err(|e| format!("spawn_blocking failed: {e}"))??;
                if initial.game_lan.running {
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        let st_now = self.core().builtin_easytier.lock().unwrap().status();
                        if !st_now.game_lan.running {
                            let mut st = self.core().state.lock().unwrap();
                            self.apply_builtin_easytier_status_locked(&mut st, st_now.clone());
                            return Ok(st_now);
                        }
                    }
                }
                let status = self.core().builtin_easytier.lock().unwrap().status();
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_stop_game_lan(&self) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                self.call_easytier_status_rpc("mesh.game_lan.stop", serde_json::Value::Null)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self.core().builtin_easytier.lock().unwrap().stop_game_lan();
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_stop_all(&self) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                self.call_easytier_status_rpc("mesh.stop_all", serde_json::Value::Null)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self.core().builtin_easytier.lock().unwrap().stop_all();
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_export_toml(&self, cfg: &MeshLaunchConfig) -> Result<String, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let params = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
                let val = self
                    .send_control_req(EASYTIER_PLUGIN_ID, "mesh.export_toml", params)
                    .await?;
                if let Some(s) = val.as_str() {
                    Ok(s.to_string())
                } else if let Some(s) = val.get("toml").and_then(|v| v.as_str()) {
                    Ok(s.to_string())
                } else {
                    Err("invalid TOML export response from plugin".to_string())
                }
            }
            EasyTierBackendMode::Builtin => Ok(cfg.to_toml()),
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_refresh_status(&self) -> Result<EasyTierPluginStatus, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                self.call_easytier_status_rpc("mesh.status", serde_json::Value::Null)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self.core().builtin_easytier.lock().unwrap().status();
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status.clone());
                Ok(status)
            }
            EasyTierBackendMode::Unavailable => Err("EasyTier plugin is not active".to_string()),
        }
    }

    pub async fn easytier_get_config(&self) -> Result<EasyTierUserConfig, String> {
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let val = self
                    .send_control_req(EASYTIER_PLUGIN_ID, "mesh.config.get", serde_json::Value::Null)
                    .await?;
                serde_json::from_value(val)
                    .map_err(|e| format!("invalid EasyTierUserConfig response: {e}"))
            }
            EasyTierBackendMode::Builtin => {
                let bt = self.core().builtin_easytier.lock().unwrap();
                Ok(bt.user_config.clone())
            }
            EasyTierBackendMode::Unavailable => Ok(load_easytier_config()),
        }
    }

    pub async fn easytier_set_config(
        &self,
        mut cfg: EasyTierUserConfig,
    ) -> Result<(EasyTierUserConfig, Vec<String>), String> {
        cfg.sanitize();
        let local_warnings = cfg.validate()?;
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let params = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
                let val = self
                    .send_control_req(EASYTIER_PLUGIN_ID, "mesh.config.set", params)
                    .await?;
                let saved: EasyTierUserConfig = val
                    .get("config")
                    .cloned()
                    .ok_or_else(|| "missing config in mesh.config.set response".to_string())
                    .and_then(|v| {
                        serde_json::from_value(v)
                            .map_err(|e| format!("invalid EasyTierUserConfig response: {e}"))
                    })?;
                let warnings = val
                    .get("warnings")
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                    .unwrap_or(local_warnings);
                Ok((saved, warnings))
            }
            EasyTierBackendMode::Builtin => {
                save_easytier_config(&cfg)?;
                let status = {
                    let mut bt = self.core().builtin_easytier.lock().unwrap();
                    bt.user_config = cfg.clone();
                    bt.refresh_binary();
                    bt.status()
                };
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status);
                Ok((cfg, local_warnings))
            }
            EasyTierBackendMode::Unavailable => {
                save_easytier_config(&cfg)?;
                Ok((cfg, local_warnings))
            }
        }
    }

    pub async fn easytier_reset_config(&self) -> Result<EasyTierUserConfig, String> {
        let def = EasyTierUserConfig::default();
        match self.easytier_backend_mode() {
            EasyTierBackendMode::External => {
                let val = self
                    .send_control_req(
                        EASYTIER_PLUGIN_ID,
                        "mesh.config.reset",
                        serde_json::Value::Null,
                    )
                    .await?;
                serde_json::from_value(val)
                    .map_err(|e| format!("invalid EasyTierUserConfig response: {e}"))
            }
            EasyTierBackendMode::Builtin => {
                save_easytier_config(&def)?;
                let status = {
                    let mut bt = self.core().builtin_easytier.lock().unwrap();
                    bt.user_config = def.clone();
                    bt.refresh_binary();
                    bt.status()
                };
                let mut st = self.core().state.lock().unwrap();
                self.apply_builtin_easytier_status_locked(&mut st, status);
                Ok(def)
            }
            EasyTierBackendMode::Unavailable => {
                save_easytier_config(&def)?;
                Ok(def)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EasyTierBackendMode {
    External,
    Builtin,
    Unavailable,
}

async fn drain_async_stream<R: tokio::io::AsyncRead + Unpin + Send + 'static>(reader: R) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(_)) = lines.next_line().await {}
}

async fn run_external_plugin(
    core: Arc<RuntimeCore>,
    plugin_id: String,
    binary_path: PathBuf,
    generation: u64,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundCmd>,
    mut stop_rx: oneshot::Receiver<()>,
    pending: PendingMap,
) {
    let ipc_path = ipc_endpoint_path(&plugin_id);
    let token = generate_ipc_token();

    let mut server = match PluginIpcServer::bind(&ipc_path) {
        Ok(s) => s,
        Err(e) => {
            mark_crashed_if_current(
                &core,
                &plugin_id,
                generation,
                format!("IPC bind failed: {e}"),
            );
            return;
        }
    };

    let mut cmd = Command::new(&binary_path);
    cmd.env(ENV_PLUGIN_IPC, &ipc_path)
        .env(ENV_PLUGIN_ID, &plugin_id)
        .env(ENV_PLUGIN_TOKEN, &token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            mark_crashed_if_current(
                &core,
                &plugin_id,
                generation,
                format!("failed to spawn '{}': {e}", binary_path.display()),
            );
            return;
        }
    };

    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(drain_async_stream(stdout));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(drain_async_stream(stderr));
    }

    let stale = {
        let mut st = core.state.lock().unwrap();
        if let Some(entry) = st.plugins.get_mut(&plugin_id) {
            if entry.generation != generation {
                true
            } else {
                entry.pid = child.id();
                false
            }
        } else {
            true
        }
    };
    if stale {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return;
    }

    // Wait for client connection.
    let stream = tokio::select! {
        _ = &mut stop_rx => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            mark_stopped_if_current(&core, &plugin_id, generation);
            return;
        }
        status = child.wait() => {
            let reason = match status {
                Ok(s) => format!("plugin exited before IPC connect: {s}"),
                Err(e) => format!("plugin wait error before IPC connect: {e}"),
            };
            mark_crashed_if_current(&core, &plugin_id, generation, reason);
            return;
        }
        accepted = tokio::time::timeout(ACCEPT_TIMEOUT, server.accept()) => {
            match accepted {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    mark_crashed_if_current(&core, &plugin_id, generation, format!("IPC accept failed: {e}"));
                    return;
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    mark_crashed_if_current(&core, &plugin_id, generation, "IPC connect timed out".to_string());
                    return;
                }
            }
        }
    };

    let (mut reader, mut writer) = tokio::io::split(stream);

    // Wait for Hello handshake and validate token.
    let hello_frame = tokio::select! {
        _ = &mut stop_rx => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            mark_stopped_if_current(&core, &plugin_id, generation);
            return;
        }
        res = tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut reader)) => {
            match res {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    mark_crashed_if_current(&core, &plugin_id, generation, format!("IPC hello read failed: {e}"));
                    return;
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    mark_crashed_if_current(&core, &plugin_id, generation, "IPC hello timed out".to_string());
                    return;
                }
            }
        }
    };

    if hello_frame.kind != FrameKind::Hello {
        let _ = child.kill().await;
        let _ = child.wait().await;
        mark_crashed_if_current(
            &core,
            &plugin_id,
            generation,
            format!("expected Hello frame, got {:?}", hello_frame.kind),
        );
        return;
    }

    let hello: HelloPayload = match decode_json(&hello_frame.payload) {
        Ok(h) => h,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            mark_crashed_if_current(
                &core,
                &plugin_id,
                generation,
                format!("invalid Hello payload: {e}"),
            );
            return;
        }
    };

    if hello.plugin_id != plugin_id
        || hello.api_version != PLUGIN_API_VERSION
        || !verify_token_constant_time(&token, &hello.token)
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
        mark_crashed_if_current(
            &core,
            &plugin_id,
            generation,
            "plugin Hello authentication or API version mismatch".to_string(),
        );
        return;
    }

    // Handshake succeeded -> mark Running and publish capabilities.
    let activated = {
        let mut st = core.state.lock().unwrap();
        if let Some(entry) = st.plugins.get_mut(&plugin_id) {
            if entry.generation != generation {
                false
            } else {
                entry.state = PluginRuntimeState::Running;
                if !hello.capabilities.is_empty() {
                    entry.active_capabilities = hello.capabilities;
                }
                entry.error = None;
                st.emit_capabilities_changed();
                true
            }
        } else {
            false
        }
    };
    if !activated {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return;
    }

    let writer_task = tokio::spawn(async move {
        while let Some(cmd) = outbound_rx.recv().await {
            let OutboundCmd::Frame {
                kind,
                req_id,
                payload,
            } = cmd;
            if write_frame(&mut writer, kind, req_id, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut graceful_stop = false;
    let mut crash_reason: Option<String> = None;

    loop {
        tokio::select! {
            _ = &mut stop_rx => {
                graceful_stop = true;
                break;
            }
            frame_res = read_frame(&mut reader) => {
                match frame_res {
                    Ok(frame) => match frame.kind {
                        FrameKind::ControlResp => {
                            if let Ok(resp) = decode_json::<ControlRespPayload>(&frame.payload) {
                                if let Some(tx) = pending.lock().unwrap().remove(&frame.req_id) {
                                    let _ = tx.send(resp);
                                }
                            }
                        }
                        FrameKind::UiSpec => {
                            if let Ok(spec) = decode_json::<UiSpecPayload>(&frame.payload) {
                                if validate_ui_spec(&spec.nodes).is_ok() {
                                    let mut st = core.state.lock().unwrap();
                                    if let Some(entry) = st.plugins.get_mut(&plugin_id) {
                                        if entry.generation == generation {
                                            if spec.nodes.is_empty() {
                                                entry.ui_specs.remove(&spec.slot);
                                            } else {
                                                entry.ui_specs.insert(spec.slot, spec.nodes);
                                            }
                                            st.push_event(HostEvent::UiUpdated {
                                                plugin_id: plugin_id.clone(),
                                                slot: spec.slot,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        FrameKind::Event => {
                            if let Ok(ev) = decode_json::<EventPayload>(&frame.payload) {
                                let mut st = core.state.lock().unwrap();
                                if let Some(entry) = st.plugins.get(&plugin_id) {
                                    if entry.generation != generation {
                                        continue;
                                    }
                                }
                                if ev.event == "host.action" {
                                    let action = ev
                                        .payload
                                        .get("action")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let value = ev
                                        .payload
                                        .get("value")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null);
                                    if !action.is_empty() {
                                        st.push_event(HostEvent::HostAction {
                                            plugin_id: plugin_id.clone(),
                                            action,
                                            value,
                                        });
                                    }
                                } else if ev.event == "easytier.status" && plugin_id == EASYTIER_PLUGIN_ID {
                                    if let Ok(status) = serde_json::from_value::<EasyTierPluginStatus>(ev.payload) {
                                        st.easytier_cached = status;
                                    }
                                } else if ev.event == "screenshare.status" && plugin_id == SCREENSHARE_PLUGIN_ID {
                                    if let Ok(status) = serde_json::from_value::<ScreenshareStatus>(ev.payload) {
                                        let stopped = !status.sharing;
                                        st.screenshare_cached = status;
                                        drop(st);
                                        if stopped {
                                            if let Ok(mut mp) = core.media_plane.lock() {
                                                mp.clear_plugin(SCREENSHARE_PLUGIN_ID);
                                            }
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                        FrameKind::ShmFrame => {
                            if let Ok(shm_frame) = decode_shm_frame(&frame.payload) {
                                let is_current = {
                                    let st = core.state.lock().unwrap();
                                    st.plugins
                                        .get(&plugin_id)
                                        .map(|e| e.generation == generation)
                                        .unwrap_or(false)
                                };
                                if is_current {
                                    let mut accepted = false;
                                    if let Ok(mut mp) = core.media_plane.lock() {
                                        let key = (plugin_id.clone(), shm_frame.canvas_id.clone());
                                        let current_canvases = mp
                                            .latest_shm
                                            .keys()
                                            .filter(|(pid, _)| pid == &plugin_id)
                                            .count();
                                        if mp.latest_shm.contains_key(&key)
                                            || current_canvases < MAX_SHM_CANVASES_PER_PLUGIN
                                        {
                                            mp.counts
                                                .entry(plugin_id.clone())
                                                .or_default()
                                                .shm_frames += 1;
                                            mp.latest_shm.insert(key, shm_frame.clone());
                                            accepted = true;
                                        }
                                    }
                                    if accepted {
                                        let mut st = core.state.lock().unwrap();
                                        if st
                                            .plugins
                                            .get(&plugin_id)
                                            .map(|e| e.generation == generation)
                                            .unwrap_or(false)
                                        {
                                            st.push_shm_ready_coalesced(
                                                plugin_id.clone(),
                                                shm_frame,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        FrameKind::MediaVideo => {
                            if let Ok(video) = decode_media_video(&frame.payload) {
                                let sink = if let Ok(mut mp) = core.media_plane.lock() {
                                    mp.counts
                                        .entry(plugin_id.clone())
                                        .or_default()
                                        .media_video_frames += 1;
                                    mp.video_sink.clone()
                                } else {
                                    None
                                };
                                if let Some(tx) = sink {
                                    let _ = tx.try_send((plugin_id.clone(), video));
                                }
                            }
                        }
                        FrameKind::MediaAudio => {
                            if let Ok(audio) = decode_media_audio(&frame.payload) {
                                let sink = if let Ok(mut mp) = core.media_plane.lock() {
                                    mp.counts
                                        .entry(plugin_id.clone())
                                        .or_default()
                                        .media_audio_frames += 1;
                                    mp.audio_sink.clone()
                                } else {
                                    None
                                };
                                if let Some(tx) = sink {
                                    let _ = tx.try_send((plugin_id.clone(), audio));
                                }
                            }
                        }
                        FrameKind::Hello
                        | FrameKind::ControlReq
                        | FrameKind::UiAction => {}
                    },
                    Err(e) => {
                        crash_reason = Some(format!("IPC disconnected: {e}"));
                        break;
                    }
                }
            }
        }
    }

    // Explicitly close both IPC halves before waiting/killing so the plugin
    // observes EOF and can terminate its own child sidecars (e.g. easytier-core).
    writer_task.abort();
    let _ = writer_task.await;
    drop(reader);
    if let Ok(mut map) = pending.lock() {
        map.clear();
    }

    if graceful_stop {
        let exited = tokio::time::timeout(GRACEFUL_STOP_TIMEOUT, child.wait()).await;
        if !matches!(exited, Ok(Ok(_))) {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    } else {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    if graceful_stop {
        mark_stopped_if_current(&core, &plugin_id, generation);
    } else {
        mark_crashed_if_current(
            &core,
            &plugin_id,
            generation,
            crash_reason.unwrap_or_else(|| "plugin terminated unexpectedly".to_string()),
        );
    }
}

fn apply_wasm_effects_locked(
    st: &mut HostState,
    plugin_id: &str,
    generation: u64,
    effects: WasmCallEffects,
) {
    let mut updated_slots: Vec<PluginSlot> = Vec::new();
    let Some(entry) = st.plugins.get_mut(plugin_id) else {
        return;
    };
    if entry.generation != generation {
        return;
    }
    if !effects.logs.is_empty() {
        entry.push_log_lines(effects.logs);
    }
    for upd in effects.ui_updates {
        match upd {
            UiUpdateEffect::Publish { slot, nodes } => {
                if nodes.is_empty() {
                    entry.ui_specs.remove(&slot);
                } else {
                    entry.ui_specs.insert(slot, nodes);
                }
                updated_slots.push(slot);
            }
            UiUpdateEffect::ClearSlot { slot } => {
                entry.ui_specs.remove(&slot);
                updated_slots.push(slot);
            }
            UiUpdateEffect::ClearAll => {
                let prev: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
                entry.ui_specs.clear();
                updated_slots.extend(prev);
            }
        }
    }
    for slot in updated_slots {
        st.push_event(HostEvent::UiUpdated {
            plugin_id: plugin_id.to_string(),
            slot,
        });
    }
    for msg in effects.outgoing_messages {
        st.push_event(HostEvent::HostAction {
            plugin_id: plugin_id.to_string(),
            action: "message.send".to_string(),
            value: serde_json::json!({
                "channelId": msg.channel_id,
                "content": msg.content,
            }),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_wasm_plugin_worker(
    core: Arc<RuntimeCore>,
    plugin_id: String,
    record: InstalledPackageRecord,
    generation: u64,
    cmd_rx: std_mpsc::Receiver<WasmWorkerCmd>,
    cancelled: Arc<AtomicBool>,
    stop_handle_slot: Arc<Mutex<Option<WasmStopHandle>>>,
    prev_joins: Vec<JoinHandle<()>>,
) {
    // Wait for any prior generation worker of this plugin to finish flushing KV before opening.
    for j in prev_joins {
        let _ = j.join();
    }
    if cancelled.load(Ordering::SeqCst) {
        return;
    }

    let sec = core.v2_security.lock().unwrap().clone();
    let Some(pkg_mgr) = sec.package_manager else {
        mark_crashed_if_current(
            &core,
            &plugin_id,
            generation,
            "V2 package manager is not configured".to_string(),
        );
        return;
    };

    let ks = sec
        .trust_store
        .effective_keyset_for_installed(record.server_url.as_deref(), &sec.index_revoked);
    let mut verify_opts =
        VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, sec.dev_mode);
    verify_opts.host_version = sec.wasm_limits.host_version.clone();

    let (mut inst, init_effects) = match WasmPluginInstance::load_verified(
        &pkg_mgr,
        &plugin_id,
        &verify_opts,
        &sec.wasm_limits,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            if cancelled.load(Ordering::SeqCst) {
                return;
            }
            mark_crashed_if_current(&core, &plugin_id, generation, err.to_string());
            return;
        }
    };

    if let Ok(mut guard) = stop_handle_slot.lock() {
        *guard = Some(inst.stop_handle());
    }
    if cancelled.load(Ordering::SeqCst) {
        inst.shutdown_best_effort();
        return;
    }

    // Mark Running and apply initial `rh_init` effects atomically.
    let activated = {
        let mut st = core.state.lock().unwrap();
        let ok = if let Some(entry) = st.plugins.get_mut(&plugin_id) {
            if entry.generation != generation {
                false
            } else {
                entry.state = PluginRuntimeState::Running;
                entry.error = None;
                entry.active_capabilities = inst.manifest().capabilities.clone();
                if let PluginBackend::V2Wasm {
                    active_signature_status,
                    active_key_id,
                    permissions,
                    ui_mode,
                    ..
                } = &mut entry.backend
                {
                    *active_signature_status = inst.signature_status();
                    *active_key_id = inst.key_id().map(String::from);
                    *permissions = inst.manifest().permissions.clone();
                    *ui_mode = inst.manifest().ui.mode;
                }
                true
            }
        } else {
            false
        };
        if ok {
            apply_wasm_effects_locked(&mut st, &plugin_id, generation, init_effects);
            st.emit_capabilities_changed();
        }
        ok
    };
    if !activated {
        inst.shutdown_best_effort();
        return;
    }

    while let Ok(cmd) = cmd_rx.recv() {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        let call_res = match cmd {
            WasmWorkerCmd::Stop => break,
            WasmWorkerCmd::Event { kind, payload } => inst.call_on_event(kind, &payload),
            WasmWorkerCmd::UiAction(action) => inst.call_on_ui_action(&action),
        };
        match call_res {
            Ok(effects) => {
                let mut st = core.state.lock().unwrap();
                apply_wasm_effects_locked(&mut st, &plugin_id, generation, effects);
            }
            Err(err) => {
                if cancelled.load(Ordering::SeqCst) {
                    break;
                }
                // Crash isolation: drop Wasm instance without flushing crashed call's dirty KV
                // and mark ONLY this plugin Crashed (clearing all its UiSpec slots).
                drop(inst);
                mark_crashed_if_current(&core, &plugin_id, generation, err.to_string());
                return;
            }
        }
    }

    inst.shutdown_best_effort();
    mark_stopped_if_current(&core, &plugin_id, generation);
}

fn mark_stopped_if_current(core: &RuntimeCore, plugin_id: &str, generation: u64) {
    let mut st = core.state.lock().unwrap();
    let cleared = if let Some(entry) = st.plugins.get_mut(plugin_id) {
        if entry.generation != generation {
            return;
        }
        entry.outbound_tx = None;
        entry.stop_tx = None;
        entry.pid = None;
        let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
        entry.ui_specs.clear();
        if let PluginBackend::V2Wasm { running, .. } = &mut entry.backend {
            *running = None;
        }
        entry.state = if entry.enabled {
            PluginRuntimeState::Stopped
        } else {
            PluginRuntimeState::Disabled
        };
        cleared
    } else {
        return;
    };
    if plugin_id == EASYTIER_PLUGIN_ID {
        st.easytier_cached = EasyTierPluginStatus::unavailable();
    }
    if plugin_id == SCREENSHARE_PLUGIN_ID {
        st.screenshare_cached = ScreenshareStatus::idle();
    }
    st.emit_cleared_slots(plugin_id, cleared);
    st.emit_capabilities_changed();
    drop(st);
    if let Ok(mut mp) = core.media_plane.lock() {
        mp.clear_plugin(plugin_id);
    }
}

fn mark_crashed_if_current(
    core: &RuntimeCore,
    plugin_id: &str,
    generation: u64,
    reason: String,
) {
    let mut st = core.state.lock().unwrap();
    let cleared = if let Some(entry) = st.plugins.get_mut(plugin_id) {
        if entry.generation != generation {
            return;
        }
        entry.outbound_tx = None;
        entry.stop_tx = None;
        entry.pid = None;
        let cleared: Vec<PluginSlot> = entry.ui_specs.keys().copied().collect();
        entry.ui_specs.clear();
        if let PluginBackend::V2Wasm { running, .. } = &mut entry.backend {
            *running = None;
        }
        entry.error = Some(reason.clone());
        entry.state = PluginRuntimeState::Crashed(reason.clone());
        cleared
    } else {
        return;
    };
    if plugin_id == EASYTIER_PLUGIN_ID {
        st.easytier_cached = EasyTierPluginStatus::unavailable();
    }
    if plugin_id == SCREENSHARE_PLUGIN_ID {
        st.screenshare_cached = ScreenshareStatus::idle();
    }
    st.emit_cleared_slots(plugin_id, cleared);
    st.push_event(HostEvent::PluginCrashed {
        plugin_id: plugin_id.to_string(),
        error: reason,
    });
    st.emit_capabilities_changed();
    drop(st);
    if let Ok(mut mp) = core.media_plane.lock() {
        mp.clear_plugin(plugin_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_manifest::builtin_easytier_descriptor;

    #[test]
    fn builtin_fallback_activates_and_publishes_ui_and_capabilities() {
        let host = PluginHost::with_descriptors(vec![builtin_easytier_descriptor()], vec![]);
        host.start_enabled_plugins();

        assert!(host.has_capability(CAP_VOICE_OPUS));
        assert!(host.has_capability(CAP_MESH_EASYTIER));
        assert!(host.has_capability(CAP_GAME_LAN));

        let snaps = host.snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].state, PluginRuntimeState::BuiltinActive);
        assert!(snaps[0].ui_specs.contains_key(&PluginSlot::SettingsPluginPanel));
        assert!(snaps[0].ui_specs.contains_key(&PluginSlot::VoiceDockAction));
        assert!(snaps[0].ui_specs.contains_key(&PluginSlot::OverlayBadge));

        let panel_json = serde_json::to_string(
            snaps[0]
                .ui_specs
                .get(&PluginSlot::SettingsPluginPanel)
                .unwrap(),
        )
        .unwrap();
        assert!(panel_json.contains("btn_start_game_lan"));

        host.send_ui_action(
            EASYTIER_PLUGIN_ID,
            PluginSlot::VoiceDockAction,
            "btn_open_game_lan",
            "click",
            serde_json::Value::Null,
        );
        host.send_ui_action(
            EASYTIER_PLUGIN_ID,
            PluginSlot::SettingsPluginPanel,
            "btn_start_game_lan",
            "click",
            serde_json::Value::Null,
        );
        let events = host.drain_events();
        assert!(events.iter().any(|ev| matches!(
            ev,
            HostEvent::HostAction { plugin_id, action, .. }
            if plugin_id == EASYTIER_PLUGIN_ID && action == "open_game_lan"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            HostEvent::HostAction { plugin_id, action, .. }
            if plugin_id == EASYTIER_PLUGIN_ID && action == "start_game_lan"
        )));

        host.disable_plugin(EASYTIER_PLUGIN_ID);
        assert!(!host.has_capability(CAP_MESH_EASYTIER));
        assert!(host.has_capability(CAP_VOICE_OPUS));
        assert!(host.ui_nodes_for_slot(PluginSlot::OverlayBadge).is_empty());
    }
}
