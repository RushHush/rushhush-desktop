//! Plugin host supervisor managing external IPC plugins, capability registry,
//! declarative UI specs, crash isolation, and Builtin EasyTier Fallback.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::easytier_config::{load_easytier_config, save_easytier_config, EasyTierUserConfig};
use crate::plugin_ipc::{
    decode_json, encode_json, generate_ipc_token, ipc_endpoint_path, read_frame,
    verify_token_constant_time, write_frame, ControlReqPayload, ControlRespPayload, EventPayload,
    FrameKind, HelloPayload, PluginIpcServer, UiActionPayload, UiSpecPayload, ENV_PLUGIN_ID,
    ENV_PLUGIN_IPC, ENV_PLUGIN_TOKEN, PLUGIN_API_VERSION,
};
use crate::plugin_manifest::{discover_plugins, PluginDescriptor, PluginSource};
use crate::plugin_ui::{validate_ui_spec, PluginSlot, UiButtonStyle, UiNode, UiTone};
use crate::sidecar::{resolve_easytier_binary_with_override, MeshLaunchConfig, SidecarManager};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const EASYTIER_PLUGIN_ID: &str = "rushhush.easytier";
pub const CAP_MESH_EASYTIER: &str = "mesh.easytier";
pub const CAP_GAME_LAN: &str = "game.lan";
pub const CAP_VOICE_OPUS: &str = "voice.opus";

const MAX_HOST_EVENTS: usize = 256;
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

    let voice_text = if status.voice.running {
        format!(
            "Voice Mesh: Running ({})",
            status.voice.virtual_ipv4.as_deref().unwrap_or("active")
        )
    } else {
        "Voice Mesh: Idle".to_string()
    };
    let lan_text = if status.game_lan.running {
        format!(
            "Game LAN (TUN): Running ({})",
            status.game_lan.virtual_ipv4.as_deref().unwrap_or("active")
        )
    } else {
        "Game LAN (TUN): Idle".to_string()
    };

    let panel_nodes = vec![UiNode::Card {
        title: Some("EasyTier Mesh Plugin".to_string()),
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
                    text: voice_text,
                    tone: if status.voice.running {
                        UiTone::Success
                    } else {
                        UiTone::Muted
                    },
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
                            style: UiButtonStyle::Primary,
                            disabled: false,
                        },
                        UiNode::Button {
                            id: "btn_open_config".to_string(),
                            label: "配置 EasyTier".to_string(),
                            style: UiButtonStyle::Secondary,
                            disabled: false,
                        },
                        UiNode::Button {
                            id: "btn_stop_voice".to_string(),
                            label: "Stop Voice Mesh".to_string(),
                            style: UiButtonStyle::Danger,
                            disabled: !status.voice.running,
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
    } else if status.voice.running {
        UiNode::Badge {
            text: "Mesh ON".to_string(),
            tone: UiTone::Success,
        }
    } else {
        UiNode::Badge {
            text: "Mesh".to_string(),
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
        } else if status.voice.running {
            "MESH ON".to_string()
        } else {
            "MESH OFF".to_string()
        },
        tone: if status.game_lan.running || status.voice.running {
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

struct PluginEntry {
    descriptor: PluginDescriptor,
    enabled: bool,
    state: PluginRuntimeState,
    active_capabilities: Vec<String>,
    error: Option<String>,
    ui_specs: BTreeMap<PluginSlot, Vec<UiNode>>,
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
            enabled,
            state,
            active_capabilities: caps,
            error: None,
            ui_specs: BTreeMap::new(),
            generation: 0,
            pid: None,
            stop_tx: None,
            outbound_tx: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn snapshot(&self) -> PluginStatusSnapshot {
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
        }
    }
}

struct HostState {
    plugins: BTreeMap<String, PluginEntry>,
    events: VecDeque<HostEvent>,
    easytier_cached: EasyTierPluginStatus,
}

impl HostState {
    fn push_event(&mut self, ev: HostEvent) {
        if self.events.len() >= MAX_HOST_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(ev);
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
    voice: SidecarManager,
    voice_network: Option<String>,
    voice_ipv4: Option<String>,
    game_lan: SidecarManager,
    game_lan_network: Option<String>,
    game_lan_ipv4: Option<String>,
}

impl BuiltinEasyTier {
    fn new() -> Self {
        let user_config = load_easytier_config();
        let bin = resolve_easytier_binary_with_override(Some(&user_config.custom_binary_path), &[]);
        Self {
            voice: SidecarManager::new(&bin),
            game_lan: SidecarManager::new(&bin),
            binary_path: bin,
            user_config,
            voice_network: None,
            voice_ipv4: None,
            game_lan_network: None,
            game_lan_ipv4: None,
        }
    }

    fn refresh_binary(&mut self) {
        self.binary_path =
            resolve_easytier_binary_with_override(Some(&self.user_config.custom_binary_path), &[]);
        self.voice.set_binary_path(&self.binary_path);
        self.game_lan.set_binary_path(&self.binary_path);
    }

    fn status(&mut self) -> EasyTierPluginStatus {
        let voice_running = self.voice.is_running();
        let lan_running = self.game_lan.is_running();
        if !voice_running {
            self.voice_network = None;
            self.voice_ipv4 = None;
        }
        if !lan_running {
            self.game_lan_network = None;
            self.game_lan_ipv4 = None;
        }
        EasyTierPluginStatus {
            backend: "builtin".to_string(),
            easytier_path: self.binary_path.display().to_string(),
            easytier_available: self.binary_path.exists(),
            voice: EasyTierSessionStatus {
                running: voice_running,
                pid: if voice_running { self.voice.pid() } else { None },
                active_network: self.voice_network.clone(),
                virtual_ipv4: self.voice_ipv4.clone(),
                enable_tun: false,
                recent_logs: self.voice.recent_logs(),
            },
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

    fn start_voice(&mut self, mut cfg: MeshLaunchConfig) -> Result<EasyTierPluginStatus, String> {
        self.refresh_binary();
        cfg.enable_tun = false;
        self.voice
            .start(&cfg)
            .map_err(|e| format!("failed to start builtin EasyTier voice sidecar: {e}"))?;
        self.voice_network = Some(cfg.network_name);
        self.voice_ipv4 = Some(cfg.virtual_ipv4);
        Ok(self.status())
    }

    fn stop_voice(&mut self) -> EasyTierPluginStatus {
        self.voice.stop();
        self.voice_network = None;
        self.voice_ipv4 = None;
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
        self.voice.stop();
        self.game_lan.stop();
        self.voice_network = None;
        self.voice_ipv4 = None;
        self.game_lan_network = None;
        self.game_lan_ipv4 = None;
        self.status()
    }
}

struct RuntimeCore {
    state: Mutex<HostState>,
    builtin_easytier: Mutex<BuiltinEasyTier>,
    next_req_id: AtomicU32,
}

impl RuntimeCore {
    fn stop_all_internal(&self) {
        let mut stops = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            for entry in st.plugins.values_mut() {
                entry.generation = entry.generation.wrapping_add(1);
                if let Some(tx) = entry.stop_tx.take() {
                    stops.push(tx);
                }
                entry.outbound_tx = None;
                entry.pid = None;
                entry.ui_specs.clear();
                if let Ok(mut pending) = entry.pending.lock() {
                    pending.clear();
                }
                entry.state = if entry.enabled {
                    PluginRuntimeState::Stopped
                } else {
                    PluginRuntimeState::Disabled
                };
            }
            st.easytier_cached = EasyTierPluginStatus::unavailable();
            st.emit_capabilities_changed();
        }
        for tx in stops {
            let _ = tx.send(());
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

    fn start_plugin_by_id(self: &Arc<Self>, id: &str) {
        let (binary_path, source, is_easytier, enabled) = {
            let st = self.state.lock().unwrap();
            let Some(entry) = st.plugins.get(id) else {
                return;
            };
            (
                entry.descriptor.binary_path.clone(),
                entry.descriptor.source,
                entry.descriptor.manifest.id == EASYTIER_PLUGIN_ID,
                entry.enabled,
            )
        };
        if !enabled {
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
    /// Creates a host using `discover_plugins()`.
    pub fn new(disabled_plugins: Vec<String>) -> Self {
        Self::with_descriptors(discover_plugins(), disabled_plugins)
    }

    /// Creates a host with explicit descriptors (used in tests and custom embeds).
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
                events: VecDeque::with_capacity(MAX_HOST_EVENTS),
                easytier_cached: EasyTierPluginStatus::unavailable(),
            }),
            builtin_easytier: Mutex::new(BuiltinEasyTier::new()),
            next_req_id: AtomicU32::new(1),
        });
        Self {
            handle: Arc::new(HostHandle { core }),
        }
    }

    fn core(&self) -> &Arc<RuntimeCore> {
        &self.handle.core
    }

    /// Starts all enabled plugins whose manifest has `auto_start == true`.
    pub fn start_enabled_plugins(&self) {
        let to_start: Vec<String> = {
            let st = self.core().state.lock().unwrap();
            st.plugins
                .values()
                .filter(|e| e.enabled && e.descriptor.manifest.auto_start)
                .map(|e| e.descriptor.manifest.id.clone())
                .collect()
        };
        for id in to_start {
            self.core().start_plugin_by_id(&id);
        }
    }

    pub fn enable_plugin(&self, id: &str) {
        {
            let mut st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            entry.enabled = true;
            entry.error = None;
            if entry.state == PluginRuntimeState::Disabled {
                entry.state = PluginRuntimeState::Stopped;
            }
        }
        self.core().start_plugin_by_id(id);
    }

    pub fn disable_plugin(&self, id: &str) {
        let stop_tx = {
            let mut st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get_mut(id) else {
                return;
            };
            entry.enabled = false;
            entry.generation = entry.generation.wrapping_add(1);
            entry.outbound_tx = None;
            entry.pid = None;
            entry.ui_specs.clear();
            entry.error = None;
            entry.state = PluginRuntimeState::Disabled;
            if let Ok(mut pending) = entry.pending.lock() {
                pending.clear();
            }
            let tx = entry.stop_tx.take();
            if id == EASYTIER_PLUGIN_ID {
                st.easytier_cached = EasyTierPluginStatus::unavailable();
            }
            st.emit_capabilities_changed();
            tx
        };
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
            entry.ui_specs.clear();
            entry.error = None;
            if let Ok(mut pending) = entry.pending.lock() {
                pending.clear();
            }
            let tx = entry.stop_tx.take();
            let enabled = entry.enabled;
            entry.state = if enabled {
                PluginRuntimeState::Stopped
            } else {
                PluginRuntimeState::Disabled
            };
            st.emit_capabilities_changed();
            (tx, enabled)
        };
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

    pub fn stop_all(&self) {
        self.core().stop_all_internal();
    }

    pub fn snapshots(&self) -> Vec<PluginStatusSnapshot> {
        let st = self.core().state.lock().unwrap();
        st.plugins.values().map(PluginEntry::snapshot).collect()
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
        let (outbound, is_builtin_easytier) = {
            let st = self.core().state.lock().unwrap();
            let Some(entry) = st.plugins.get(plugin_id) else {
                return;
            };
            (
                entry.outbound_tx.clone(),
                plugin_id == EASYTIER_PLUGIN_ID
                    && entry.state == PluginRuntimeState::BuiltinActive,
            )
        };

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
        let tx = {
            let st = self.core().state.lock().unwrap();
            st.plugins
                .get(plugin_id)
                .and_then(|e| e.outbound_tx.clone())
        };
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

        let resp = match tokio::time::timeout(RPC_TIMEOUT, resp_rx).await {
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
        let value = self
            .send_control_req(EASYTIER_PLUGIN_ID, method, params)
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
                self.call_easytier_status_rpc("mesh.game_lan.start", params)
                    .await
            }
            EasyTierBackendMode::Builtin => {
                let status = self
                    .core()
                    .builtin_easytier
                    .lock()
                    .unwrap()
                    .start_game_lan(cfg)?;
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
                                }
                            }
                        }
                        FrameKind::Hello
                        | FrameKind::ControlReq
                        | FrameKind::UiAction
                        | FrameKind::MediaAudio
                        | FrameKind::MediaVideo
                        | FrameKind::ShmFrame => {}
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

fn mark_stopped_if_current(core: &RuntimeCore, plugin_id: &str, generation: u64) {
    let mut st = core.state.lock().unwrap();
    if let Some(entry) = st.plugins.get_mut(plugin_id) {
        if entry.generation != generation {
            return;
        }
        entry.outbound_tx = None;
        entry.stop_tx = None;
        entry.pid = None;
        entry.ui_specs.clear();
        entry.state = if entry.enabled {
            PluginRuntimeState::Stopped
        } else {
            PluginRuntimeState::Disabled
        };
        if plugin_id == EASYTIER_PLUGIN_ID {
            st.easytier_cached = EasyTierPluginStatus::unavailable();
        }
        st.emit_capabilities_changed();
    }
}

fn mark_crashed_if_current(
    core: &RuntimeCore,
    plugin_id: &str,
    generation: u64,
    reason: String,
) {
    let mut st = core.state.lock().unwrap();
    if let Some(entry) = st.plugins.get_mut(plugin_id) {
        if entry.generation != generation {
            return;
        }
        entry.outbound_tx = None;
        entry.stop_tx = None;
        entry.pid = None;
        entry.ui_specs.clear();
        entry.error = Some(reason.clone());
        entry.state = PluginRuntimeState::Crashed(reason.clone());
        if plugin_id == EASYTIER_PLUGIN_ID {
            st.easytier_cached = EasyTierPluginStatus::unavailable();
        }
        st.push_event(HostEvent::PluginCrashed {
            plugin_id: plugin_id.to_string(),
            error: reason,
        });
        st.emit_capabilities_changed();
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

        host.send_ui_action(
            EASYTIER_PLUGIN_ID,
            PluginSlot::VoiceDockAction,
            "btn_open_game_lan",
            "click",
            serde_json::Value::Null,
        );
        let events = host.drain_events();
        assert!(events.iter().any(|ev| matches!(
            ev,
            HostEvent::HostAction { plugin_id, action, .. }
            if plugin_id == EASYTIER_PLUGIN_ID && action == "open_game_lan"
        )));

        host.disable_plugin(EASYTIER_PLUGIN_ID);
        assert!(!host.has_capability(CAP_MESH_EASYTIER));
        assert!(host.has_capability(CAP_VOICE_OPUS));
        assert!(host.ui_nodes_for_slot(PluginSlot::OverlayBadge).is_empty());
    }
}
