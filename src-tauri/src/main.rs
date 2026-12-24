#![cfg_attr(not(test), windows_subsystem = "windows")]

mod plugin_canvas;
mod ui;
mod ui_theme;
mod web_ext_window;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use iced::border::Radius;
use iced::keyboard;
use iced::mouse;
use iced::widget::{
    button, checkbox, column, container, image, mouse_area, operation, pick_list, row, scrollable,
    slider, stack, text, text_input, tooltip, Id,
};
use iced::window;
use iced::{Alignment, Element, Length, Padding, Point, Size, Subscription, Task, Theme};
use tokio::sync::mpsc;

use rushhush_core::api_client::{
    self, AdminUpdateUserRequest, Attachment, AuthResponse, Channel, ChatMessage,
    CreateChannelRequest, IceServerConfig, JoinChannelResponse, MediaStreamState, RoomPlugin,
    ServerInfo, TokenPair, UpdateChannelRequest, User, VoiceMemberState, WsEvent, WsHandle,
};
use rushhush_core::audio_dsp::{NoiseMode, FRAME_SAMPLES};
use rushhush_core::audio_quality::{AudioTier, UserBitratePref};
use rushhush_core::commands::{
    resolve_sidecar_binary, AppRuntime, GameLanSettingsInput, MeshTicketInput,
};
use rushhush_core::config_store::{self, AppConfig, SavedServer};
use rushhush_core::easytier_config::{
    load_easytier_config, EasyTierUserConfig, IpAssignMode, SUPPORTED_COMPRESSIONS,
    SUPPORTED_ENCRYPTION_ALGORITHMS, SUPPORTED_LOG_LEVELS, SUPPORTED_PROTOCOLS,
};
use rushhush_core::native_audio::{
    AudioCue, NativeAudioConfig, NativeAudioDeviceInfo, NativeAudioMetrics, PeerMixer,
};
use rushhush_core::overlay::{self, OverlayAnchor};
use rushhush_core::p2p_bridge::{P2PBridgeConfig, P2PBridgeHandle, P2PBridgeStatus};
use rushhush_core::plugin_bridge::{
    BridgeEventKind, ChannelSummary, ClosingReason, LaunchSource, MessageSummary, PluginKvStore,
    VoiceState,
};
use rushhush_core::plugin_host::{
    EasyTierPluginStatus, HostEvent, PluginHost, PluginRuntimeState, PluginStatusSnapshot,
    CAP_MEDIA_SCREEN, CAP_MESH_EASYTIER, EASYTIER_PLUGIN_ID, SCREENSHARE_PLUGIN_ID,
};
use rushhush_core::plugin_ipc::VideoCodecId;
use rushhush_core::plugin_manifest::{current_platform_key, PluginSource};
use rushhush_core::plugin_package::{
    InstalledPackageRecord, NormalizedManifest, PluginError, PluginErrorCode, PluginKind,
    PluginPackageManager, PluginPlatform, SemVer, SignatureStatus, VerifiedInstalledPackage,
    VerifyOptions, MAX_PACKAGE_BYTES,
};
use rushhush_core::plugin_registry::{
    self, FetchIndexOutcome, RegistryCache, RegistryIndex, RegistryPluginEntry,
    RegistrySourceKind, ResolvedRegistry,
};
use rushhush_core::plugin_room::{
    self, display_server_host, effective_room_plugins, format_signer_display,
    normalize_server_origin, permission_info, room_plugin_decl_changed, PackageSource,
    PermissionRisk, PreparedRoomPlugin, RepromptReason, RoomPluginCache, RoomPluginTrustRecord,
    RoomPluginTrustStore, TrustCheckInput, TrustEvaluation, LOCAL_SERVER_ORIGIN,
};
use rushhush_core::plugin_trust::{PendingServerKey, TrustStore};
use rushhush_core::plugin_ui::{
    PluginSlot, PluginUiDrafts, UiButtonStyle, UiNode, UiTone,
};
use rushhush_core::plugin_wasm::{WasmEventKind, MAX_MESSAGE_BYTES};
use rushhush_core::ptt;
use rushhush_core::sfu_client::{SfuClientHandle, SfuClientOptions};
use rushhush_core::sidecar::PortForward;
use ui_theme as th;
use ui::canvas_widgets::{self, TopoPeerNode};
use ui::icons::{icon, Icon};
use ui::widgets::{
    deterministic_avatar, frameless_titlebar, frameless_window_frame, slim_scrollable,
    toggle_switch, with_tooltip,
};
use web_ext_window::{
    HostBridgeSnapshot, OpenWebExtRequest, WebExtHostNotice, WebExtWindowManager,
};

const APP_ICON_RGBA: &[u8] = include_bytes!("../icons/icon_64.rgba");
const APP_ICON_DIM: u32 = 64;
const NOTO_SANS_SC_REGULAR: &[u8] = include_bytes!("../fonts/NotoSansSC-Regular.otf");
const FULL_WINDOW_SIZE: Size = Size::new(1280.0, 800.0);
const MAX_THUMB_CACHE_ENTRIES: usize = 64;

#[derive(Debug, Clone)]
struct PendingAttachment {
    local_id: u64,
    channel_id: String,
    filename: String,
    size: u64,
    uploading: bool,
    error: Option<String>,
    uploaded: Option<Attachment>,
}

#[derive(Debug, Clone)]
struct ImagePreviewState {
    attachment: Attachment,
    handle: Option<image::Handle>,
    bytes: Option<Vec<u8>>,
    loading: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthTab {
    Guest,
    Login,
    Register,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CenterTab {
    Voice,
    Topo,
    GameLan,
    Settings,
    PluginWorkspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameLanSubTab {
    Console,
    Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberCtxSubmenu {
    None,
    Move,
    Role,
}

#[derive(Debug, Clone)]
struct MemberCtxState {
    x: f32,
    y: f32,
    channel_id: Option<String>,
    user_id: String,
    display_name: String,
    role: String,
    server_muted: bool,
    submenu: MemberCtxSubmenu,
    confirm_ban: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelSettingsTab {
    Overview,
    Media,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Appearance,
    Audio,
    PttWindow,
    Overlay,
    Plugins,
    Servers,
    About,
}

#[derive(Debug, Clone)]
struct TrustKeyPromptState {
    server_url: String,
    server_name: String,
    registry_url: String,
    key_id: String,
    public_key: String,
    pending_install: Option<RegistryPluginEntry>,
    pending_room_plugin: Option<(String, RoomPlugin)>,
}

#[derive(Debug, Clone)]
struct ActiveWebExtInfo {
    launch_source: LaunchSource,
    server_origin: String,
    channel_id: Option<String>,
    opened_decl: Option<RoomPlugin>,
    key_id: Option<String>,
    signature_status: SignatureStatus,
}

#[derive(Debug, Clone)]
enum PendingPluginTrustPayload {
    RoomPlugin {
        channel_id: String,
        prepared: Box<PreparedRoomPlugin>,
    },
    UserInstalled {
        package: Box<VerifiedInstalledPackage>,
    },
}

#[derive(Debug, Clone)]
struct PluginTrustModalState {
    server_origin: String,
    server_name: String,
    channel_id: Option<String>,
    channel_name: Option<String>,
    package_source: PackageSource,
    manifest: NormalizedManifest,
    signature_status: SignatureStatus,
    key_id: Option<String>,
    admin_note: Option<String>,
    reasons: Vec<RepromptReason>,
    previous_record: Option<RoomPluginTrustRecord>,
    payload: PendingPluginTrustPayload,
    tokio_handle: Option<tokio::runtime::Handle>,
    finalizing: bool,
}

fn sort_channels(channels: &mut [Channel]) {
    channels.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.name.cmp(&b.name)));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DockPopover {
    Denoise,
    Input,
    Output,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiNoiseOption {
    Off,
    Rnnoise,
    DeepFilterNet,
}

impl UiNoiseOption {
    const ALL: [Self; 3] = [Self::Off, Self::Rnnoise, Self::DeepFilterNet];

    fn to_dsp(self) -> NoiseMode {
        match self {
            Self::Off => NoiseMode::Off,
            Self::Rnnoise => NoiseMode::Rnnoise,
            Self::DeepFilterNet => NoiseMode::DeepFilterNet,
        }
    }

    fn from_dsp(mode: NoiseMode) -> Self {
        match mode {
            NoiseMode::Off => Self::Off,
            NoiseMode::Rnnoise => Self::Rnnoise,
            NoiseMode::DeepFilterNet => Self::DeepFilterNet,
        }
    }
}

impl fmt::Display for UiNoiseOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => write!(f, "关闭降噪"),
            Self::Rnnoise => write!(f, "AI 增强（RNNoise 原生）"),
            Self::DeepFilterNet => write!(f, "AI 强力（DeepFilterNet3 原生）"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceChoice {
    id: String,
    label: String,
}

impl fmt::Display for DeviceChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label)
    }
}

fn ptt_key_options() -> Vec<String> {
    ptt::SUPPORTED_PTT_KEYS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

struct RushHushApp {
    runtime: AppRuntime,
    config: AppConfig,
    logo_handle: image::Handle,
    main_window_id: Option<window::Id>,

    // Connection & auth
    server_url: String,
    server_info: Option<ServerInfo>,
    probing: bool,
    auth_tab: AuthTab,
    username: String,
    display_name: String,
    password: String,
    invite_code: String,
    submitting: bool,
    auth_error: Option<String>,
    new_server_name: String,
    new_server_url: String,

    // Logged-in session
    user: Option<User>,
    access_token: String,
    ws: Option<WsHandle>,
    sfu: Option<SfuClientHandle>,
    p2p: Option<P2PBridgeHandle>,
    route_to_p2p: Arc<AtomicBool>,
    p2p_mic_tx_slot: Arc<StdMutex<Option<mpsc::UnboundedSender<[f32; FRAME_SAMPLES]>>>>,
    active_mixer: Option<Arc<StdMutex<PeerMixer>>>,
    mic_fanout_stop: Option<Arc<AtomicBool>>,
    ws_connected: bool,
    channels: Vec<Channel>,
    online_users: Vec<User>,
    voice_states: HashMap<String, Vec<VoiceMemberState>>,
    speaking_user_ids: Vec<String>,
    messages: HashMap<String, Vec<ChatMessage>>,
    active_channel_id: Option<String>,
    joined_voice_id: Option<String>,
    active_transport: String,
    active_rtt_ms: Option<u32>,
    p2p_status: P2PBridgeStatus,
    force_sfu_by_server: bool,
    active_mesh_ticket: Option<MeshTicketInput>,
    active_ice_servers: Vec<IceServerConfig>,
    chat_draft: String,
    chat_input_id: Id,
    pending_attachments: Vec<PendingAttachment>,
    next_pending_att_id: u64,
    thumb_cache: HashMap<String, image::Handle>,
    thumb_order: VecDeque<String>,
    thumb_inflight: HashSet<String>,
    thumb_failed: HashSet<String>,
    image_preview: Option<ImagePreviewState>,
    notice: Option<String>,

    // Tabs, Plugins & Game LAN
    center_tab: CenterTab,
    settings_tab: SettingsTab,
    plugin_host: PluginHost,
    plugin_ui_drafts: PluginUiDrafts,
    plugin_snapshots: Vec<PluginStatusSnapshot>,
    plugin_textures: HashMap<(String, String), (String, u64, image::Handle)>,
    room_media_streams: HashMap<String, Vec<MediaStreamState>>,
    disabled_plugins: Vec<String>,
    // Plugin V2 registry, .rhplugin verification, trust & developer mode
    plugin_developer_mode: bool,
    plugin_pkg_mgr: PluginPackageManager,
    plugin_registry_cache: RegistryCache,
    plugin_trust_store: TrustStore,
    installed_v2_plugins: Vec<InstalledPackageRecord>,
    plugin_registry_resolved: Result<ResolvedRegistry, PluginError>,
    plugin_registry_index: Option<RegistryIndex>,
    plugin_registry_stale: bool,
    plugin_registry_stale_reason: Option<String>,
    plugin_registry_fetched_at: Option<String>,
    plugin_registry_loading: bool,
    plugin_registry_error: Option<String>,
    plugin_registry_req_seq: u64,
    plugin_busy_ids: HashSet<String>,
    plugin_local_installing: bool,
    plugin_v2_notice: Option<(bool, String)>,
    trust_key_prompt: Option<TrustKeyPromptState>,
    room_plugin_cache: RoomPluginCache,
    room_plugin_trust_store: RoomPluginTrustStore,
    room_plugin_busy_ids: HashSet<String>,
    plugin_trust_modal: Option<PluginTrustModalState>,
    web_ext_mgr: WebExtWindowManager,
    open_web_ext_ids: HashSet<String>,
    open_web_ext_meta: HashMap<String, ActiveWebExtInfo>,
    web_ext_last_voice_push: Instant,
    web_ext_last_voice_state: Option<VoiceState>,
    easytier_status: EasyTierPluginStatus,
    last_has_mesh_easytier: bool,
    show_voice_logs: bool,
    show_game_lan_logs: bool,
    game_ticket: Option<MeshTicketInput>,
    game_lan_channel_id: Option<String>,
    last_reported_game_lan: (bool, Option<String>, Option<String>, u16),
    game_toml: String,
    game_msg: String,
    auto_start_game_lan_after_ticket: bool,
    game_lan_last_action_start: bool,
    game_lan_busy: bool,
    easytier_last_poll: Instant,
    game_lan_tab: GameLanSubTab,
    et_saved_cfg: EasyTierUserConfig,
    et_draft_cfg: EasyTierUserConfig,
    et_cfg_warnings: Vec<String>,
    et_cfg_error: Option<String>,
    et_sec_nat_open: bool,
    et_sec_nic_open: bool,
    et_sec_tools_open: bool,
    et_new_peer: String,
    et_new_listener: String,
    et_new_subnet: String,
    et_new_pf_proto: String,
    et_new_pf_local: String,
    et_new_pf_remote: String,
    et_cli_preview: String,
    et_restart_after_save: bool,

    // Native Rust Audio, DSP, PTT & UX options
    muted: bool,
    deafened: bool,
    input_volume: f32,
    output_volume: f32,
    privacy_relay_only: bool,
    send_bitrate_pref: UserBitratePref,
    adaptive_bitrate: bool,
    adaptive_tier_cap: Option<AudioTier>,
    adaptive_last_check: Instant,
    adaptive_high_rtt_count: u32,
    adaptive_good_count: u32,
    adaptive_last_lost: u64,
    noise_mode: UiNoiseOption,
    last_active_noise: UiNoiseOption,
    high_pass_on: bool,
    gate_enabled: bool,
    vad_threshold: f32,
    allow_plugin_audio_inject: bool,
    plugin_audio_gain: f32,
    ptt_enabled: bool,
    ptt_key: String,
    ptt_keys: Vec<String>,
    ptt_held: bool,
    cues_enabled: bool,
    close_to_tray: bool,

    // Independent multi-window in-game overlay state
    overlay_window_id: Option<window::Id>,
    overlay_raw_hwnd: Option<u64>,
    overlay_monitor_size: Size,
    overlay_last_height: f32,
    overlay_enabled: bool,
    overlay_locked: bool,
    overlay_auto_voice_only: bool,
    overlay_speaking_only: bool,
    overlay_show_header: bool,
    overlay_anchor: OverlayAnchor,
    overlay_x: f32,
    overlay_y: f32,
    overlay_opacity: f32,
    overlay_max_members: u8,
    overlay_toggle_hotkey: String,
    overlay_lock_hotkey: String,
    overlay_toggle_held: bool,
    overlay_lock_held: bool,
    input_devices: Vec<DeviceChoice>,
    output_devices: Vec<DeviceChoice>,
    selected_input: DeviceChoice,
    selected_output: DeviceChoice,
    native_test_on: bool,
    native_metrics: NativeAudioMetrics,
    peer_gains: HashMap<String, f32>,
    peer_prev_gains: HashMap<String, f32>,
    cursor_pos: Point,
    window_size: Size,
    ch_ctx_pos: Point,
    member_ctx_menu: Option<MemberCtxState>,
    edit_nick_user: Option<(String, String)>, // (user_id, input)
    edit_nick_error: Option<String>,

    // Voice dock hover popovers (300ms delayed close)
    active_popover: Option<DockPopover>,
    hover_trigger: Option<DockPopover>,
    hover_popover: bool,
    popover_close_at: Option<Instant>,

    // Admin channel config (Heybox-style create 416px + dual-pane edit overlay)
    hovered_channel_id: Option<String>,
    hovered_member_key: Option<(String, String)>,
    last_voice_click: Option<(String, Instant)>,
    channel_ctx_menu: Option<String>,
    create_ch_open: bool,
    create_ch_kind: String,
    create_ch_name: String,
    create_ch_mode: String,
    create_ch_audio: String,
    create_ch_p2p_max: u32,
    create_ch_limit: u32,
    create_ch_password: String,
    create_ch_pwd_visible: bool,
    create_ch_error: Option<String>,
    create_ch_saving: bool,
    confirm_delete_channel_id: Option<String>,
    edit_ch_id: Option<String>,
    edit_ch_tab: ChannelSettingsTab,
    edit_ch_name: String,
    edit_ch_pos: String,
    edit_ch_mode: String,
    edit_ch_p2p_max: u32,
    edit_ch_limit: u32,
    edit_ch_audio: String,
    edit_ch_error: Option<String>,
    edit_ch_saving: bool,
    edit_ch_confirm_delete: bool,
    edit_ch_pwd_open: bool,
    edit_ch_pwd_input: String,
    edit_ch_pwd_visible: bool,
    edit_ch_pwd_error: Option<String>,
    join_pwd_channel: Option<String>,
    join_pwd_input: String,
    join_pwd_error: Option<String>,

    // Modern UI shell, pluggable skins & Canvas telemetry buffers
    skin_registry: th::SkinRegistry,
    active_skin_id: String,
    ui_density_compact: bool,
    inspector_open: bool,
    voice_stage_collapsed: bool,
    window_maximized: bool,
    last_titlebar_click: Option<Instant>,
    rms_history: VecDeque<f32>,
    rtt_history: VecDeque<u32>,
    last_rtt_sample_at: Instant,
    topo_anim_phase: f32,
    skin_notice: Option<String>,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    WindowOpened(Option<window::Id>),
    WindowCloseRequested(window::Id),
    QuitApp,
    SelectSkin(String),
    CycleSkin,
    ReloadSkins,
    ExportSkinTemplate,
    OpenSkinsFolder,
    UiDensityChanged(bool),
    ToggleInspector,
    ToggleVoiceStage,
    OpenAppearanceSettings,
    TitlebarPress,
    TitlebarMinimize,
    TitlebarToggleMaximize,
    WindowMaximizedChecked(bool),
    WindowDragResize(window::Direction),
    TitlebarClose,

    ServerUrlChanged(String),
    ProbeServer,
    ServerInfoLoaded(Result<ServerInfo, String>),
    SwitchSavedServer(String),
    RemoveSavedServer(String),
    NewServerNameChanged(String),
    NewServerUrlChanged(String),
    AddSavedServer,

    AuthTabChanged(AuthTab),
    UsernameChanged(String),
    DisplayNameChanged(String),
    PasswordChanged(String),
    InviteCodeChanged(String),
    SubmitAuth,
    AuthCompleted(Result<AuthResponse, String>),
    RefreshCompleted(Result<TokenPair, String>),
    Logout,

    SelectChannel(String),
    MessagesLoaded(Result<(String, Vec<ChatMessage>), String>),
    VoiceChannelClicked(String),
    VoiceJoined(Result<JoinChannelResponse, String>),
    LeaveVoice,
    FinishStopAudio(String),
    ToggleMute,
    ToggleDeafen,
    ToggleDenoise,
    InputVolumeChanged(f32),
    OutputVolumeChanged(f32),
    DockTriggerEnter(DockPopover),
    DockTriggerExit(DockPopover),
    DockPopoverEnter,
    DockPopoverExit,
    ChatDraftChanged(String),
    SendMessage,
    MessageSent(Result<ChatMessage, String>),
    PickAttachments,
    FilesPicked(Vec<PathBuf>),
    FileDropped(window::Id, PathBuf),
    AttachmentUploaded(u64, Result<Attachment, String>),
    RemovePendingAttachment(u64),
    ThumbLoaded(String, Result<Vec<u8>, String>),
    OpenImagePreview(Attachment),
    ImagePreviewLoaded(String, Result<Vec<u8>, String>),
    CloseImagePreview,
    SaveAttachmentAs(Attachment),
    SavePreviewImageAs,
    AttachmentSaved(Result<Option<String>, String>),
    DismissNotice,

    CenterTabChanged(CenterTab),
    SettingsTabChanged(SettingsTab),
    RefreshSidecar,
    StopSidecar,
    OpenPluginsSettings,
    EasyTierStatusUpdated(Result<EasyTierPluginStatus, String>),
    GameLanStatusUpdated(Result<EasyTierPluginStatus, String>),
    GameLanTomlExported(Result<String, String>),
    JoinGameLan,
    GameLanJoined(Result<MeshTicketInput, String>),
    StartGameLanTun,
    StopGameLanTun,
    ExportGameLanToml,
    ToggleVoiceLogs,
    ToggleGameLanLogs,
    TogglePluginEnabled(String, bool),
    ReloadPlugin(String),
    // Plugin V2 registry, install/update/uninstall, trust prompt & dev mode
    RefreshPluginRegistry,
    PluginRegistryLoaded(u64, String, Result<FetchIndexOutcome, PluginError>),
    TogglePluginDeveloperMode(bool),
    InstallRegistryPlugin(RegistryPluginEntry),
    PluginInstallCompleted {
        plugin_id: String,
        pending_entry: Option<RegistryPluginEntry>,
        result: Result<InstalledPackageRecord, PluginError>,
    },
    UninstallV2Plugin(String),
    PluginUninstallCompleted(String, Result<bool, PluginError>),
    VerifyInstalledV2Plugin(String),
    PluginVerifyCompleted(String, Result<SignatureStatus, PluginError>),
    PickLocalRhplugin,
    LocalRhpluginPicked(Option<PathBuf>),
    OpenTrustServerKeyPrompt(PendingServerKey),
    ConfirmTrustServerKey,
    DenyTrustServerKey,
    UnconfirmServerKey(String, String),
    RevokePluginKey(String),
    PluginUiButton {
        plugin_id: String,
        slot: PluginSlot,
        control_id: String,
    },
    PluginUiToggle {
        plugin_id: String,
        slot: PluginSlot,
        control_id: String,
        value: bool,
    },
    PluginUiSlider {
        plugin_id: String,
        slot: PluginSlot,
        control_id: String,
        value: f32,
    },
    PluginUiSelect {
        plugin_id: String,
        slot: PluginSlot,
        control_id: String,
        value: String,
    },
    PluginUiText {
        plugin_id: String,
        slot: PluginSlot,
        control_id: String,
        value: String,
    },

    NoiseModeChanged(UiNoiseOption),
    HighPassToggled(bool),
    GateToggled(bool),
    VadThresholdChanged(f32),
    PrivacyToggled(bool),
    SendBitratePrefChanged(UserBitratePref),
    AdaptiveBitrateToggled(bool),
    PttToggled(bool),
    PttKeySelected(String),
    CuesToggled(bool),
    AllowPluginAudioInjectToggled(bool),
    PluginAudioGainChanged(f32),
    CloseToTrayToggled(bool),
    OverlayWindowOpened(window::Id),
    OverlayRawIdReady(u64),
    OverlayMonitorSize(Option<Size>),
    OverlayEnabledToggled(bool),
    OverlayLockedToggled(bool),
    OverlayAutoVoiceOnlyToggled(bool),
    OverlaySpeakingOnlyToggled(bool),
    OverlayShowHeaderToggled(bool),
    OverlayAnchorSelected(OverlayAnchor),
    OverlayOpacityChanged(f32),
    OverlayMaxMembersChanged(u8),
    OverlayToggleHotkeyChanged(String),
    OverlayLockHotkeyChanged(String),
    OverlayDragStart,
    WindowMoved(window::Id, Point),
    WindowClosed(window::Id),
    InputDeviceSelected(DeviceChoice),
    OutputDeviceSelected(DeviceChoice),
    RefreshAudioDevices,
    ToggleNativeLoopback,
    PeerGainChanged(String, f32),

    // Admin channel configuration & password join
    EscapePressed,
    EnterPressed,
    ChannelHoverEnter(String),
    ChannelHoverExit(String),
    MemberHoverEnter(String, String),
    MemberHoverExit(String, String),
    OpenChannelCtxMenu(String),
    CloseChannelCtxMenu,
    OpenCreateChannel(String),
    CloseCreateChannel,
    CreateChKindChanged(String),
    CreateChNameChanged(String),
    CreateChModeChanged(String),
    CreateChAudioChanged(String),
    CreateChP2pMaxChanged(f32),
    CreateChLimitChanged(f32),
    CreateChPasswordChanged(String),
    ToggleCreateChPwdVisible,
    SubmitCreateChannel,
    ChannelCreated(Result<Channel, String>),
    OpenEditChannel(String),
    CloseEditChannel,
    EditChTabChanged(ChannelSettingsTab),
    EditChNameChanged(String),
    EditChPosChanged(String),
    EditChModeChanged(String),
    EditChP2pMaxChanged(f32),
    EditChLimitChanged(f32),
    EditChAudioChanged(String),
    ResetEditChannelDraft,
    SubmitEditChannel,
    ChannelUpdated(Result<Channel, String>),
    ToggleEditChannelPwdSwitch,
    OpenEditChannelPwdDialog,
    CloseEditChannelPwdDialog,
    EditChPwdInputChanged(String),
    ToggleEditChPwdVisible,
    SubmitEditChannelPwd,
    EditChConfirmDeleteToggled(bool),
    RequestDeleteChannel(String),
    CancelDeleteChannel,
    SubmitDeleteChannel(String),
    ChannelDeleted(Result<String, String>),
    Noop,
    JoinPwdInputChanged(String),
    SubmitJoinWithPwd,
    CloseJoinPwdDialog,

    // Global pointer/window tracking & member context menu
    CursorMoved(window::Id, Point),
    WindowResized(window::Id, Size),
    OpenMemberCtxMenu {
        channel_id: Option<String>,
        user_id: String,
        display_name: String,
        server_muted: bool,
    },
    CloseMemberCtxMenu,
    MemberCtxMention(String),
    MemberCtxToggleLocalMute(String),
    MemberCtxSubmenuChanged(MemberCtxSubmenu),
    MemberCtxConfirmBanToggled(bool),
    ModMuteMember(String, String, bool),
    ModMuteResult(Result<(String, String, bool), String>),
    ModKickMember(String, String),
    ModMoveMember(String, String, String),
    ModActionDone(Result<(), String>),
    AdminSetMemberRole(String, String),
    AdminBanMember(String),
    OpenEditMemberNick(String, String),
    EditMemberNickChanged(String),
    CloseEditMemberNick,
    SubmitEditMemberNick,
    AdminUpdateUserDone(Result<(User, bool), String>),

    // EasyTier Configuration (channel-synced)
    GameLanSubTabChanged(GameLanSubTab),
    EtConfigLoaded(Result<EasyTierUserConfig, String>),
    EtToggleSecNat,
    EtToggleSecNic,
    EtToggleSecTools,
    EtHostnameChanged(String),
    EtIpModeChanged(IpAssignMode),
    EtStaticIpv4Changed(String),
    EtNewPeerChanged(String),
    EtAddPeer,
    EtRemovePeer(usize),
    EtUdpBroadcastToggled(bool),
    EtLatencyFirstToggled(bool),
    EtKcpProxyToggled(bool),
    EtQuicProxyToggled(bool),
    EtDisableKcpInputToggled(bool),
    EtDisableQuicInputToggled(bool),
    EtDefaultProtocolChanged(String),
    EtCompressionChanged(String),
    EtDisableP2pToggled(bool),
    EtP2pOnlyToggled(bool),
    EtDisableUdpHpToggled(bool),
    EtDisableTcpHpToggled(bool),
    EtDisableSymHpToggled(bool),
    EtDisableUpnpToggled(bool),
    EtDisableIpv6Toggled(bool),
    EtDisableEncryptionToggled(bool),
    EtEncryptionAlgChanged(String),
    EtNoTunToggled(bool),
    EtDevNameChanged(String),
    EtMtuChanged(u16),
    EtMultiThreadToggled(bool),
    EtMultiThreadCountChanged(u8),
    EtSmoltcpToggled(bool),
    EtBindDeviceToggled(bool),
    EtNoListenerToggled(bool),
    EtNewListenerChanged(String),
    EtAddListener,
    EtRemoveListener(usize),
    EtNewSubnetChanged(String),
    EtAddSubnet,
    EtRemoveSubnet(usize),
    EtNewPfProtoChanged(String),
    EtNewPfLocalChanged(String),
    EtNewPfRemoteChanged(String),
    EtAddPortForward,
    EtRemovePortForward(usize),
    EtSocks5PortChanged(String),
    EtAcceptDnsToggled(bool),
    EtCustomBinaryChanged(String),
    EtPickCustomBinary,
    EtCustomBinaryPicked(Option<PathBuf>),
    EtLogLevelChanged(String),
    EtPreviewCliArgs,
    EtDiscardConfig,
    EtSaveConfig { restart: bool },
    EtConfigSaved(Result<(EasyTierUserConfig, Vec<String>), String>),
    EtResetConfig,
    EtConfigResetDone(Result<EasyTierUserConfig, String>),

    // WebExtension sandboxed child windows (desktop#7) & Room Plugins (desktop#8)
    OpenWebExtPlugin(String),
    WebExtPackageVerified(
        String,
        Result<VerifiedInstalledPackage, PluginError>,
        Option<tokio::runtime::Handle>,
    ),
    CloseWebExtPlugin(String),
    ClickRoomPlugin {
        channel_id: String,
        plugin: RoomPlugin,
    },
    RoomPluginPrepared {
        channel_id: String,
        plugin: RoomPlugin,
        result: Result<Box<PreparedRoomPlugin>, PluginError>,
        tokio_handle: Option<tokio::runtime::Handle>,
    },
    ApprovePluginTrust,
    DenyPluginTrust,
    RoomPluginMaterialized {
        server_origin: String,
        channel_id: Option<String>,
        opened_decl: Option<RoomPlugin>,
        launch_source: LaunchSource,
        package_source: PackageSource,
        result: Result<VerifiedInstalledPackage, PluginError>,
        tokio_handle: Option<tokio::runtime::Handle>,
        save_approved_trust: bool,
        pending_trusted_update: Option<RoomPluginTrustRecord>,
    },
    RevokeRoomPluginTrust {
        server_origin: String,
        plugin_id: String,
    },
    RevokeAllRoomPluginsForServer(String),
}

impl RushHushApp {
    fn boot() -> (Self, Task<Message>) {
        let cfg = config_store::load_config();
        let skin_registry = th::SkinRegistry::load_all(&config_store::skins_dir());
        let resolved_skin = skin_registry.resolve(&cfg.ui_skin_id);
        let active_skin_id = resolved_skin.id().to_string();
        th::set_active_skin(resolved_skin.tokens());
        th::set_compact(cfg.ui_density_compact);
        let runtime = AppRuntime::new(resolve_sidecar_binary());
        runtime.native_audio_set_input_gain(cfg.input_volume.round() as u32);
        runtime.native_audio_set_output_volume(cfg.output_volume.round() as u32);
        runtime.native_audio_set_cues_enabled(cfg.cues_enabled);
        runtime.native_audio_set_plugin_audio_inject(cfg.allow_plugin_audio_inject);
        runtime.native_audio_set_plugin_audio_gain(cfg.plugin_audio_gain);
        let clip_mixer = runtime.native_audio_clip_mixer();
        let _ = runtime.set_ptt_key(cfg.ptt_key.clone());
        let initial_overlay_enabled = cfg.overlay_enabled || cfg.overlay_compact;
        let _ = runtime.set_overlay_enabled(initial_overlay_enabled);

        let plugin_developer_mode = cfg.plugin_developer_mode;
        let plugin_pkg_mgr = PluginPackageManager::default_user();
        let plugin_registry_cache = RegistryCache::default_user();
        let plugin_trust_store = TrustStore::load();
        let plugin_host = PluginHost::new_with_v2(
            cfg.disabled_plugins.clone(),
            plugin_pkg_mgr.clone(),
            plugin_trust_store.clone(),
            plugin_developer_mode,
        );
        let start_plugins_task = if tokio::runtime::Handle::try_current().is_ok() {
            plugin_host.start_enabled_plugins();
            Task::none()
        } else {
            let host = plugin_host.clone();
            Task::perform(
                async move {
                    host.start_enabled_plugins();
                },
                |_| Message::RefreshSidecar,
            )
        };
        let plugin_snapshots = plugin_host.snapshots();
        let easytier_status = plugin_host.easytier_cached_status();
        let last_has_mesh_easytier = plugin_host.has_capability(CAP_MESH_EASYTIER);
        let disabled_plugins = cfg.disabled_plugins.clone();
        let installed_v2_plugins = plugin_pkg_mgr.list_installed();
        let plugin_registry_resolved =
            plugin_registry::resolve_registry(None, plugin_developer_mode);
        let et_saved_cfg = load_easytier_config();
        let et_cfg_warnings = et_saved_cfg.validate().unwrap_or_default();
        let native_metrics = runtime.native_audio_metrics();
        let (input_devices, output_devices) = load_device_choices(&runtime);
        let selected_input = input_devices
            .iter()
            .find(|d| d.id == cfg.input_device_id)
            .cloned()
            .unwrap_or_else(|| input_devices[0].clone());
        let selected_output = output_devices
            .iter()
            .find(|d| d.id == cfg.output_device_id)
            .cloned()
            .unwrap_or_else(|| output_devices[0].clone());

        let initial_noise = UiNoiseOption::from_dsp(cfg.noise_mode);
        let last_active_noise = if initial_noise == UiNoiseOption::Off {
            UiNoiseOption::DeepFilterNet
        } else {
            initial_noise
        };
        let server_url = cfg.last_server_url.clone();
        let saved_refresh = cfg.refresh_token.clone().filter(|s| !s.trim().is_empty());

        let icon =
            window::icon::from_rgba(APP_ICON_RGBA.to_vec(), APP_ICON_DIM, APP_ICON_DIM).ok();
        let (main_id, open_main_task) = window::open(window::Settings {
            icon,
            size: FULL_WINDOW_SIZE,
            min_size: Some(Size::new(960.0, 620.0)),
            position: window::Position::Centered,
            decorations: false,
            exit_on_close_request: false,
            ..Default::default()
        });

        let app = Self {
            runtime,
            logo_handle: image::Handle::from_rgba(
                APP_ICON_DIM,
                APP_ICON_DIM,
                APP_ICON_RGBA.to_vec(),
            ),
            main_window_id: Some(main_id),
            server_url: server_url.clone(),
            server_info: None,
            probing: true,
            auth_tab: AuthTab::Login,
            username: cfg.last_username.clone(),
            display_name: cfg.last_display_name.clone(),
            password: String::new(),
            invite_code: String::new(),
            submitting: saved_refresh.is_some(),
            auth_error: None,
            new_server_name: String::new(),
            new_server_url: String::new(),

            user: None,
            access_token: String::new(),
            ws: None,
            sfu: None,
            p2p: None,
            route_to_p2p: Arc::new(AtomicBool::new(false)),
            p2p_mic_tx_slot: Arc::new(StdMutex::new(None)),
            active_mixer: None,
            mic_fanout_stop: None,
            ws_connected: false,
            channels: Vec::new(),
            online_users: Vec::new(),
            voice_states: HashMap::new(),
            speaking_user_ids: Vec::new(),
            messages: HashMap::new(),
            active_channel_id: None,
            joined_voice_id: None,
            active_transport: "sfu".to_string(),
            active_rtt_ms: None,
            p2p_status: P2PBridgeStatus::default(),
            force_sfu_by_server: false,
            active_mesh_ticket: None,
            active_ice_servers: Vec::new(),
            chat_draft: String::new(),
            chat_input_id: Id::unique(),
            pending_attachments: Vec::new(),
            next_pending_att_id: 1,
            thumb_cache: HashMap::new(),
            thumb_order: VecDeque::new(),
            thumb_inflight: HashSet::new(),
            thumb_failed: HashSet::new(),
            image_preview: None,
            notice: None,

            center_tab: CenterTab::Voice,
            settings_tab: SettingsTab::Audio,
            plugin_host,
            plugin_ui_drafts: PluginUiDrafts::new(),
            plugin_snapshots,
            plugin_textures: HashMap::new(),
            room_media_streams: HashMap::new(),
            disabled_plugins,
            plugin_developer_mode,
            plugin_pkg_mgr,
            plugin_registry_cache,
            plugin_trust_store,
            installed_v2_plugins,
            plugin_registry_resolved,
            plugin_registry_index: None,
            plugin_registry_stale: false,
            plugin_registry_stale_reason: None,
            plugin_registry_fetched_at: None,
            plugin_registry_loading: false,
            plugin_registry_error: None,
            plugin_registry_req_seq: 0,
            plugin_busy_ids: HashSet::new(),
            plugin_local_installing: false,
            plugin_v2_notice: None,
            trust_key_prompt: None,
            room_plugin_cache: RoomPluginCache::default_user(),
            room_plugin_trust_store: RoomPluginTrustStore::load(),
            room_plugin_busy_ids: HashSet::new(),
            plugin_trust_modal: None,
            web_ext_mgr: WebExtWindowManager::new_with_clip_mixer(
                PluginKvStore::default_user(),
                clip_mixer,
            ),
            open_web_ext_ids: HashSet::new(),
            open_web_ext_meta: HashMap::new(),
            web_ext_last_voice_push: Instant::now() - Duration::from_secs(1),
            web_ext_last_voice_state: None,
            easytier_status,
            last_has_mesh_easytier,
            show_voice_logs: false,
            show_game_lan_logs: false,
            game_ticket: None,
            game_lan_channel_id: None,
            last_reported_game_lan: (false, None, None, 0),
            game_toml: String::new(),
            game_msg: String::new(),
            auto_start_game_lan_after_ticket: false,
            game_lan_last_action_start: false,
            game_lan_busy: false,
            easytier_last_poll: Instant::now(),
            game_lan_tab: GameLanSubTab::Console,
            et_draft_cfg: et_saved_cfg.clone(),
            et_saved_cfg,
            et_cfg_warnings,
            et_cfg_error: None,
            et_sec_nat_open: false,
            et_sec_nic_open: false,
            et_sec_tools_open: false,
            et_new_peer: String::new(),
            et_new_listener: String::new(),
            et_new_subnet: String::new(),
            et_new_pf_proto: "udp".to_string(),
            et_new_pf_local: String::new(),
            et_new_pf_remote: String::new(),
            et_cli_preview: String::new(),
            et_restart_after_save: false,

            muted: false,
            deafened: false,
            input_volume: cfg.input_volume,
            output_volume: cfg.output_volume,
            privacy_relay_only: cfg.privacy_relay_only,
            noise_mode: initial_noise,
            last_active_noise,
            high_pass_on: cfg.high_pass_on,
            gate_enabled: cfg.gate_enabled,
            vad_threshold: cfg.vad_threshold,
            allow_plugin_audio_inject: cfg.allow_plugin_audio_inject,
            plugin_audio_gain: cfg.plugin_audio_gain,
            send_bitrate_pref: cfg.send_bitrate_pref,
            adaptive_bitrate: cfg.adaptive_bitrate,
            adaptive_tier_cap: None,
            adaptive_last_check: Instant::now(),
            adaptive_high_rtt_count: 0,
            adaptive_good_count: 0,
            adaptive_last_lost: 0,
            ptt_enabled: cfg.ptt_enabled,
            ptt_key: cfg.ptt_key.clone(),
            ptt_keys: ptt_key_options(),
            ptt_held: false,
            cues_enabled: cfg.cues_enabled,
            close_to_tray: cfg.close_to_tray,
            overlay_window_id: None,
            overlay_raw_hwnd: None,
            overlay_monitor_size: Size::new(1920.0, 1080.0),
            overlay_last_height: overlay::OVERLAY_MIN_H,
            overlay_enabled: initial_overlay_enabled,
            overlay_locked: cfg.overlay_locked,
            overlay_auto_voice_only: cfg.overlay_auto_voice_only,
            overlay_speaking_only: cfg.overlay_speaking_only,
            overlay_show_header: cfg.overlay_show_header,
            overlay_anchor: cfg.overlay_anchor,
            overlay_x: cfg.overlay_x,
            overlay_y: cfg.overlay_y,
            overlay_opacity: cfg.overlay_opacity,
            overlay_max_members: cfg.overlay_max_members,
            overlay_toggle_hotkey: cfg.overlay_toggle_hotkey.clone(),
            overlay_lock_hotkey: cfg.overlay_lock_hotkey.clone(),
            overlay_toggle_held: false,
            overlay_lock_held: false,
            input_devices,
            output_devices,
            selected_input,
            selected_output,
            native_test_on: false,
            native_metrics,
            peer_gains: HashMap::new(),
            peer_prev_gains: HashMap::new(),
            cursor_pos: Point::new(160.0, 140.0),
            window_size: FULL_WINDOW_SIZE,
            ch_ctx_pos: Point::new(160.0, 140.0),
            member_ctx_menu: None,
            edit_nick_user: None,
            edit_nick_error: None,

            active_popover: None,
            hover_trigger: None,
            hover_popover: false,
            popover_close_at: None,

            hovered_channel_id: None,
            hovered_member_key: None,
            last_voice_click: None,
            channel_ctx_menu: None,
            create_ch_open: false,
            create_ch_kind: "voice".to_string(),
            create_ch_name: String::new(),
            create_ch_mode: "auto".to_string(),
            create_ch_audio: "voice".to_string(),
            create_ch_p2p_max: 6,
            create_ch_limit: 0,
            create_ch_password: String::new(),
            create_ch_pwd_visible: false,
            create_ch_error: None,
            create_ch_saving: false,
            confirm_delete_channel_id: None,
            edit_ch_id: None,
            edit_ch_tab: ChannelSettingsTab::Overview,
            edit_ch_name: String::new(),
            edit_ch_pos: "0".to_string(),
            edit_ch_mode: "auto".to_string(),
            edit_ch_p2p_max: 6,
            edit_ch_limit: 0,
            edit_ch_audio: "voice".to_string(),
            edit_ch_error: None,
            edit_ch_saving: false,
            edit_ch_confirm_delete: false,
            edit_ch_pwd_open: false,
            edit_ch_pwd_input: String::new(),
            edit_ch_pwd_visible: false,
            edit_ch_pwd_error: None,
            join_pwd_channel: None,
            join_pwd_input: String::new(),
            join_pwd_error: None,
            skin_registry,
            active_skin_id,
            ui_density_compact: cfg.ui_density_compact,
            inspector_open: cfg.inspector_open,
            voice_stage_collapsed: cfg.voice_stage_collapsed,
            window_maximized: false,
            last_titlebar_click: None,
            rms_history: VecDeque::with_capacity(48),
            rtt_history: VecDeque::with_capacity(60),
            last_rtt_sample_at: Instant::now() - Duration::from_secs(2),
            topo_anim_phase: 0.0,
            skin_notice: None,
            config: cfg,
        };

        let mut tasks = vec![
            open_main_task.map(|id| Message::WindowOpened(Some(id))),
            start_plugins_task,
            Task::perform(
                api_client::fetch_server_info(server_url.clone()),
                Message::ServerInfoLoaded,
            ),
        ];
        if let Some(rt) = saved_refresh {
            tasks.push(Task::perform(
                api_client::refresh_access_token(server_url, rt),
                Message::RefreshCompleted,
            ));
        }
        (app, Task::batch(tasks))
    }

    fn title(&self, win: window::Id) -> String {
        if self.overlay_window_id == Some(win) {
            return "RushHush 游戏悬浮窗".to_string();
        }
        if let Some(info) = &self.server_info {
            format!("RushHush — {} (Native Rust / iced)", info.name)
        } else {
            "RushHush (Native Rust / iced)".to_string()
        }
    }

    fn theme(&self, win: window::Id) -> Theme {
        if self.overlay_window_id == Some(win) {
            th::overlay_theme()
        } else {
            th::app_theme()
        }
    }

    fn style(&self, theme: &Theme) -> iced::theme::Style {
        let p = theme.palette();
        iced::theme::Style {
            background_color: p.background,
            text_color: p.text,
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let poll_hotkeys = self.user.is_some()
            && ((self.ptt_enabled && self.joined_voice_id.is_some())
                || (self.overlay_toggle_hotkey != "禁用"
                    && !self.overlay_toggle_hotkey.trim().is_empty())
                || (self.overlay_lock_hotkey != "禁用"
                    && !self.overlay_lock_hotkey.trim().is_empty()));
        let tick_ms = if poll_hotkeys { 50 } else { 80 };
        Subscription::batch([
            iced::time::every(Duration::from_millis(tick_ms)).map(|_| Message::Tick),
            window::close_requests().map(Message::WindowCloseRequested),
            window::close_events().map(Message::WindowClosed),
            iced::event::listen_with(|event, status, id| match event {
                iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::EscapePressed),
                iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Enter),
                    ..
                }) if status == iced::event::Status::Ignored => Some(Message::EnterPressed),
                iced::Event::Mouse(mouse::Event::CursorMoved { position }) => {
                    Some(Message::CursorMoved(id, position))
                }
                iced::Event::Window(window::Event::Resized(size)) => {
                    Some(Message::WindowResized(id, size))
                }
                iced::Event::Window(window::Event::Moved(pos)) => {
                    Some(Message::WindowMoved(id, pos))
                }
                iced::Event::Window(window::Event::FileDropped(path)) => {
                    Some(Message::FileDropped(id, path))
                }
                _ => None,
            }),
        ])
    }

    fn persist_config(&mut self) {
        self.config.last_server_url = SavedServer::normalized_url(&self.server_url);
        self.config.input_device_id = self.selected_input.id.clone();
        self.config.output_device_id = self.selected_output.id.clone();
        self.config.input_volume = self.input_volume;
        self.config.output_volume = self.output_volume;
        self.config.noise_mode = self.noise_mode.to_dsp();
        self.config.high_pass_on = self.high_pass_on;
        self.config.gate_enabled = self.gate_enabled;
        self.config.vad_threshold = self.vad_threshold;
        self.config.privacy_relay_only = self.privacy_relay_only;
        self.config.send_bitrate_pref = self.send_bitrate_pref;
        self.config.adaptive_bitrate = self.adaptive_bitrate;
        self.config.ptt_enabled = self.ptt_enabled;
        self.config.ptt_key = self.ptt_key.clone();
        self.config.cues_enabled = self.cues_enabled;
        self.config.overlay_compact = self.overlay_enabled;
        self.config.close_to_tray = self.close_to_tray;
        self.config.overlay_enabled = self.overlay_enabled;
        self.config.overlay_locked = self.overlay_locked;
        self.config.overlay_auto_voice_only = self.overlay_auto_voice_only;
        self.config.overlay_speaking_only = self.overlay_speaking_only;
        self.config.overlay_show_header = self.overlay_show_header;
        self.config.overlay_anchor = self.overlay_anchor;
        self.config.overlay_x = self.overlay_x;
        self.config.overlay_y = self.overlay_y;
        self.config.overlay_opacity = self.overlay_opacity;
        self.config.overlay_max_members = self.overlay_max_members;
        self.config.overlay_toggle_hotkey = self.overlay_toggle_hotkey.clone();
        self.config.overlay_lock_hotkey = self.overlay_lock_hotkey.clone();
        self.config.disabled_plugins = self.disabled_plugins.clone();
        self.config.plugin_developer_mode = self.plugin_developer_mode;
        self.config.allow_plugin_audio_inject = self.allow_plugin_audio_inject;
        self.config.plugin_audio_gain = self.plugin_audio_gain;
        self.config.ui_skin_id = self.active_skin_id.clone();
        self.config.ui_density_compact = self.ui_density_compact;
        self.config.inspector_open = self.inspector_open;
        self.config.voice_stage_collapsed = self.voice_stage_collapsed;
        if let Some(u) = &self.user {
            self.config.last_username = u.username.clone();
            self.config.last_display_name = u.display_name.clone();
        }
        let _ = config_store::save_config(&self.config);
    }

    fn current_bridge_voice_state(&self) -> VoiceState {
        let members = self
            .joined_voice_id
            .as_deref()
            .and_then(|cid| self.voice_states.get(cid))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        VoiceState::from_desktop_state(
            self.joined_voice_id.as_deref(),
            &self.active_transport,
            self.user.as_ref().map(|u| u.id.as_str()),
            members,
            &self.speaking_user_ids,
        )
    }

    fn sync_web_ext_host_snapshot(&mut self) {
        let voice_state = self.current_bridge_voice_state();
        let channels: Vec<ChannelSummary> = self.channels.iter().map(ChannelSummary::from).collect();
        self.web_ext_mgr.update_host_snapshot(HostBridgeSnapshot {
            server_url: self.server_url.clone(),
            access_token: self.access_token.clone(),
            ws_connected: self.ws_connected,
            self_user_id: self.user.as_ref().map(|u| u.id.clone()),
            active_channel_id: self.active_channel_id.clone(),
            joined_voice_channel_id: self.joined_voice_id.clone(),
            active_transport: self.active_transport.clone(),
            channels,
            voice_state,
        });
    }

    fn poll_web_ext_windows(&mut self) {
        if self.open_web_ext_ids.is_empty() {
            return;
        }
        self.sync_web_ext_host_snapshot();
        let now_voice = self.current_bridge_voice_state();
        let prev_voice = self.web_ext_last_voice_state.as_ref();
        if prev_voice != Some(&now_voice) {
            let gamelan_changed = prev_voice.is_some_and(|prev| prev.has_game_lan_diff(&now_voice));
            if gamelan_changed
                || self.web_ext_last_voice_push.elapsed() >= Duration::from_millis(250)
            {
                self.web_ext_mgr.broadcast_event(
                    BridgeEventKind::VoiceStateChanged,
                    now_voice.to_wire_value(),
                    None,
                );
                self.web_ext_last_voice_state = Some(now_voice);
                self.web_ext_last_voice_push = Instant::now();
            }
        }
        for notice in self.web_ext_mgr.drain_notices() {
            match notice {
                WebExtHostNotice::Toast {
                    plugin_name,
                    message,
                    ..
                } => {
                    // Spec §4.7: always prefix plugin name; plain text only.
                    self.notice = Some(format!("[插件 {plugin_name}] {message}"));
                }
                WebExtHostNotice::SlotUpdated { .. } => {}
                WebExtHostNotice::WindowClosed {
                    plugin_id,
                    security_violation,
                    ..
                } => {
                    self.open_web_ext_ids.remove(&plugin_id);
                    self.open_web_ext_meta.remove(&plugin_id);
                    if let Some(detail) = security_violation {
                        self.plugin_v2_notice = Some((
                            true,
                            format!("插件 {plugin_id} 触发安全策略已强制关闭：{detail}"),
                        ));
                    }
                }
            }
        }
        let alive: HashSet<String> = self.web_ext_mgr.open_plugin_ids().into_iter().collect();
        self.open_web_ext_ids.retain(|id| alive.contains(id));
        self.open_web_ext_meta.retain(|id, _| alive.contains(id));
    }

    fn current_server_origin_opt(&self) -> Option<String> {
        if self.server_info.is_none() {
            return None;
        }
        normalize_server_origin(&self.server_url).ok()
    }

    fn build_room_plugin_verify_options(&self, server_origin: &str) -> VerifyOptions {
        let mut index_revoked = self
            .plugin_registry_index
            .as_ref()
            .map(|i| i.revoked_key_ids())
            .unwrap_or_default();
        if let Ok(resolved) = &self.plugin_registry_resolved {
            if let Some(cached) = self.plugin_registry_cache.load(&resolved.url) {
                index_revoked.extend(cached.index.revoked_key_ids());
            }
        }
        let server_keys = self
            .server_info
            .as_ref()
            .map(|s| s.plugin_trusted_keys.as_slice())
            .unwrap_or(&[]);
        let ks = self.plugin_trust_store.effective_keyset_for_server(
            Some(server_origin),
            server_keys,
            &index_revoked,
        );
        VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, self.plugin_developer_mode)
    }

    fn start_prepare_room_plugin_task(
        &mut self,
        channel_id: String,
        plugin: RoomPlugin,
    ) -> Task<Message> {
        if self.room_plugin_busy_ids.contains(&plugin.id) {
            return Task::none();
        }
        if let Some(active) = self.open_web_ext_meta.get(&plugin.id) {
            if active.launch_source == LaunchSource::RoomPlugin
                && active.channel_id.as_deref() == Some(channel_id.as_str())
                && active
                    .opened_decl
                    .as_ref()
                    .is_some_and(|d| !room_plugin_decl_changed(d, &plugin))
            {
                self.notice = Some(format!("房间插件 {} 窗口已打开", plugin.id));
                return Task::none();
            }
        }
        self.room_plugin_busy_ids.insert(plugin.id.clone());
        self.notice = Some(format!(
            "正在按需获取并验证房间插件 {} v{}...",
            plugin.id, plugin.version
        ));

        let server_url = self.server_url.clone();
        let server_info = self.server_info.clone();
        let cached_reg = self
            .plugin_registry_resolved
            .as_ref()
            .ok()
            .zip(self.plugin_registry_index.as_ref())
            .map(|(r, idx)| (r.url.clone(), idx.clone()));
        let reg_cache = self.plugin_registry_cache.clone();
        let room_cache = self.room_plugin_cache.clone();
        let trust_store = self.plugin_trust_store.clone();
        let dev_mode = self.plugin_developer_mode;
        let decl_for_task = plugin.clone();

        Task::perform(
            async move {
                let handle = tokio::runtime::Handle::try_current().ok();
                let res = plugin_room::prepare_room_plugin(
                    &decl_for_task,
                    &server_url,
                    server_info.as_ref(),
                    cached_reg.as_ref().map(|(u, i)| (u.as_str(), i)),
                    &reg_cache,
                    &room_cache,
                    &trust_store,
                    dev_mode,
                )
                .await
                .map(Box::new);
                (channel_id, plugin, res, handle)
            },
            |(channel_id, plugin, result, tokio_handle)| Message::RoomPluginPrepared {
                channel_id,
                plugin,
                result,
                tokio_handle,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_verified_web_ext(
        &mut self,
        package: VerifiedInstalledPackage,
        granted_permissions: Vec<String>,
        launch_source: LaunchSource,
        server_origin: String,
        fixed_channel_id: Option<String>,
        opened_decl: Option<RoomPlugin>,
        tokio_handle: Option<tokio::runtime::Handle>,
    ) {
        if let Some(h) = tokio_handle {
            self.web_ext_mgr.set_tokio_handle(h);
        }
        let plugin_id = package.manifest.id.clone();
        let plugin_name = package.manifest.name.clone();
        let pkg_key_id = package.key_id.clone();
        let pkg_sig_status = package.signature_status;
        if self.open_web_ext_ids.remove(&plugin_id) {
            self.open_web_ext_meta.remove(&plugin_id);
            self.web_ext_mgr
                .close_plugin(&plugin_id, ClosingReason::PluginUpdated);
        }
        self.sync_web_ext_host_snapshot();
        match self.web_ext_mgr.open_plugin(OpenWebExtRequest {
            package,
            granted_permissions,
            launch_source,
            launch_slot: None,
            fixed_channel_id: fixed_channel_id.clone(),
            dev_mode: self.plugin_developer_mode,
            locale: "zh-CN".to_string(),
        }) {
            Ok(()) => {
                self.open_web_ext_ids.insert(plugin_id.clone());
                self.open_web_ext_meta.insert(
                    plugin_id.clone(),
                    ActiveWebExtInfo {
                        launch_source,
                        server_origin,
                        channel_id: fixed_channel_id,
                        opened_decl,
                        key_id: pkg_key_id,
                        signature_status: pkg_sig_status,
                    },
                );
                let msg = format!("已打开插件窗口：{plugin_name} ({plugin_id})");
                self.plugin_v2_notice = Some((false, msg.clone()));
                self.notice = Some(msg);
            }
            Err(err) => {
                let msg = format!("无法打开插件窗口 {plugin_id}: {err}");
                self.plugin_v2_notice = Some((true, msg.clone()));
                self.notice = Some(msg);
            }
        }
    }

    fn close_removed_room_plugins_for_channel(
        &mut self,
        channel_id: &str,
        current_plugins: &[RoomPlugin],
    ) {
        let to_close: Vec<String> = self
            .open_web_ext_meta
            .iter()
            .filter(|(pid, info)| {
                info.launch_source == LaunchSource::RoomPlugin
                    && info.channel_id.as_deref() == Some(channel_id)
                    && !current_plugins.iter().any(|rp| rp.id == **pid)
            })
            .map(|(pid, _)| pid.clone())
            .collect();

        for pid in to_close {
            self.open_web_ext_ids.remove(&pid);
            self.open_web_ext_meta.remove(&pid);
            self.web_ext_mgr
                .close_plugin(&pid, ClosingReason::RoomPluginRemoved);
            self.notice = Some(format!("频道已移除房间插件 {pid}，对应窗口已关闭"));
        }

        if let Some(modal) = &self.plugin_trust_modal {
            if modal.channel_id.as_deref() == Some(channel_id)
                && !current_plugins.iter().any(|rp| rp.id == modal.manifest.id)
            {
                let pid = modal.manifest.id.clone();
                self.plugin_trust_modal = None;
                self.notice = Some(format!("频道已移除房间插件 {pid}，授权确认已取消"));
            }
        }
    }

    fn sync_room_plugins_against_snapshot(&mut self) {
        let to_close: Vec<String> = self
            .open_web_ext_meta
            .iter()
            .filter(|(pid, info)| {
                if info.launch_source != LaunchSource::RoomPlugin {
                    return false;
                }
                let Some(cid) = info.channel_id.as_deref() else {
                    return true;
                };
                match self.channels.iter().find(|c| c.id == cid) {
                    Some(ch) => !effective_room_plugins(ch).iter().any(|rp| rp.id == **pid),
                    None => true,
                }
            })
            .map(|(pid, _)| pid.clone())
            .collect();

        for pid in to_close {
            self.open_web_ext_ids.remove(&pid);
            self.open_web_ext_meta.remove(&pid);
            self.web_ext_mgr
                .close_plugin(&pid, ClosingReason::RoomPluginRemoved);
        }
    }

    fn deny_plugin_trust_modal(&mut self) {
        if let Some(modal) = self.plugin_trust_modal.take() {
            let msg = format!(
                "{}: 已拒绝打开插件 {} ({})，未安装且未执行任何代码",
                PluginErrorCode::PluginTrustDenied,
                modal.manifest.name,
                modal.manifest.id
            );
            self.plugin_v2_notice = Some((true, msg.clone()));
            self.notice = Some(msg);
        }
    }

    fn refresh_easytier_task(&self) -> Task<Message> {
        let host = self.plugin_host.clone();
        Task::perform(
            async move { host.easytier_refresh_status().await },
            Message::EasyTierStatusUpdated,
        )
    }

    fn sync_plugin_host_security(&mut self) -> Vec<Task<Message>> {
        let index_revoked = self
            .plugin_registry_index
            .as_ref()
            .map(|i| i.revoked_key_ids())
            .unwrap_or_default();
        self.plugin_host.set_v2_security_context(
            self.plugin_trust_store.clone(),
            index_revoked,
            self.plugin_developer_mode,
        );
        self.plugin_snapshots = self.plugin_host.snapshots();
        self.handle_host_events()
    }

    fn sync_registry_for_server_change(&mut self, force_fetch: bool) -> Task<Message> {
        let prev_url = self
            .plugin_registry_resolved
            .as_ref()
            .ok()
            .map(|r| r.url.clone());
        let next = plugin_registry::resolve_registry(
            self.server_info.as_ref(),
            self.plugin_developer_mode,
        );
        let next_url = next.as_ref().ok().map(|r| r.url.clone());
        let url_changed = prev_url != next_url;
        if url_changed {
            self.plugin_registry_index = None;
            self.plugin_registry_stale = false;
            self.plugin_registry_stale_reason = None;
            self.plugin_registry_fetched_at = None;
            self.plugin_registry_error = None;
            self.trust_key_prompt = None;
        }
        self.plugin_registry_resolved = next;
        if force_fetch || url_changed {
            self.refresh_plugin_registry_task()
        } else {
            Task::none()
        }
    }

    fn refresh_plugin_registry_task(&mut self) -> Task<Message> {
        self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
        match &self.plugin_registry_resolved {
            Err(err) => {
                self.plugin_registry_loading = false;
                self.plugin_registry_index = None;
                self.plugin_registry_stale = false;
                self.plugin_registry_stale_reason = None;
                self.plugin_registry_error = Some(err.to_string());
                Task::none()
            }
            Ok(resolved) => {
                self.plugin_registry_req_seq = self.plugin_registry_req_seq.wrapping_add(1);
                let seq = self.plugin_registry_req_seq;
                let url = resolved.url.clone();
                let cache = self.plugin_registry_cache.clone();
                let dev_mode = self.plugin_developer_mode;
                self.plugin_registry_loading = true;
                self.plugin_registry_error = None;
                Task::perform(
                    async move {
                        let res =
                            plugin_registry::fetch_registry_index(&url, &cache, dev_mode).await;
                        (seq, url, res)
                    },
                    |(seq, url, res)| Message::PluginRegistryLoaded(seq, url, res),
                )
            }
        }
    }

    fn start_registry_install_task(&mut self, entry: RegistryPluginEntry) -> Task<Message> {
        let index_url = match &self.plugin_registry_resolved {
            Ok(r) => r.url.clone(),
            Err(err) => {
                self.plugin_v2_notice = Some((true, err.to_string()));
                return Task::none();
            }
        };
        let index_revoked = self
            .plugin_registry_index
            .as_ref()
            .map(|i| i.revoked_key_ids())
            .unwrap_or_default();
        let server_keys = self
            .server_info
            .as_ref()
            .map(|s| s.plugin_trusted_keys.as_slice())
            .unwrap_or(&[]);
        let server_url = if self.server_info.is_some() {
            let norm = SavedServer::normalized_url(&self.server_url);
            if norm.is_empty() {
                None
            } else {
                Some(norm)
            }
        } else {
            None
        };

        // Always require explicit first-use user confirmation for non-official
        // server `pluginTrustedKeys` before installing a package signed by them.
        if let Some(srv) = &server_url {
            let pending =
                self.plugin_trust_store
                    .pending_server_keys(srv, server_keys, &index_revoked);
            if let Some(pk) = pending.into_iter().find(|k| k.key_id == entry.key_id) {
                let server_name = self
                    .server_info
                    .as_ref()
                    .map(|s| s.name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| srv.clone());
                self.trust_key_prompt = Some(TrustKeyPromptState {
                    server_url: srv.clone(),
                    server_name,
                    registry_url: index_url,
                    key_id: pk.key_id,
                    public_key: pk.public_key,
                    pending_install: Some(entry),
                    pending_room_plugin: None,
                });
                return Task::none();
            }
        }

        let ks = self.plugin_trust_store.effective_keyset_for_server(
            server_url.as_deref(),
            server_keys,
            &index_revoked,
        );
        let dev_mode = self.plugin_developer_mode;
        let mut opts = VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, dev_mode);
        opts.index_entry = Some(entry.to_index_check());

        let plugin_id = entry.id.clone();
        self.plugin_busy_ids.insert(plugin_id.clone());
        self.plugin_v2_notice = None;
        let pkg_mgr = self.plugin_pkg_mgr.clone();
        let entry_for_task = entry.clone();

        Task::perform(
            async move {
                let res = async {
                    let bytes = plugin_registry::download_plugin_package(
                        &index_url,
                        &entry_for_task,
                        dev_mode,
                    )
                    .await?;
                    tokio::task::spawn_blocking(move || {
                        pkg_mgr.verify_and_install(
                            &bytes,
                            &opts,
                            Some(&index_url),
                            server_url.as_deref(),
                            false,
                        )
                    })
                    .await
                    .map_err(|e| {
                        PluginError::new(
                            PluginErrorCode::PluginPackageInvalid,
                            format!("install worker panicked: {e}"),
                        )
                    })?
                }
                .await;
                (plugin_id, entry, res)
            },
            |(plugin_id, entry, result)| Message::PluginInstallCompleted {
                plugin_id,
                pending_entry: Some(entry),
                result,
            },
        )
    }

    fn install_local_rhplugin_task(&mut self, path: PathBuf) -> Task<Message> {
        let index_revoked = self
            .plugin_registry_index
            .as_ref()
            .map(|i| i.revoked_key_ids())
            .unwrap_or_default();
        let server_keys = self
            .server_info
            .as_ref()
            .map(|s| s.plugin_trusted_keys.as_slice())
            .unwrap_or(&[]);
        let server_url = if self.server_info.is_some() {
            let norm = SavedServer::normalized_url(&self.server_url);
            if norm.is_empty() {
                None
            } else {
                Some(norm)
            }
        } else {
            None
        };
        let ks = self.plugin_trust_store.effective_keyset_for_server(
            server_url.as_deref(),
            server_keys,
            &index_revoked,
        );
        let dev_mode = self.plugin_developer_mode;
        let opts = VerifyOptions::desktop_default(ks.trusted_keys, ks.revoked_keys, dev_mode);
        let pkg_mgr = self.plugin_pkg_mgr.clone();
        self.plugin_local_installing = true;
        self.plugin_v2_notice = None;

        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let meta = std::fs::metadata(&path).map_err(|e| {
                        PluginError::new(
                            PluginErrorCode::PluginPackageInvalid,
                            format!("无法读取本地插件包信息: {e}"),
                        )
                    })?;
                    if meta.len() > MAX_PACKAGE_BYTES {
                        return Err(PluginError::new(
                            PluginErrorCode::PluginPackageTooLarge,
                            format!("本地插件包大小 {} 超过 128 MiB 上限", meta.len()),
                        ));
                    }
                    let bytes = std::fs::read(&path).map_err(|e| {
                        PluginError::new(
                            PluginErrorCode::PluginPackageInvalid,
                            format!("读取本地插件包失败: {e}"),
                        )
                    })?;
                    pkg_mgr.verify_and_install(&bytes, &opts, None, None, true)
                })
                .await
                .unwrap_or_else(|e| {
                    Err(PluginError::new(
                        PluginErrorCode::PluginPackageInvalid,
                        format!("install worker panicked: {e}"),
                    ))
                })
            },
            |result| Message::PluginInstallCompleted {
                plugin_id: String::new(),
                pending_entry: None,
                result,
            },
        )
    }

    fn stop_voice_easytier_task(&self) -> Task<Message> {
        let host = self.plugin_host.clone();
        Task::perform(
            async move { host.easytier_stop_voice().await },
            Message::EasyTierStatusUpdated,
        )
    }

    fn stop_all_easytier_task(&self) -> Task<Message> {
        let host = self.plugin_host.clone();
        Task::perform(
            async move { host.easytier_stop_all().await },
            Message::EasyTierStatusUpdated,
        )
    }

    fn fallback_to_sfu_local(&mut self) {
        self.route_to_p2p.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.p2p_mic_tx_slot.lock() {
            *slot = None;
        }
        self.p2p = None;
        self.p2p_status = P2PBridgeStatus::default();
        self.active_transport = "sfu".to_string();
        self.active_rtt_ms = None;
    }

    /// Announces the single Game LAN session to the server over WS when it changes,
    /// and attaches/detaches the voice P2P UDP bridge on top of that Game LAN.
    fn sync_voice_p2p_with_game_lan(&mut self) {
        let lan_running = self.easytier_status.game_lan.running;
        if !lan_running {
            self.game_lan_channel_id = None;
        }
        let lan_ch = if lan_running {
            self.game_lan_channel_id.clone()
        } else {
            None
        };
        let lan_ip = if lan_running {
            self.easytier_status
                .game_lan
                .virtual_ipv4
                .clone()
                .map(|ip| ip.split('/').next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let lan_net = if lan_running {
            self.easytier_status.game_lan.active_network.clone()
        } else {
            None
        };
        let lan_port: u16 = if lan_running { 19100 } else { 0 };
        let key = (lan_running, lan_ch.clone(), lan_ip.clone(), lan_port);
        if key != self.last_reported_game_lan {
            if let Some(ws) = &self.ws {
                ws.send_game_lan_status(
                    lan_running,
                    lan_ch.as_deref(),
                    lan_net.as_deref(),
                    lan_ip.as_deref(),
                    lan_port,
                );
                self.last_reported_game_lan = key;
            }
        }

        let Some(ch_id) = self.joined_voice_id.clone() else {
            self.fallback_to_sfu_local();
            return;
        };
        let lan_matches = lan_running && lan_ch.as_deref() == Some(ch_id.as_str());
        let allowed = !self.force_sfu_by_server
            && !self.privacy_relay_only
            && self.plugin_host.has_capability(CAP_MESH_EASYTIER);

        if !(lan_matches && allowed) {
            self.fallback_to_sfu_local();
            return;
        }

        let my_uid = self
            .user
            .as_ref()
            .map(|u| u.id.as_str())
            .unwrap_or("local");
        let peer_targets: Vec<SocketAddr> = self
            .voice_states
            .get(&ch_id)
            .map(|members| {
                members
                    .iter()
                    .filter(|m| {
                        m.user_id != my_uid
                            && m.game_lan_active
                            && m.game_lan_channel_id.as_deref() == Some(ch_id.as_str())
                    })
                    .filter_map(|m| {
                        let raw_ip = m.virtual_ipv4.as_deref()?.trim();
                        let bare = raw_ip.split('/').next()?.trim();
                        if bare.is_empty() {
                            return None;
                        }
                        let port = m.audio_port.filter(|&p| p > 0).unwrap_or(19100);
                        format!("{bare}:{port}").parse::<SocketAddr>().ok()
                    })
                    .collect()
            })
            .unwrap_or_default();

        if let Some(p2p) = &self.p2p {
            p2p.set_targets(peer_targets);
            return;
        }
        let Some(mixer) = self.active_mixer.clone() else {
            return;
        };
        let (p2p_tx, p2p_rx) = mpsc::unbounded_channel::<[f32; FRAME_SAMPLES]>();
        let initial_tier = self.effective_audio_tier();
        let ws_tx = self.ws.as_ref().map(|w| w.signal_sender());
        let route_flag = Arc::clone(&self.route_to_p2p);
        let cfg_primary = P2PBridgeConfig {
            channel_id: ch_id.clone(),
            user_id: my_uid.to_string(),
            local_bind_addr: "0.0.0.0:19100".to_string(),
            peer_targets: peer_targets.clone(),
            key_revision: 1,
            initial_tier,
            relay_only: false,
        };
        match P2PBridgeHandle::start(
            cfg_primary,
            p2p_rx,
            Arc::clone(&mixer),
            ws_tx.clone(),
            Arc::clone(&route_flag),
        ) {
            Ok(bridge) => {
                if let Ok(mut slot) = self.p2p_mic_tx_slot.lock() {
                    *slot = Some(p2p_tx);
                }
                self.p2p = Some(bridge);
            }
            Err(_) => {
                let (p2p_tx2, p2p_rx2) = mpsc::unbounded_channel::<[f32; FRAME_SAMPLES]>();
                let cfg_fallback = P2PBridgeConfig {
                    channel_id: ch_id,
                    user_id: my_uid.to_string(),
                    local_bind_addr: "0.0.0.0:0".to_string(),
                    peer_targets,
                    key_revision: 1,
                    initial_tier,
                    relay_only: false,
                };
                match P2PBridgeHandle::start(cfg_fallback, p2p_rx2, mixer, ws_tx, route_flag) {
                    Ok(bridge) => {
                        if let Ok(mut slot) = self.p2p_mic_tx_slot.lock() {
                            *slot = Some(p2p_tx2);
                        }
                        self.p2p = Some(bridge);
                    }
                    Err(e) => {
                        self.notice =
                            Some(format!("语音 P2P 桥接启动失败，已保留 SFU 中转：{e}"));
                    }
                }
            }
        }
    }

    fn refresh_et_cfg_validation(&mut self) {
        match self.et_draft_cfg.validate() {
            Ok(warnings) => {
                self.et_cfg_error = None;
                self.et_cfg_warnings = warnings;
            }
            Err(err) => {
                self.et_cfg_error = Some(err);
            }
        }
    }

    fn view_easytier_config_tab(&self) -> Element<'_, Message> {
        let et_switch_row = |title: String,
                             desc: String,
                             badge: Option<(&'static str, iced::Color, iced::Color)>,
                             checked: bool,
                             on_toggle: fn(bool) -> Message|
         -> Element<'_, Message> {
            let mut title_row = row![text(title).size(12).color(th::c().text_primary)]
                .spacing(6)
                .align_y(Alignment::Center);
            if let Some((b_label, b_bg, b_fg)) = badge {
                title_row = title_row.push(pill(b_label, b_bg, b_fg));
            }
            container(
                row![
                    column![title_row, text(desc).size(10).color(th::c().text_muted)]
                        .spacing(2)
                        .width(Length::Fill),
                    button(text(if checked { "开" } else { "关" }).size(10).color(iced::Color::WHITE))
                        .padding([3, 10])
                        .style(th::btn_switch(checked))
                        .on_press(on_toggle(!checked)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .padding([8, 12])
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 6.0))
            .into()
        };

        let mut col = column![].spacing(12);

        // Group 1: Basic (channel-synced)
        let ro_net = self
            .game_ticket
            .as_ref()
            .map(|t| t.network_name.clone())
            .or_else(|| self.active_mesh_ticket.as_ref().map(|t| t.network_name.clone()))
            .unwrap_or_else(|| "加入语音频道或获取票据后自动同步".to_string());
        let ro_ip = self
            .game_ticket
            .as_ref()
            .map(|t| t.virtual_ipv4.clone())
            .or_else(|| self.active_mesh_ticket.as_ref().map(|t| t.virtual_ipv4.clone()))
            .unwrap_or_else(|| "—".to_string());
        let ro_peers = self
            .game_ticket
            .as_ref()
            .or(self.active_mesh_ticket.as_ref())
            .map(|t| {
                if t.bootstrap_peers.is_empty() {
                    "—".to_string()
                } else {
                    t.bootstrap_peers.join(", ")
                }
            })
            .unwrap_or_else(|| "—".to_string());

        let ip_seg = row(IpAssignMode::ALL.iter().copied().map(|mode| {
            let active = self.et_draft_cfg.ip_mode == mode;
            button(
                container(text(mode.label()).size(11))
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([6, 8])
            .style(th::btn_secondary(active))
            .on_press(Message::EtIpModeChanged(mode))
            .into()
        }))
        .spacing(6);

        let mut peer_chips = row![].spacing(6);
        for (idx, p) in self.et_draft_cfg.extra_peers.iter().enumerate() {
            peer_chips = peer_chips.push(
                button(text(format!("{p}  ×")).size(10).font(th::MONO_FONT))
                    .padding([3, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::EtRemovePeer(idx)),
            );
        }

        let mut g1_body = column![
            row![
                text("1. 基础联机设置（房间名与密钥跟随当前频道）")
                    .size(14)
                    .color(th::c().text_primary),
                container("").width(Length::Fill),
                pill("默认展开 · 只读房间隔离", th::c().bg_recessed, th::c().text_muted),
            ]
            .align_y(Alignment::Center),
            container(
                row![
                    text(format!("网络：{ro_net}"))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_secondary),
                    text(format!("票据 IP：{ro_ip}"))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().status_p2p),
                    text(format!("引导节点：{ro_peers}"))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                ]
                .spacing(16),
            )
            .padding([8, 12])
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_input, th::c().border_subtle, 6.0)),
            row![
                column![
                    text("成员名 / 主机名 (--hostname)")
                        .size(11)
                        .color(th::c().text_muted),
                    text_input("留空默认使用当前昵称", &self.et_draft_cfg.hostname)
                        .on_input(Message::EtHostnameChanged)
                        .padding([7, 10])
                        .size(12)
                        .style(th::input_style),
                ]
                .spacing(4)
                .width(Length::FillPortion(2)),
                column![
                    text("虚拟 IP 分配方式").size(11).color(th::c().text_muted),
                    ip_seg,
                ]
                .spacing(4)
                .width(Length::FillPortion(3)),
            ]
            .spacing(12),
        ]
        .spacing(10);

        if self.et_draft_cfg.ip_mode == IpAssignMode::Static {
            g1_body = g1_body.push(
                column![
                    text("静态 IPv4 地址（CIDR 格式）")
                        .size(11)
                        .color(th::c().text_muted),
                    text_input("10.144.20.5/24", &self.et_draft_cfg.static_ipv4)
                        .on_input(Message::EtStaticIpv4Changed)
                        .padding([7, 10])
                        .size(12)
                        .font(th::MONO_FONT)
                        .style(th::input_style),
                ]
                .spacing(4),
            );
        }

        g1_body = g1_body.push(
            column![
                text("追加公共 / 中继节点 (peers)")
                    .size(11)
                    .color(th::c().text_muted),
                row![
                    text_input("tcp://relay.example.com:11010", &self.et_new_peer)
                        .on_input(Message::EtNewPeerChanged)
                        .on_submit(Message::EtAddPeer)
                        .padding([7, 10])
                        .size(12)
                        .font(th::MONO_FONT)
                        .style(th::input_style),
                    button(text("+ 添加").size(12))
                        .padding([7, 14])
                        .style(th::btn_secondary(false))
                        .on_press(Message::EtAddPeer),
                ]
                .spacing(8),
                scrollable(peer_chips)
                    .direction(scrollable::Direction::Horizontal(th::thin_h_scrollbar()))
                    .style(th::dark_scrollable),
            ]
            .spacing(6),
        );

        col = col.push(
            container(g1_body)
                .padding(16)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Group 2: Game acceleration & LAN broadcast
        let proto_opts: Vec<String> = SUPPORTED_PROTOCOLS.iter().map(|s| s.to_string()).collect();
        let comp_opts: Vec<String> = SUPPORTED_COMPRESSIONS.iter().map(|s| s.to_string()).collect();
        let g2_card = container(
            column![
                row![
                    text("2. 游戏加速与局域网广播")
                        .size(14)
                        .color(th::c().text_primary),
                    container("").width(Length::Fill),
                    pill("默认展开 · 联机高频项", th::c().status_p2p_soft, th::c().status_p2p),
                ]
                .align_y(Alignment::Center),
                row![
                    column![
                        et_switch_row(
                            "UDP 广播中继".to_string(),
                            "Minecraft 等局域网自动搜房必备 (--enable-udp-broadcast-relay)".to_string(),
                            Some(("需管理员权限", th::c().status_relay_soft, th::c().status_relay)),
                            self.et_draft_cfg.enable_udp_broadcast_relay,
                            Message::EtUdpBroadcastToggled,
                        ),
                        et_switch_row(
                            "启用 KCP 代理".to_string(),
                            "高丢包网络改善 TCP 联机抖动 (--enable-kcp-proxy)".to_string(),
                            None,
                            self.et_draft_cfg.enable_kcp_proxy,
                            Message::EtKcpProxyToggled,
                        ),
                        et_switch_row(
                            "禁用 KCP 入站".to_string(),
                            "拒绝其他节点向本机发起 KCP 代理 (--disable-kcp-input)".to_string(),
                            None,
                            self.et_draft_cfg.disable_kcp_input,
                            Message::EtDisableKcpInputToggled,
                        ),
                    ]
                    .spacing(8)
                    .width(Length::Fill),
                    column![
                        et_switch_row(
                            "延迟优先路由".to_string(),
                            "优先选择最低 RTT 路径转发 (--latency-first)".to_string(),
                            None,
                            self.et_draft_cfg.latency_first,
                            Message::EtLatencyFirstToggled,
                        ),
                        et_switch_row(
                            "启用 QUIC 代理".to_string(),
                            "建议与 KCP 代理二选一开启 (--enable-quic-proxy)".to_string(),
                            None,
                            self.et_draft_cfg.enable_quic_proxy,
                            Message::EtQuicProxyToggled,
                        ),
                        et_switch_row(
                            "禁用 QUIC 入站".to_string(),
                            "拒绝其他节点向本机发起 QUIC 代理 (--disable-quic-input)".to_string(),
                            None,
                            self.et_draft_cfg.disable_quic_input,
                            Message::EtDisableQuicInputToggled,
                        ),
                    ]
                    .spacing(8)
                    .width(Length::Fill),
                ]
                .spacing(10),
                row![
                    column![
                        text("首选传输协议 (--default-protocol)")
                            .size(11)
                            .color(th::c().text_muted),
                        pick_list(
                            proto_opts,
                            Some(self.et_draft_cfg.default_protocol.clone()),
                            Message::EtDefaultProtocolChanged,
                        )
                        .width(Length::Fill)
                        .padding([6, 10])
                        .text_size(12),
                    ]
                    .spacing(4)
                    .width(Length::Fill),
                    column![
                        text("数据压缩算法 (--compression)")
                            .size(11)
                            .color(th::c().text_muted),
                        pick_list(
                            comp_opts,
                            Some(self.et_draft_cfg.compression.clone()),
                            Message::EtCompressionChanged,
                        )
                        .width(Length::Fill)
                        .padding([6, 10])
                        .text_size(12),
                    ]
                    .spacing(4)
                    .width(Length::Fill),
                ]
                .spacing(12),
            ]
            .spacing(10),
        )
        .padding(16)
        .width(Length::Fill)
        .style(th::card_style(th::c().border_subtle));
        col = col.push(g2_card);

        // Group 3: NAT traversal, privacy & encryption (collapsible)
        let mut g3_col = column![button(
            row![
                text(if self.et_sec_nat_open { "▾" } else { "▸" })
                    .size(13)
                    .color(th::c().text_muted),
                text("3. NAT 穿透、隐私与加密")
                    .size(13)
                    .color(th::c().text_primary),
                text("仅中继/仅 P2P 互斥 · 打洞控制 · UPnP · IPv6 · 加密算法")
                    .size(11)
                    .color(th::c().text_muted),
                container("").width(Length::Fill),
                pill("9 项", th::c().bg_recessed, th::c().text_secondary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([4, 2])
        .width(Length::Fill)
        .style(th::btn_channel(false))
        .on_press(Message::EtToggleSecNat)]
        .spacing(10);

        if self.et_sec_nat_open {
            let alg_opts: Vec<String> = SUPPORTED_ENCRYPTION_ALGORITHMS
                .iter()
                .map(|s| s.to_string())
                .collect();
            g3_col = g3_col.push(
                row![
                    column![
                        et_switch_row(
                            "仅中继模式 (禁用 P2P)".to_string(),
                            "隐藏本机公网 IP (--disable-p2p)，与仅 P2P 直连互斥".to_string(),
                            None,
                            self.et_draft_cfg.disable_p2p,
                            Message::EtDisableP2pToggled,
                        ),
                        et_switch_row(
                            "禁用 UDP 打洞".to_string(),
                            "(--disable-udp-hole-punching)".to_string(),
                            None,
                            self.et_draft_cfg.disable_udp_hole_punching,
                            Message::EtDisableUdpHpToggled,
                        ),
                        et_switch_row(
                            "禁用对称 NAT 打洞".to_string(),
                            "防止运营商封锁 NAT4 生日攻击打洞 (--disable-sym-hole-punching)".to_string(),
                            None,
                            self.et_draft_cfg.disable_sym_hole_punching,
                            Message::EtDisableSymHpToggled,
                        ),
                        et_switch_row(
                            "禁用 IPv6".to_string(),
                            "校园网/宽带 IPv6 异常时推荐开启 (--disable-ipv6)".to_string(),
                            None,
                            self.et_draft_cfg.disable_ipv6,
                            Message::EtDisableIpv6Toggled,
                        ),
                    ]
                    .spacing(8)
                    .width(Length::Fill),
                    column![
                        et_switch_row(
                            "仅 P2P 直连模式".to_string(),
                            "拒绝中继转发 (--p2p-only)，与仅中继模式互斥".to_string(),
                            None,
                            self.et_draft_cfg.p2p_only,
                            Message::EtP2pOnlyToggled,
                        ),
                        et_switch_row(
                            "禁用 TCP 打洞".to_string(),
                            "(--disable-tcp-hole-punching)".to_string(),
                            None,
                            self.et_draft_cfg.disable_tcp_hole_punching,
                            Message::EtDisableTcpHpToggled,
                        ),
                        et_switch_row(
                            "禁用 UPnP 映射".to_string(),
                            "(--disable-upnp)".to_string(),
                            None,
                            self.et_draft_cfg.disable_upnp,
                            Message::EtDisableUpnpToggled,
                        ),
                        et_switch_row(
                            "禁用通信加密".to_string(),
                            "仅限可信局域网，同频道全部成员必须一致 (--disable-encryption)".to_string(),
                            Some(("高风险", th::c().status_danger_soft, th::c().status_danger)),
                            self.et_draft_cfg.disable_encryption,
                            Message::EtDisableEncryptionToggled,
                        ),
                    ]
                    .spacing(8)
                    .width(Length::Fill),
                ]
                .spacing(10),
            );
            if !self.et_draft_cfg.disable_encryption {
                g3_col = g3_col.push(
                    column![
                        text("加密算法 (--encryption-algorithm)")
                            .size(11)
                            .color(th::c().text_muted),
                        pick_list(
                            alg_opts,
                            Some(self.et_draft_cfg.encryption_algorithm.clone()),
                            Message::EtEncryptionAlgChanged,
                        )
                        .width(240)
                        .padding([6, 10])
                        .text_size(12),
                    ]
                    .spacing(4),
                );
            }
        }
        col = col.push(
            container(g3_col)
                .padding(14)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Group 4: NIC, subnet proxy & port forward (collapsible)
        let mut g4_col = column![button(
            row![
                text(if self.et_sec_nic_open { "▾" } else { "▸" })
                    .size(13)
                    .color(th::c().text_muted),
                text("4. 虚拟网卡、子网代理与端口转发")
                    .size(13)
                    .color(th::c().text_primary),
                text(format!(
                    "no_tun · MTU {} · 多线程 · smoltcp · 监听器 · 转发 · SOCKS5 · DNS",
                    self.et_draft_cfg.mtu
                ))
                .size(11)
                .color(th::c().text_muted),
                container("").width(Length::Fill),
                pill("11 项", th::c().bg_recessed, th::c().text_secondary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([4, 2])
        .width(Length::Fill)
        .style(th::btn_channel(false))
        .on_press(Message::EtToggleSecNic)]
        .spacing(10);

        if self.et_sec_nic_open {
            let pf_proto_opts = vec!["udp".to_string(), "tcp".to_string()];
            let socks_text = self
                .et_draft_cfg
                .socks5_port
                .map(|p| p.to_string())
                .unwrap_or_default();

            let mut listener_chips = row![].spacing(6);
            for (i, l) in self.et_draft_cfg.listeners.iter().enumerate() {
                listener_chips = listener_chips.push(
                    button(text(format!("{l}  ×")).size(10).font(th::MONO_FONT))
                        .padding([3, 8])
                        .style(th::btn_secondary(false))
                        .on_press(Message::EtRemoveListener(i)),
                );
            }

            let mut subnet_chips = row![].spacing(6);
            for (i, s) in self.et_draft_cfg.extra_subnet_proxies.iter().enumerate() {
                subnet_chips = subnet_chips.push(
                    button(text(format!("{s}  ×")).size(10).font(th::MONO_FONT))
                        .padding([3, 8])
                        .style(th::btn_secondary(false))
                        .on_press(Message::EtRemoveSubnet(i)),
                );
            }

            let mut pf_list_col = column![].spacing(6);
            for (i, pf) in self.et_draft_cfg.extra_port_forwards.iter().enumerate() {
                pf_list_col = pf_list_col.push(
                    row![
                        pill(pf.proto.to_uppercase(), th::c().bg_surface, th::c().text_secondary),
                        text(format!("{} -> {}", pf.local_addr, pf.remote_addr))
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_primary),
                        container("").width(Length::Fill),
                        button(text("删除").size(10))
                            .padding([2, 8])
                            .style(th::btn_danger)
                            .on_press(Message::EtRemovePortForward(i)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
            }

            g4_col = g4_col.push(
                column![
                    row![
                        column![
                            et_switch_row(
                                "无 TUN 模式 (--no-tun)".to_string(),
                                "无管理员权限时可配合端口转发 / SOCKS5 使用".to_string(),
                                None,
                                self.et_draft_cfg.no_tun,
                                Message::EtNoTunToggled,
                            ),
                            et_switch_row(
                                "启用 smoltcp 用户态协议栈".to_string(),
                                "子网代理与 KCP 代理专用 (--use-smoltcp)".to_string(),
                                None,
                                self.et_draft_cfg.use_smoltcp,
                                Message::EtSmoltcpToggled,
                            ),
                            et_switch_row(
                                "多线程运行时".to_string(),
                                "多核设备提升高并发转发吞吐 (--multi-thread)".to_string(),
                                None,
                                self.et_draft_cfg.multi_thread,
                                Message::EtMultiThreadToggled,
                            ),
                        ]
                        .spacing(8)
                        .width(Length::Fill),
                        column![
                            et_switch_row(
                                "绑定物理网卡 (--bind-device)".to_string(),
                                "避免与系统 VPN / 代理路由冲突".to_string(),
                                None,
                                self.et_draft_cfg.bind_device,
                                Message::EtBindDeviceToggled,
                            ),
                            et_switch_row(
                                "不监听本地端口 (--no-listener)".to_string(),
                                "仅主动连接引导节点".to_string(),
                                None,
                                self.et_draft_cfg.no_listener,
                                Message::EtNoListenerToggled,
                            ),
                            et_switch_row(
                                "启用魔法 DNS (--accept-dns)".to_string(),
                                "可用主机名互访，会修改系统 DNS 设置".to_string(),
                                Some(("系统 DNS", th::c().status_relay_soft, th::c().status_relay)),
                                self.et_draft_cfg.accept_dns,
                                Message::EtAcceptDnsToggled,
                            ),
                        ]
                        .spacing(8)
                        .width(Length::Fill),
                    ]
                    .spacing(10),
                    row![
                        column![
                            text("自定义虚拟网卡名 (--dev-name)")
                                .size(11)
                                .color(th::c().text_muted),
                            text_input("留空自动生成", &self.et_draft_cfg.dev_name)
                                .on_input(Message::EtDevNameChanged)
                                .padding([6, 10])
                                .size(12)
                                .style(th::input_style),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                        column![
                            text(format!("MTU 大小：{}", self.et_draft_cfg.mtu))
                                .size(11)
                                .color(th::c().text_muted),
                            slider(1200..=1500, self.et_draft_cfg.mtu, Message::EtMtuChanged),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                        column![
                            text("SOCKS5 本地端口 (--socks5)")
                                .size(11)
                                .color(th::c().text_muted),
                            text_input("留空关闭，如 1080", &socks_text)
                                .on_input(Message::EtSocks5PortChanged)
                                .padding([6, 10])
                                .size(12)
                                .font(th::MONO_FONT)
                                .style(th::input_style),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                    ]
                    .spacing(12),
                ]
                .spacing(10),
            );

            if self.et_draft_cfg.multi_thread {
                g4_col = g4_col.push(
                    column![
                        text(format!(
                            "多线程数量：{}（<=2 时使用内核默认值）",
                            self.et_draft_cfg.multi_thread_count
                        ))
                        .size(11)
                        .color(th::c().text_muted),
                        slider(
                            2..=16,
                            self.et_draft_cfg.multi_thread_count,
                            Message::EtMultiThreadCountChanged
                        )
                        .width(320),
                    ]
                    .spacing(4),
                );
            }

            if !self.et_draft_cfg.no_listener {
                g4_col = g4_col.push(
                    column![
                        text("自定义监听器 (-l)").size(11).color(th::c().text_muted),
                        row![
                            text_input("tcp://0.0.0.0:11010", &self.et_new_listener)
                                .on_input(Message::EtNewListenerChanged)
                                .on_submit(Message::EtAddListener)
                                .padding([6, 10])
                                .size(12)
                                .font(th::MONO_FONT)
                                .style(th::input_style),
                            button(text("+ 添加").size(12))
                                .padding([6, 12])
                                .style(th::btn_secondary(false))
                                .on_press(Message::EtAddListener),
                        ]
                        .spacing(8),
                        listener_chips,
                    ]
                    .spacing(4),
                );
            }

            g4_col = g4_col.push(
                column![
                    text("追加子网代理 (-n，支持 src->dst)")
                        .size(11)
                        .color(th::c().text_muted),
                    row![
                        text_input("192.168.1.0/24", &self.et_new_subnet)
                            .on_input(Message::EtNewSubnetChanged)
                            .on_submit(Message::EtAddSubnet)
                            .padding([6, 10])
                            .size(12)
                            .font(th::MONO_FONT)
                            .style(th::input_style),
                        button(text("+ 添加").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::EtAddSubnet),
                    ]
                    .spacing(8),
                    subnet_chips,
                ]
                .spacing(4),
            );

            g4_col = g4_col.push(
                column![
                    text("追加端口转发规则 (--port-forward)")
                        .size(11)
                        .color(th::c().text_muted),
                    row![
                        pick_list(
                            pf_proto_opts,
                            Some(self.et_new_pf_proto.clone()),
                            Message::EtNewPfProtoChanged,
                        )
                        .width(80)
                        .padding([6, 8])
                        .text_size(12),
                        text_input("本地如 127.0.0.1:25565", &self.et_new_pf_local)
                            .on_input(Message::EtNewPfLocalChanged)
                            .padding([6, 10])
                            .size(12)
                            .font(th::MONO_FONT)
                            .style(th::input_style),
                        text_input("目标如 10.144.20.3:25565", &self.et_new_pf_remote)
                            .on_input(Message::EtNewPfRemoteChanged)
                            .padding([6, 10])
                            .size(12)
                            .font(th::MONO_FONT)
                            .style(th::input_style),
                        button(text("+ 添加规则").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::EtAddPortForward),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    pf_list_col,
                ]
                .spacing(6),
            );
        }
        col = col.push(
            container(g4_col)
                .padding(14)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Group 5: Core binary, logging & tools (collapsible)
        let mut g5_col = column![button(
            row![
                text(if self.et_sec_tools_open { "▾" } else { "▸" })
                    .size(13)
                    .color(th::c().text_muted),
                text("5. 内核路径、日志与工具")
                    .size(13)
                    .color(th::c().text_primary),
                text(format!(
                    "自定义 easytier-core · 日志 {} · 预览 TOML / 脱敏参数 · 恢复默认",
                    self.et_draft_cfg.console_log_level
                ))
                .size(11)
                .color(th::c().text_muted),
                container("").width(Length::Fill),
                pill("工具区", th::c().bg_recessed, th::c().text_secondary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([4, 2])
        .width(Length::Fill)
        .style(th::btn_channel(false))
        .on_press(Message::EtToggleSecTools)]
        .spacing(10);

        if self.et_sec_tools_open {
            let log_opts: Vec<String> = SUPPORTED_LOG_LEVELS.iter().map(|s| s.to_string()).collect();
            g5_col = g5_col.push(
                column![
                    text("自定义 easytier-core 路径（留空自动探测，便于自行替换 LGPL-3.0 内核）")
                        .size(11)
                        .color(th::c().text_muted),
                    row![
                        text_input("自动探测随包/插件目录内核", &self.et_draft_cfg.custom_binary_path)
                            .on_input(Message::EtCustomBinaryChanged)
                            .padding([6, 10])
                            .size(12)
                            .font(th::MONO_FONT)
                            .style(th::input_style),
                        button(text("选择文件").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::EtPickCustomBinary),
                        button(text("清空").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::EtCustomBinaryChanged(String::new())),
                    ]
                    .spacing(8),
                    column![
                        text("控制台日志级别 (--console-log-level)")
                            .size(11)
                            .color(th::c().text_muted),
                        pick_list(
                            log_opts,
                            Some(self.et_draft_cfg.console_log_level.clone()),
                            Message::EtLogLevelChanged,
                        )
                        .width(200)
                        .padding([6, 10])
                        .text_size(12),
                    ]
                    .spacing(4),
                    row![
                        button(text("预览启动参数（脱敏）").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::EtPreviewCliArgs),
                        button(text("预览 easytier.toml").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::ExportGameLanToml),
                        button(text("恢复默认").size(12))
                            .padding([6, 12])
                            .style(th::btn_danger)
                            .on_press(Message::EtResetConfig),
                    ]
                    .spacing(8),
                ]
                .spacing(10),
            );
            if !self.et_cli_preview.is_empty() {
                g5_col = g5_col.push(
                    container(
                        text(&self.et_cli_preview)
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().status_p2p),
                    )
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0)),
                );
            }
            if !self.game_toml.is_empty() {
                g5_col = g5_col.push(
                    container(
                        text(&self.game_toml)
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_primary),
                    )
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0)),
                );
            }
        }
        col = col.push(
            container(g5_col)
                .padding(14)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Validation errors / warnings
        if let Some(err) = &self.et_cfg_error {
            col = col.push(
                container(text(format!("校验错误：{err}")).size(12).color(th::c().status_danger))
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 8.0)),
            );
        }
        if !self.et_cfg_warnings.is_empty() {
            col = col.push(
                container(
                    text(self.et_cfg_warnings.join(" · "))
                        .size(11)
                        .color(th::c().status_relay),
                )
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 8.0)),
            );
        }

        // Floating unsaved changes bar
        if self.et_draft_cfg != self.et_saved_cfg {
            let mut bar_btns = row![
                button(text("放弃修改").size(12))
                    .padding([6, 12])
                    .style(th::btn_secondary(false))
                    .on_press(Message::EtDiscardConfig),
                button(text("保存配置").size(12))
                    .padding([6, 12])
                    .style(th::btn_secondary(true))
                    .on_press(Message::EtSaveConfig { restart: false }),
            ]
            .spacing(8);
            if self.easytier_status.game_lan.running {
                bar_btns = bar_btns.push(
                    button(text("保存并重启联机").size(12))
                        .padding([6, 14])
                        .style(th::btn_primary)
                        .on_press(Message::EtSaveConfig { restart: true }),
                );
            }
            col = col.push(
                container(
                    row![
                        text("有未保存的 EasyTier 配置更改（保存后不影响语音 P2P 的 TUN/加密锁定）")
                            .size(12)
                            .color(th::c().text_secondary),
                        container("").width(Length::Fill),
                        bar_btns,
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                )
                .padding([10, 14])
                .width(Length::Fill)
                .style(th::popover_style),
            );
        }

        col.into()
    }

    fn handle_host_events(&mut self) -> Vec<Task<Message>> {
        let events = self.plugin_host.drain_events();
        if events.is_empty() {
            return Vec::new();
        }
        let mut tasks = Vec::new();
        let mut need_refresh_snapshots = false;
        let mut need_refresh_easytier = false;

        for ev in events {
            match ev {
                HostEvent::UiUpdated { plugin_id, slot } => {
                    if plugin_id == EASYTIER_PLUGIN_ID {
                        need_refresh_easytier = true;
                    }
                    let snaps = self.plugin_host.snapshots();
                    if let Some(snap) = snaps.iter().find(|s| s.id == plugin_id) {
                        if let Some(nodes) = snap.ui_specs.get(&slot) {
                            self.plugin_ui_drafts.prune_missing(&plugin_id, slot, nodes);
                        } else {
                            self.plugin_ui_drafts.clear_slot(&plugin_id, slot);
                        }
                    } else {
                        self.plugin_ui_drafts.clear_slot(&plugin_id, slot);
                    }
                    self.plugin_snapshots = snaps;
                    need_refresh_snapshots = false;
                }
                HostEvent::PluginCrashed { plugin_id, error } => {
                    self.plugin_ui_drafts.clear_plugin(&plugin_id);
                    self.plugin_textures
                        .retain(|(pid, _), _| pid != &plugin_id);
                    need_refresh_snapshots = true;
                    if plugin_id == EASYTIER_PLUGIN_ID {
                        need_refresh_easytier = true;
                    }
                    if plugin_id == SCREENSHARE_PLUGIN_ID {
                        self.plugin_host.set_media_video_sink(None);
                        self.plugin_host.set_media_audio_sink(None);
                        if let Some(sfu) = &self.sfu {
                            sfu.unpublish_screen_video();
                            sfu.unpublish_screen_audio();
                        }
                    }
                    self.notice = Some(format!("插件 {plugin_id} 异常退出：{error}"));
                }
                HostEvent::ShmFrameReady { plugin_id, frame } => {
                    let key = (plugin_id.clone(), frame.canvas_id.clone());
                    let stale = self
                        .plugin_textures
                        .get(&key)
                        .map(|(cached_shm, seq, _)| {
                            *cached_shm == frame.shm_name && *seq >= frame.seq
                        })
                        .unwrap_or(false);
                    if !stale {
                        if let Ok(Some(snap)) = self
                            .plugin_host
                            .read_shm_frame_rgba(&plugin_id, &frame.canvas_id)
                        {
                            let handle =
                                image::Handle::from_rgba(snap.width, snap.height, snap.rgba);
                            self.plugin_textures
                                .insert(key, (frame.shm_name.clone(), snap.seq, handle));
                        }
                    }
                }
                HostEvent::CapabilitiesChanged { capabilities } => {
                    need_refresh_snapshots = true;
                    need_refresh_easytier = true;
                    let has_mesh = capabilities.iter().any(|c| c == CAP_MESH_EASYTIER);
                    let prev_has_mesh = self.last_has_mesh_easytier;
                    self.last_has_mesh_easytier = has_mesh;
                    if let Some(ws) = &self.ws {
                        ws.send_capabilities_update(capabilities.clone());
                    }
                    if !has_mesh && prev_has_mesh && self.joined_voice_id.is_some() {
                        self.fallback_to_sfu_local();
                        if let (Some(ws), Some(ch_id)) = (&self.ws, &self.joined_voice_id) {
                            ws.send_transport_status(ch_id, "sfu", 0);
                        }
                        self.notice =
                            Some("EasyTier 插件已停用/异常退出，已无缝回落至 SFU 中转".to_string());
                    } else if has_mesh
                        && !prev_has_mesh
                        && !self.privacy_relay_only
                        && self.joined_voice_id.is_some()
                    {
                        if let (Some(ws), Some(ch_id)) = (&self.ws, &self.joined_voice_id) {
                            ws.send_request_transport(
                                ch_id,
                                Some("auto"),
                                self.privacy_relay_only,
                            );
                        }
                    }
                }
                HostEvent::HostAction {
                    plugin_id,
                    action,
                    value,
                } => match action.as_str() {
                    "open_game_lan" => {
                        self.center_tab = CenterTab::GameLan;
                        self.game_lan_tab = GameLanSubTab::Console;
                        tasks.push(self.refresh_easytier_task());
                    }
                    "open_easytier_config" => {
                        self.center_tab = CenterTab::GameLan;
                        self.game_lan_tab = GameLanSubTab::Config;
                        let host = self.plugin_host.clone();
                        tasks.push(Task::perform(
                            async move { host.easytier_get_config().await },
                            Message::EtConfigLoaded,
                        ));
                    }
                    "start_game_lan" => {
                        self.center_tab = CenterTab::GameLan;
                        self.game_lan_tab = GameLanSubTab::Console;
                        tasks.push(Task::done(Message::StartGameLanTun));
                    }
                    "stop_voice" => {
                        self.fallback_to_sfu_local();
                        if let (Some(ws), Some(ch_id)) = (&self.ws, &self.joined_voice_id) {
                            ws.send_transport_status(ch_id, "sfu", 0);
                        }
                        tasks.push(self.stop_voice_easytier_task());
                    }
                    "stop_game_lan" => {
                        let host = self.plugin_host.clone();
                        tasks.push(Task::perform(
                            async move { host.easytier_stop_game_lan().await },
                            Message::GameLanStatusUpdated,
                        ));
                    }
                    "refresh_status" => {
                        tasks.push(self.refresh_easytier_task());
                    }
                    "screenshare_started" if plugin_id == SCREENSHARE_PLUGIN_ID => {
                        let codec = value
                            .get("codec")
                            .and_then(|v| serde_json::from_value::<VideoCodecId>(v.clone()).ok())
                            .unwrap_or(VideoCodecId::Vp8);
                        let include_audio = value
                            .get("includeAudio")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        self.attach_screenshare_sfu_sinks();
                        if let Some(sfu) = &self.sfu {
                            if sfu.media_screen_enabled() {
                                let uid = self
                                    .user
                                    .as_ref()
                                    .map(|u| u.id.as_str())
                                    .unwrap_or("local");
                                sfu.publish_screen_video(codec, uid);
                                if include_audio {
                                    sfu.publish_screen_audio(uid);
                                }
                            }
                        }
                    }
                    "screenshare_stopped" if plugin_id == SCREENSHARE_PLUGIN_ID => {
                        self.plugin_textures
                            .retain(|(pid, _), _| pid != SCREENSHARE_PLUGIN_ID);
                        self.plugin_host.set_media_video_sink(None);
                        self.plugin_host.set_media_audio_sink(None);
                        if let Some(sfu) = &self.sfu {
                            sfu.unpublish_screen_video();
                            sfu.unpublish_screen_audio();
                        }
                    }
                    "message.send" => match extract_plugin_message_send(
                        &value,
                        self.active_channel_id.as_deref(),
                        MAX_MESSAGE_BYTES,
                    ) {
                        Ok(req) => {
                            let server_url = self.server_url.trim().to_string();
                            let token = self.access_token.trim().to_string();
                            if server_url.is_empty() || token.is_empty() {
                                let msg = format!(
                                    "插件 {plugin_id} 发送消息失败：当前未登录或缺少服务器地址"
                                );
                                eprintln!("[plugin:{plugin_id}] {msg}");
                                self.notice = Some(msg);
                            } else {
                                tasks.push(Task::perform(
                                    api_client::send_message(
                                        server_url,
                                        token,
                                        req.channel_id,
                                        req.content,
                                        Vec::new(),
                                    ),
                                    Message::MessageSent,
                                ));
                            }
                        }
                        Err(reason) => {
                            let msg = format!("插件 {plugin_id} 发送消息被拒绝：{reason}");
                            eprintln!("[plugin:{plugin_id}] {msg}");
                            self.notice = Some(msg);
                        }
                    },
                    _ => {}
                },
            }
        }

        if need_refresh_snapshots {
            self.plugin_snapshots = self.plugin_host.snapshots();
        }
        if need_refresh_easytier {
            self.easytier_status = self.plugin_host.easytier_cached_status();
        }
        self.center_tab = resolve_center_tab_fallback(
            self.center_tab,
            has_workspace_custom_tab(&self.plugin_snapshots),
        );
        tasks
    }

    fn attach_screenshare_sfu_sinks(&self) {
        let Some(sfu) = &self.sfu else {
            return;
        };
        if !sfu.media_screen_enabled() {
            return;
        }
        let (vid_tx, mut vid_rx) = mpsc::channel(32);
        let (aud_tx, mut aud_rx) = mpsc::channel(32);
        self.plugin_host.set_media_video_sink(Some(vid_tx));
        self.plugin_host.set_media_audio_sink(Some(aud_tx));
        let media_sender = sfu.screen_media_sender();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    v = vid_rx.recv() => match v {
                        Some((pid, frame)) if pid == SCREENSHARE_PLUGIN_ID => {
                            media_sender.push_video(frame.payload, Duration::from_millis(66));
                        }
                        Some(_) => {}
                        None => break,
                    },
                    a = aud_rx.recv() => match a {
                        Some((pid, frame)) if pid == SCREENSHARE_PLUGIN_ID => {
                            media_sender.push_audio(frame.payload, Duration::from_millis(20));
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        });
    }

    fn teardown_voice_media(&mut self) -> Task<Message> {
        if let Some(stop) = self.mic_fanout_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.route_to_p2p.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.p2p_mic_tx_slot.lock() {
            *slot = None;
        }
        self.p2p = None;
        self.p2p_status = P2PBridgeStatus::default();
        self.active_mixer = None;
        self.plugin_host.set_media_video_sink(None);
        self.plugin_host.set_media_audio_sink(None);
        self.sfu = None;
        self.room_media_streams.clear();
        self.active_mesh_ticket = None;
        self.active_transport = "sfu".to_string();
        self.active_rtt_ms = None;
        self.force_sfu_by_server = false;
        self.adaptive_tier_cap = None;
        self.adaptive_high_rtt_count = 0;
        self.adaptive_good_count = 0;
        self.adaptive_last_lost = 0;
        self.ptt_held = false;
        self.speaking_user_ids.clear();
        self.runtime.native_audio_clear_plugin_audio();
        // Game LAN lifecycle is manually controlled; leaving voice never stops Game LAN.
        Task::none()
    }

    fn channel_audio_cap(&self) -> AudioTier {
        let ch = self
            .joined_voice_id
            .as_deref()
            .and_then(|id| self.channels.iter().find(|c| c.id == id))
            .or_else(|| self.active_channel());
        ch.map(|c| AudioTier::from_profile(&c.audio_profile))
            .unwrap_or(AudioTier::Voice)
    }

    fn effective_audio_tier(&self) -> AudioTier {
        let a_cap = if self.adaptive_bitrate {
            self.adaptive_tier_cap
        } else {
            None
        };
        self.send_bitrate_pref
            .resolve(self.channel_audio_cap(), a_cap)
    }

    fn send_voice_state_now(&self) {
        if let (Some(ws), Some(ch)) = (&self.ws, &self.joined_voice_id) {
            let tier = self.effective_audio_tier();
            ws.send_voice_state_with_bitrate(
                ch,
                self.muted,
                self.deafened,
                tier.as_str(),
                tier.bitrate_kbps(),
            );
        }
    }

    fn apply_effective_audio_tier(&mut self) {
        let tier = self.effective_audio_tier();
        if let Some(sfu) = &self.sfu {
            sfu.set_audio_tier(tier);
        }
        if let Some(p2p) = &self.p2p {
            p2p.set_audio_tier(tier);
        }
        self.sync_native_audio_if_active();
        self.send_voice_state_now();
    }

    fn start_voice_media(
        &mut self,
        channel_id: String,
        ice_servers: Vec<IceServerConfig>,
        initial_transport: String,
        mesh_ticket: Option<MeshTicketInput>,
    ) -> Task<Message> {
        let tasks = vec![self.teardown_voice_media()];
        self.native_test_on = false;
        if self.joined_voice_id.as_deref() != Some(channel_id.as_str())
            && !self.easytier_status.game_lan.running
        {
            self.game_ticket = None;
        }
        self.joined_voice_id = Some(channel_id.clone());
        self.active_ice_servers = ice_servers.clone();
        self.active_mesh_ticket = mesh_ticket;
        self.active_transport = initial_transport;
        let initial_tier = self.effective_audio_tier();

        if self.ptt_enabled {
            self.muted = true;
        }

        match self
            .runtime
            .native_audio_start_call(self.build_native_audio_cfg(false))
        {
            Ok((metrics, mut mic_rx, mixer)) => {
                self.native_metrics = metrics;
                self.runtime.native_audio_set_muted(self.muted);
                self.runtime.native_audio_set_deafened(self.deafened);
                self.runtime.native_audio_play_cue(AudioCue::Join);

                // Fan out mic frames between SFU (default) and optional Game LAN P2P bridge seamlessly.
                let (sfu_tx, sfu_rx) = mpsc::unbounded_channel::<[f32; FRAME_SAMPLES]>();
                let p2p_slot = Arc::new(StdMutex::new(None::<mpsc::UnboundedSender<[f32; FRAME_SAMPLES]>>));
                let p2p_slot_clone = Arc::clone(&p2p_slot);
                let route_flag = Arc::new(AtomicBool::new(false));
                let fanout_stop = Arc::new(AtomicBool::new(false));
                let route_clone = Arc::clone(&route_flag);
                let stop_clone = Arc::clone(&fanout_stop);

                tokio::spawn(async move {
                    while !stop_clone.load(Ordering::Relaxed) {
                        let Some(frame) = mic_rx.recv().await else {
                            break;
                        };
                        if route_clone.load(Ordering::Relaxed) {
                            let tx = p2p_slot_clone.lock().ok().and_then(|g| g.clone());
                            if let Some(p2p_tx) = tx {
                                let _ = p2p_tx.send(frame);
                                continue;
                            }
                        }
                        let _ = sfu_tx.send(frame);
                    }
                });
                self.route_to_p2p = Arc::clone(&route_flag);
                self.p2p_mic_tx_slot = p2p_slot;
                self.active_mixer = Some(Arc::clone(&mixer));
                self.mic_fanout_stop = Some(fanout_stop);

                if let Some(ws) = &self.ws {
                    let enable_media_screen = self.plugin_host.has_capability(CAP_MEDIA_SCREEN);
                    let handle = SfuClientHandle::connect_with_options(
                        channel_id.clone(),
                        ice_servers,
                        ws.signal_sender(),
                        sfu_rx,
                        Arc::clone(&mixer),
                        initial_tier,
                        SfuClientOptions {
                            enable_media_screen,
                            screen_video_tx: None,
                        },
                    );
                    self.sfu = Some(handle);
                    if enable_media_screen {
                        self.attach_screenshare_sfu_sinks();
                    }
                }

                // Voice P2P attaches solely to the single Game LAN easytier-core session (never spawns a second one).
                self.sync_voice_p2p_with_game_lan();
                self.send_voice_state_now();
            }
            Err(e) => {
                self.notice = Some(format!("原生麦克风/扬声器启动失败：{e}"));
            }
        }
        Task::batch(tasks)
    }

    fn build_native_audio_cfg(&self, loopback: bool) -> NativeAudioConfig {
        let is_music = self.effective_audio_tier().is_music();
        NativeAudioConfig {
            noise_mode: self.noise_mode.to_dsp(),
            high_pass_hz: if self.high_pass_on { 80.0 } else { 0.0 },
            gate_enabled: self.gate_enabled,
            vad_threshold: self.vad_threshold,
            hangover_ms: 250,
            music_bypass: is_music,
            loopback,
            input_device_id: self.selected_input.id.clone(),
            output_device_id: self.selected_output.id.clone(),
        }
    }

    fn sync_native_audio_if_active(&mut self) {
        if self.native_test_on || self.joined_voice_id.is_some() {
            if let Ok(m) = self
                .runtime
                .native_audio_update(self.build_native_audio_cfg(self.native_test_on))
            {
                self.native_metrics = m;
            }
        }
    }

    fn is_member_speaking(&self, user_id: &str) -> bool {
        if self.speaking_user_ids.iter().any(|id| id == user_id) {
            return true;
        }
        let is_self = self.user.as_ref().map(|u| u.id.as_str()) == Some(user_id);
        is_self
            && self.joined_voice_id.is_some()
            && !self.muted
            && !self.deafened
            && self.native_metrics.rms_level > 0.08
            && self.native_metrics.vad_prob > 0.30
    }

    fn is_admin(&self) -> bool {
        self.user
            .as_ref()
            .map(|u| u.role == "owner" || u.role == "admin")
            .unwrap_or(false)
    }

    fn is_moderator(&self) -> bool {
        self.user
            .as_ref()
            .map(|u| matches!(u.role.as_str(), "owner" | "admin" | "moderator"))
            .unwrap_or(false)
    }

    fn load_edit_channel_draft(&mut self, ch: &Channel) {
        self.edit_ch_id = Some(ch.id.clone());
        self.edit_ch_tab = ChannelSettingsTab::Overview;
        self.edit_ch_name = ch.name.clone();
        self.edit_ch_pos = ch.position.to_string();
        self.edit_ch_mode = if ch.transport_mode.is_empty() {
            "auto".to_string()
        } else {
            ch.transport_mode.clone()
        };
        self.edit_ch_p2p_max = ch.p2p_max_peers.clamp(2, 16);
        self.edit_ch_limit = ch.user_limit;
        self.edit_ch_audio = if ch.audio_profile.is_empty() {
            "voice".to_string()
        } else {
            ch.audio_profile.clone()
        };
        self.edit_ch_error = None;
        self.edit_ch_saving = false;
        self.edit_ch_confirm_delete = false;
        self.edit_ch_pwd_open = false;
        self.edit_ch_pwd_input.clear();
        self.edit_ch_pwd_visible = false;
        self.edit_ch_pwd_error = None;
    }

    fn active_channel(&self) -> Option<&Channel> {
        let id = self.active_channel_id.as_deref()?;
        self.channels.iter().find(|c| c.id == id)
    }

    fn transport_label(&self) -> (&str, iced::Color, iced::Color) {
        match self.active_transport.as_str() {
            "p2p_direct" | "p2p" => ("P2P 直连", th::c().status_p2p, th::c().status_p2p_soft),
            "p2p_relayed" => ("EasyTier 中继", th::c().status_relay, th::c().status_relay_soft),
            _ => ("Server SFU", th::c().accent_sfu, th::c().accent_sfu_soft),
        }
    }

    fn overlay_visible_members(&self) -> Vec<&VoiceMemberState> {
        let Some(members) = self
            .joined_voice_id
            .as_deref()
            .and_then(|id| self.voice_states.get(id))
        else {
            return Vec::new();
        };
        let max_n = self.overlay_max_members.clamp(2, 16) as usize;
        members
            .iter()
            .filter(|m| !self.overlay_speaking_only || self.is_member_speaking(&m.user_id))
            .take(max_n)
            .collect()
    }

    fn overlay_target_height(&self) -> f32 {
        let rows = self.overlay_visible_members().len();
        let preview_rows = if rows == 0 && !self.overlay_locked && self.joined_voice_id.is_none() {
            2
        } else {
            rows
        };
        let has_placeholder = preview_rows == 0 && (self.joined_voice_id.is_none() || !self.overlay_speaking_only);
        let has_plugin_badges = !self
            .plugin_host
            .ui_nodes_for_slot(PluginSlot::OverlayBadge)
            .is_empty();
        overlay::compute_overlay_height_with_badges(
            preview_rows,
            self.overlay_show_header,
            !self.overlay_locked,
            has_placeholder,
            has_plugin_badges,
        )
    }

    fn overlay_should_show(&self) -> bool {
        self.user.is_some()
            && self.overlay_enabled
            && (!self.overlay_auto_voice_only
                || self.joined_voice_id.is_some()
                || !self.overlay_locked)
    }

    fn sync_overlay_window(&mut self) -> Task<Message> {
        let should_show = self.overlay_should_show();
        if should_show {
            let target_h = self.overlay_target_height();
            if let Some(oid) = self.overlay_window_id {
                if (target_h - self.overlay_last_height).abs() >= 2.0 {
                    self.overlay_last_height = target_h;
                    let mut tasks = vec![window::resize(
                        oid,
                        Size::new(overlay::OVERLAY_WIDTH, target_h),
                    )];
                    if matches!(
                        self.overlay_anchor,
                        OverlayAnchor::BottomLeft | OverlayAnchor::BottomRight
                    ) {
                        let (x, y) = overlay::compute_anchor_position(
                            self.overlay_anchor,
                            self.overlay_monitor_size.width,
                            self.overlay_monitor_size.height,
                            overlay::OVERLAY_WIDTH,
                            target_h,
                            self.overlay_x,
                            self.overlay_y,
                            overlay::OVERLAY_MARGIN,
                        );
                        tasks.push(window::move_to(oid, Point::new(x, y)));
                    }
                    return Task::batch(tasks);
                }
                Task::none()
            } else {
                let (x, y) = overlay::compute_anchor_position(
                    self.overlay_anchor,
                    self.overlay_monitor_size.width,
                    self.overlay_monitor_size.height,
                    overlay::OVERLAY_WIDTH,
                    target_h,
                    self.overlay_x,
                    self.overlay_y,
                    overlay::OVERLAY_MARGIN,
                );
                let mut settings = window::Settings {
                    size: Size::new(overlay::OVERLAY_WIDTH, target_h),
                    position: window::Position::Specific(Point::new(x, y)),
                    resizable: false,
                    closeable: true,
                    minimizable: false,
                    decorations: false,
                    transparent: true,
                    level: window::Level::AlwaysOnTop,
                    exit_on_close_request: false,
                    ..Default::default()
                };
                #[cfg(target_os = "windows")]
                {
                    settings.platform_specific.skip_taskbar = true;
                    settings.platform_specific.undecorated_shadow = false;
                    settings.platform_specific.drag_and_drop = false;
                }
                let (oid, open_task) = window::open(settings);
                self.overlay_window_id = Some(oid);
                self.overlay_raw_hwnd = None;
                self.overlay_last_height = target_h;
                open_task.map(Message::OverlayWindowOpened)
            }
        } else if let Some(oid) = self.overlay_window_id.take() {
            self.overlay_raw_hwnd = None;
            window::close(oid)
        } else {
            Task::none()
        }
    }

    fn apply_overlay_lock_state(&mut self, locked: bool) -> Task<Message> {
        self.overlay_locked = locked;
        self.persist_config();
        let mut tasks = Vec::new();
        if let Some(oid) = self.overlay_window_id {
            if locked {
                tasks.push(window::enable_mouse_passthrough(oid));
            } else {
                tasks.push(window::disable_mouse_passthrough(oid));
            }
            if let Some(hwnd) = self.overlay_raw_hwnd {
                overlay::apply_win32_overlay_style(hwnd, locked);
            }
        }
        tasks.push(self.sync_overlay_window());
        Task::batch(tasks)
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::WindowOpened(id) => {
                if id.is_some() {
                    self.main_window_id = id;
                }
                Task::none()
            }
            Message::OverlayWindowOpened(oid) => {
                if self.overlay_window_id != Some(oid) {
                    return Task::none();
                }
                let pass_task = if self.overlay_locked {
                    window::enable_mouse_passthrough(oid)
                } else {
                    window::disable_mouse_passthrough(oid)
                };
                Task::batch([
                    pass_task,
                    window::raw_id::<Message>(oid).map(Message::OverlayRawIdReady),
                    window::monitor_size(oid).map(Message::OverlayMonitorSize),
                ])
            }
            Message::OverlayRawIdReady(hwnd) => {
                self.overlay_raw_hwnd = Some(hwnd);
                overlay::apply_win32_overlay_style(hwnd, self.overlay_locked);
                Task::none()
            }
            Message::OverlayMonitorSize(Some(sz)) => {
                self.overlay_monitor_size = sz;
                if let Some(oid) = self.overlay_window_id {
                    if self.overlay_anchor != OverlayAnchor::Custom {
                        let (x, y) = overlay::compute_anchor_position(
                            self.overlay_anchor,
                            sz.width,
                            sz.height,
                            overlay::OVERLAY_WIDTH,
                            self.overlay_last_height,
                            self.overlay_x,
                            self.overlay_y,
                            overlay::OVERLAY_MARGIN,
                        );
                        return window::move_to(oid, Point::new(x, y));
                    }
                }
                Task::none()
            }
            Message::OverlayMonitorSize(None) => Task::none(),
            Message::WindowCloseRequested(id) => {
                if self.overlay_window_id == Some(id) {
                    self.overlay_window_id = None;
                    self.overlay_raw_hwnd = None;
                    self.overlay_enabled = false;
                    let _ = self.runtime.set_overlay_enabled(false);
                    self.persist_config();
                    return window::close(id);
                }
                if self.close_to_tray && self.joined_voice_id.is_some() {
                    window::minimize(id, true)
                } else {
                    self.persist_config();
                    let _ = self.teardown_voice_media();
                    let _ = self.runtime.native_audio_stop();
                    self.web_ext_mgr.close_all(ClosingReason::HostShutdown);
                    self.open_web_ext_ids.clear();
                    self.plugin_host.stop_all();
                    iced::exit()
                }
            }
            Message::WindowClosed(id) => {
                if self.overlay_window_id == Some(id) {
                    self.overlay_window_id = None;
                    self.overlay_raw_hwnd = None;
                } else if self.main_window_id == Some(id) {
                    return iced::exit();
                }
                Task::none()
            }
            Message::WindowMoved(id, pos) => {
                if self.overlay_window_id == Some(id) && !self.overlay_locked {
                    self.overlay_anchor = OverlayAnchor::Custom;
                    self.overlay_x = pos.x;
                    self.overlay_y = pos.y;
                }
                Task::none()
            }
            Message::QuitApp => {
                self.persist_config();
                let _ = self.teardown_voice_media();
                let _ = self.runtime.native_audio_stop();
                self.web_ext_mgr.close_all(ClosingReason::HostShutdown);
                self.open_web_ext_ids.clear();
                self.plugin_host.stop_all();
                iced::exit()
            }
            Message::Tick => {
                if let Some(close_at) = self.popover_close_at {
                    if Instant::now() >= close_at
                        && self.hover_trigger.is_none()
                        && !self.hover_popover
                    {
                        self.active_popover = None;
                        self.popover_close_at = None;
                    }
                }
                if self.native_test_on || self.joined_voice_id.is_some() {
                    self.native_metrics = self.runtime.native_audio_metrics();
                }

                // Sample RMS level history for live Canvas audio spectrum meter.
                if self.native_metrics.active {
                    self.rms_history
                        .push_back(self.native_metrics.rms_level.clamp(0.0, 1.0));
                } else {
                    let prev = self.rms_history.back().copied().unwrap_or(0.0);
                    let decayed = if prev > 0.015 { prev * 0.72 } else { 0.0 };
                    self.rms_history.push_back(decayed);
                }
                while self.rms_history.len() > 48 {
                    self.rms_history.pop_front();
                }

                // Sample RTT history for topology sparkline.
                if self.joined_voice_id.is_some() {
                    if let Some(rtt) = self.active_rtt_ms {
                        if self.last_rtt_sample_at.elapsed() >= Duration::from_millis(900) {
                            self.rtt_history.push_back(rtt);
                            while self.rtt_history.len() > 60 {
                                self.rtt_history.pop_front();
                            }
                            self.last_rtt_sample_at = Instant::now();
                        }
                    }
                } else if !self.rtt_history.is_empty() {
                    self.rtt_history.clear();
                }

                // Animate Bezier packet dots on the Topology canvas.
                if self.center_tab == CenterTab::Topo {
                    self.topo_anim_phase = (self.topo_anim_phase + 0.032) % 1.0;
                }

                // Global PTT hotkey polling (works fullscreen without focus on Windows).
                if self.ptt_enabled && self.joined_voice_id.is_some() {
                    let pressed = ptt::is_ptt_key_pressed(&self.ptt_key);
                    if pressed != self.ptt_held {
                        self.ptt_held = pressed;
                        let target_muted = !pressed;
                        if self.muted != target_muted {
                            self.muted = target_muted;
                            self.runtime.native_audio_set_muted(self.muted);
                            self.runtime.native_audio_play_cue(if self.muted {
                                AudioCue::Mute
                            } else {
                                AudioCue::Unmute
                            });
                            self.send_voice_state_now();
                        }
                    }
                }

                // Global in-game overlay hotkeys (works inside borderless-fullscreen games).
                let mut overlay_hotkey_tasks: Vec<Task<Message>> = Vec::new();
                if self.user.is_some() {
                    let toggle_down = overlay::is_hotkey_pressed(&self.overlay_toggle_hotkey);
                    if toggle_down && !self.overlay_toggle_held {
                        self.overlay_enabled = !self.overlay_enabled;
                        let _ = self.runtime.set_overlay_enabled(self.overlay_enabled);
                        self.persist_config();
                        overlay_hotkey_tasks.push(self.sync_overlay_window());
                    }
                    self.overlay_toggle_held = toggle_down;

                    let lock_down = overlay::is_hotkey_pressed(&self.overlay_lock_hotkey);
                    if lock_down && !self.overlay_lock_held && self.overlay_enabled {
                        overlay_hotkey_tasks.push(self.apply_overlay_lock_state(!self.overlay_locked));
                    }
                    self.overlay_lock_held = lock_down;
                }

                // Update P2P bridge status & smooth SFU/P2P automatic routing.
                if let Some(p2p) = &self.p2p {
                    let st = p2p.status();
                    let relay = self
                        .active_mesh_ticket
                        .as_ref()
                        .map(|t| t.relay_only)
                        .unwrap_or(false)
                        || self.privacy_relay_only;
                    if st.peer_ready && !self.force_sfu_by_server && !self.privacy_relay_only {
                        self.route_to_p2p.store(true, Ordering::Relaxed);
                        self.active_transport = if relay {
                            "p2p_relayed".to_string()
                        } else {
                            "p2p_direct".to_string()
                        };
                        self.active_rtt_ms = st.rtt_ms;
                    } else if !st.peer_ready && self.route_to_p2p.load(Ordering::Relaxed) {
                        self.route_to_p2p.store(false, Ordering::Relaxed);
                        self.active_transport = "sfu".to_string();
                        self.active_rtt_ms = None;
                    }
                    self.p2p_status = st;
                }

                // Adaptive bitrate controller (optional, every 2s while in voice).
                if self.adaptive_bitrate
                    && self.joined_voice_id.is_some()
                    && self.adaptive_last_check.elapsed() >= Duration::from_secs(2)
                {
                    self.adaptive_last_check = Instant::now();
                    let lost_now = self.p2p_status.lost_packets;
                    let lost_delta = lost_now.saturating_sub(self.adaptive_last_lost);
                    self.adaptive_last_lost = lost_now;
                    let bad_link =
                        self.active_rtt_ms.map(|r| r > 220).unwrap_or(false) || lost_delta >= 5;
                    let good_link = self.active_rtt_ms.map(|r| r < 120).unwrap_or(true)
                        && lost_delta == 0;
                    let base_cap = self
                        .send_bitrate_pref
                        .resolve(self.channel_audio_cap(), None);
                    if bad_link {
                        self.adaptive_high_rtt_count += 1;
                        self.adaptive_good_count = 0;
                        if self.adaptive_high_rtt_count >= 2 {
                            self.adaptive_high_rtt_count = 0;
                            let next_cap = self.effective_audio_tier().step_down();
                            if self.adaptive_tier_cap != Some(next_cap) {
                                self.adaptive_tier_cap = Some(next_cap);
                                self.apply_effective_audio_tier();
                            }
                        }
                    } else if good_link {
                        self.adaptive_good_count += 1;
                        self.adaptive_high_rtt_count = 0;
                        if self.adaptive_good_count >= 5 {
                            self.adaptive_good_count = 0;
                            if let Some(cur_cap) = self.adaptive_tier_cap {
                                let next_up = cur_cap.step_up(base_cap);
                                self.adaptive_tier_cap = if next_up == base_cap {
                                    None
                                } else {
                                    Some(next_up)
                                };
                                self.apply_effective_audio_tier();
                            }
                        }
                    } else {
                        self.adaptive_high_rtt_count = 0;
                        self.adaptive_good_count = 0;
                    }
                }

                let mut host_tasks = self.handle_host_events();
                if self.user.is_some()
                    && !self.game_lan_busy
                    && self.plugin_host.has_capability(CAP_MESH_EASYTIER)
                    && (self.easytier_status.game_lan.running
                        || matches!(self.center_tab, CenterTab::GameLan | CenterTab::Topo)
                        || (self.center_tab == CenterTab::Settings
                            && self.settings_tab == SettingsTab::Plugins))
                    && self.easytier_last_poll.elapsed() >= Duration::from_secs(3)
                {
                    self.easytier_last_poll = Instant::now();
                    host_tasks.push(self.refresh_easytier_task());
                }
                if let Some(ws) = &self.ws {
                    let events = ws.drain_events();
                    let mut tick_tasks: Vec<Task<Message>> = Vec::new();
                    tick_tasks.append(&mut host_tasks);
                    for ev in events {
                        match ev {
                            WsEvent::Connected => self.ws_connected = true,
                            WsEvent::Disconnected => self.ws_connected = false,
                            WsEvent::Snapshot {
                                server_info,
                                me,
                                channels,
                                online_users,
                                voice_states,
                            } => {
                                if let Some(info) = server_info {
                                    let uname = me
                                        .as_ref()
                                        .map(|u| u.username.clone())
                                        .unwrap_or_else(|| self.config.last_username.clone());
                                    self.config.upsert_server(
                                        info.name.clone(),
                                        &self.server_url,
                                        &uname,
                                    );
                                    self.server_info = Some(info);
                                    tick_tasks.push(self.sync_registry_for_server_change(false));
                                }
                                if let Some(u) = me {
                                    self.user = Some(u);
                                    self.persist_config();
                                }
                                let mut channels = channels;
                                sort_channels(&mut channels);
                                let first_id = self.active_channel_id.clone().or_else(|| {
                                    channels
                                        .iter()
                                        .find(|c| c.kind == "voice")
                                        .or_else(|| channels.first())
                                        .map(|c| c.id.clone())
                                });
                                self.channels = channels;
                                self.sync_room_plugins_against_snapshot();
                                self.online_users = online_users;
                                self.voice_states = voice_states;
                                self.active_channel_id = first_id.clone();
                                self.last_reported_game_lan = (false, None, None, 0);
                                self.sync_voice_p2p_with_game_lan();
                                if let Some(ch_id) = first_id {
                                    tick_tasks.push(Task::perform(
                                        api_client::list_messages(
                                            self.server_url.clone(),
                                            self.access_token.clone(),
                                            ch_id,
                                        ),
                                        Message::MessagesLoaded,
                                    ));
                                }
                            }
                            WsEvent::PresenceUpdated {
                                user_id,
                                status,
                                user,
                            } => {
                                if status == "online" {
                                    if let Some(u) = user {
                                        for list in self.voice_states.values_mut() {
                                            for m in list.iter_mut() {
                                                if m.user_id == user_id {
                                                    m.display_name = u.display_name.clone();
                                                }
                                            }
                                        }
                                        if let Some(slot) =
                                            self.online_users.iter_mut().find(|x| x.id == user_id)
                                        {
                                            *slot = u;
                                        } else {
                                            self.online_users.push(u);
                                        }
                                    }
                                } else {
                                    self.online_users.retain(|x| x.id != user_id);
                                }
                            }
                            WsEvent::MemberJoined { channel_id, member } => {
                                let list = self.voice_states.entry(channel_id).or_default();
                                list.retain(|m| m.user_id != member.user_id);
                                list.push(member);
                                self.sync_voice_p2p_with_game_lan();
                            }
                            WsEvent::MemberLeft {
                                channel_id,
                                user_id,
                            } => {
                                self.runtime.native_audio_remove_peer(&user_id);
                                if let Some(list) = self.voice_states.get_mut(&channel_id) {
                                    list.retain(|m| m.user_id != user_id);
                                }
                                self.sync_voice_p2p_with_game_lan();
                            }
                            WsEvent::StateUpdated { member } => {
                                self.plugin_host.dispatch_wasm_event(
                                    WasmEventKind::VoiceState,
                                    serde_json::json!({
                                        "type": "voice.state",
                                        "userId": member.user_id,
                                        "displayName": member.display_name,
                                        "muted": member.muted,
                                        "deafened": member.deafened,
                                        "serverMuted": member.server_muted,
                                        "activeTransport": member.active_transport,
                                    }),
                                );
                                let is_self = self.user.as_ref().map(|u| u.id.as_str())
                                    == Some(member.user_id.as_str());
                                if is_self && member.server_muted {
                                    self.muted = true;
                                    self.runtime.native_audio_set_muted(true);
                                    self.notice = Some("你已被管理员服务端禁言。".to_string());
                                }
                                for list in self.voice_states.values_mut() {
                                    for m in list.iter_mut() {
                                        if m.user_id == member.user_id {
                                            m.muted = member.muted;
                                            m.deafened = member.deafened;
                                            m.server_muted = member.server_muted;
                                            if !member.active_transport.is_empty() {
                                                m.active_transport = member.active_transport.clone();
                                            }
                                            if member.rtt_ms.is_some() {
                                                m.rtt_ms = member.rtt_ms;
                                            }
                                            m.game_lan_active = member.game_lan_active;
                                            m.game_lan_channel_id =
                                                member.game_lan_channel_id.clone();
                                            m.virtual_ipv4 = member.virtual_ipv4.clone();
                                            m.audio_port = member.audio_port;
                                        }
                                    }
                                }
                                self.sync_voice_p2p_with_game_lan();
                            }
                            WsEvent::MessageCreated { message } => {
                                self.plugin_host.dispatch_wasm_event(
                                    WasmEventKind::MessageCreated,
                                    serde_json::json!({
                                        "type": "message.created",
                                        "channelId": message.channel_id,
                                        "messageId": message.id,
                                        "authorId": message.author_id,
                                        "authorName": message.author_display_name,
                                        "content": message.content,
                                        "createdAt": message.created_at,
                                    }),
                                );
                                if !self.open_web_ext_ids.is_empty() {
                                    let summary = MessageSummary::from(&message);
                                    self.web_ext_mgr.broadcast_event(
                                        BridgeEventKind::MessageCreated,
                                        serde_json::json!({ "message": summary }),
                                        Some(message.channel_id.as_str()),
                                    );
                                }
                                let thumb_tasks = self.enqueue_thumb_fetches(std::slice::from_ref(&message));
                                tick_tasks.extend(thumb_tasks);
                                let list = self
                                    .messages
                                    .entry(message.channel_id.clone())
                                    .or_default();
                                if !list.iter().any(|m| m.id == message.id) {
                                    list.push(message);
                                }
                            }
                            WsEvent::Speakers {
                                channel_id,
                                speaker_ids,
                            } => {
                                if self.joined_voice_id.as_deref() == Some(channel_id.as_str()) {
                                    if !self.open_web_ext_ids.is_empty()
                                        && self.speaking_user_ids != speaker_ids
                                    {
                                        self.web_ext_mgr.broadcast_event(
                                            BridgeEventKind::VoiceSpeakingChanged,
                                            serde_json::json!({
                                                "channelId": channel_id,
                                                "speakerIds": speaker_ids,
                                            }),
                                            None,
                                        );
                                    }
                                    self.speaking_user_ids = speaker_ids;
                                }
                            }
                            WsEvent::SfuAnswer { channel_id, sdp } => {
                                if let Some(sfu) = &self.sfu {
                                    if sfu.channel_id == channel_id {
                                        sfu.handle_answer(sdp);
                                    }
                                }
                            }
                            WsEvent::SfuOffer { channel_id, sdp } => {
                                if let Some(sfu) = &self.sfu {
                                    if sfu.channel_id == channel_id {
                                        sfu.handle_server_offer(sdp);
                                    }
                                }
                            }
                            WsEvent::SfuCandidate {
                                channel_id,
                                candidate,
                            } => {
                                if let Some(sfu) = &self.sfu {
                                    if sfu.channel_id == channel_id {
                                        sfu.handle_candidate(candidate);
                                    }
                                }
                            }
                            WsEvent::SfuError { message, .. } => {
                                self.notice = Some(format!("SFU 错误：{message}"));
                            }
                            WsEvent::MediaState {
                                channel_id,
                                streams,
                            } => {
                                self.room_media_streams.insert(channel_id, streams);
                            }
                            WsEvent::MediaError { message, .. } => {
                                self.notice = Some(format!("媒体信令错误：{message}"));
                            }
                            WsEvent::TransportSwitch {
                                channel_id,
                                target_transport,
                                reason,
                                ..
                            } => {
                                if self.joined_voice_id.as_deref() == Some(channel_id.as_str()) {
                                    if target_transport == "sfu" {
                                        self.force_sfu_by_server = true;
                                        self.sync_voice_p2p_with_game_lan();
                                        if let Some(ws) = &self.ws {
                                            ws.send_transport_status(&channel_id, "sfu", 0);
                                        }
                                    } else if self.plugin_host.has_capability(CAP_MESH_EASYTIER) {
                                        self.force_sfu_by_server = false;
                                        self.sync_voice_p2p_with_game_lan();
                                        self.active_transport = target_transport.clone();
                                    } else {
                                        self.fallback_to_sfu_local();
                                        if let Some(ws) = &self.ws {
                                            ws.send_transport_status(&channel_id, "sfu", 0);
                                        }
                                    }
                                    if !reason.is_empty() {
                                        self.notice = Some(format!(
                                            "传输路径已切换至 {target_transport}：{reason}"
                                        ));
                                    }
                                }
                            }
                            WsEvent::Moved {
                                to_channel_id,
                                initial_transport,
                                rtc,
                                mesh_ticket,
                            } => {
                                let ice = rtc
                                    .map(|r| r.ice_servers)
                                    .unwrap_or_else(|| self.active_ice_servers.clone());
                                self.active_channel_id = Some(to_channel_id.clone());
                                tick_tasks.push(self.start_voice_media(
                                    to_channel_id,
                                    ice,
                                    initial_transport,
                                    mesh_ticket,
                                ));
                                self.notice = Some("你已被管理员移动至新的语音频道。".to_string());
                            }
                            WsEvent::ChannelCreated { channel } => {
                                if !self.channels.iter().any(|c| c.id == channel.id) {
                                    self.channels.push(channel);
                                    sort_channels(&mut self.channels);
                                }
                            }
                            WsEvent::ChannelUpdated { channel } => {
                                let ch_id = channel.id.clone();
                                let current_rps = effective_room_plugins(&channel).to_vec();
                                if let Some(slot) =
                                    self.channels.iter_mut().find(|c| c.id == ch_id)
                                {
                                    *slot = channel;
                                } else {
                                    self.channels.push(channel);
                                }
                                sort_channels(&mut self.channels);
                                self.close_removed_room_plugins_for_channel(&ch_id, &current_rps);
                                if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                                    self.apply_effective_audio_tier();
                                }
                            }
                            WsEvent::ChannelDeleted { channel_id } => {
                                self.close_removed_room_plugins_for_channel(&channel_id, &[]);
                                self.channels.retain(|c| c.id != channel_id);
                                self.voice_states.remove(&channel_id);
                                if self.edit_ch_id.as_deref() == Some(channel_id.as_str()) {
                                    self.edit_ch_id = None;
                                    self.edit_ch_pwd_open = false;
                                }
                                if self.active_channel_id.as_deref() == Some(channel_id.as_str()) {
                                    self.active_channel_id =
                                        self.channels.first().map(|c| c.id.clone());
                                }
                                if self.joined_voice_id.as_deref() == Some(channel_id.as_str()) {
                                    self.runtime.native_audio_play_cue(AudioCue::Leave);
                                    tick_tasks.push(self.teardown_voice_media());
                                    self.joined_voice_id = None;
                                    if !self.native_test_on {
                                        self.native_metrics = self.runtime.native_audio_stop();
                                    }
                                    self.notice = Some(
                                        "当前所在的语音频道已被管理员删除，已自动断开连接。"
                                            .to_string(),
                                    );
                                }
                            }
                            WsEvent::Kicked { reason } => {
                                self.runtime.native_audio_play_cue(AudioCue::Leave);
                                tick_tasks.push(self.teardown_voice_media());
                                self.joined_voice_id = None;
                                self.native_metrics = self.runtime.native_audio_stop();
                                self.notice = Some(format!("已被移出语音频道：{reason}"));
                            }
                        }
                    }
                    overlay_hotkey_tasks.push(self.sync_overlay_window());
                    self.poll_web_ext_windows();
                    tick_tasks.extend(overlay_hotkey_tasks);
                    if !tick_tasks.is_empty() {
                        return Task::batch(tick_tasks);
                    }
                } else {
                    self.poll_web_ext_windows();
                    let mut combined = host_tasks;
                    combined.append(&mut overlay_hotkey_tasks);
                    if self.overlay_window_id.is_some() || self.overlay_should_show() {
                        combined.push(self.sync_overlay_window());
                    }
                    if !combined.is_empty() {
                        return Task::batch(combined);
                    }
                }
                if self.overlay_window_id.is_some() || self.overlay_should_show() {
                    return self.sync_overlay_window();
                }
                Task::none()
            }

            Message::ServerUrlChanged(v) => {
                self.server_url = v;
                Task::none()
            }
            Message::ProbeServer => {
                self.probing = true;
                self.auth_error = None;
                let url = SavedServer::normalized_url(&self.server_url);
                self.server_url = url.clone();
                Task::perform(
                    api_client::fetch_server_info(url),
                    Message::ServerInfoLoaded,
                )
            }
            Message::ServerInfoLoaded(res) => {
                self.probing = false;
                match res {
                    Ok(info) => {
                        if !info.allow_guest && self.auth_tab == AuthTab::Guest {
                            self.auth_tab = AuthTab::Login;
                        }
                        self.config.upsert_server(
                            info.name.clone(),
                            &self.server_url,
                            &self.username,
                        );
                        let _ = config_store::save_config(&self.config);
                        self.server_info = Some(info);
                        self.auth_error = None;
                        return self.sync_registry_for_server_change(true);
                    }
                    Err(e) => {
                        self.server_info = None;
                        self.auth_error = Some(e);
                        return self.sync_registry_for_server_change(false);
                    }
                }
            }
            Message::SwitchSavedServer(target_url) => {
                let norm = SavedServer::normalized_url(&target_url);
                if norm == SavedServer::normalized_url(&self.server_url) {
                    self.probing = true;
                    return Task::perform(
                        api_client::fetch_server_info(norm),
                        Message::ServerInfoLoaded,
                    );
                }
                // Tear down current session and switch to the selected server.
                let leave_task = if let Some(ch_id) = self.joined_voice_id.take() {
                    if !self.access_token.is_empty() {
                        Some(Task::perform(
                            api_client::leave_channel(
                                self.server_url.clone(),
                                self.access_token.clone(),
                                ch_id,
                            ),
                            |_| Message::RefreshSidecar,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _ = self.teardown_voice_media();
                self.web_ext_mgr.close_all(ClosingReason::ServerDisconnected);
                self.open_web_ext_ids.clear();
                self.open_web_ext_meta.clear();
                self.plugin_trust_modal = None;
                self.room_plugin_busy_ids.clear();
                let stop_all_task = self.stop_all_easytier_task();
                self.ws = None;
                self.ws_connected = false;
                self.user = None;
                self.access_token.clear();
                self.active_channel_id = None;
                self.channels.clear();
                self.online_users.clear();
                self.voice_states.clear();
                self.speaking_user_ids.clear();
        self.runtime.native_audio_clear_plugin_audio();
                self.messages.clear();
                self.clear_attachment_state();
                self.member_ctx_menu = None;
                self.hovered_member_key = None;
                self.edit_nick_user = None;
                self.edit_ch_id = None;
                self.edit_ch_pwd_open = false;
                self.create_ch_open = false;
                self.confirm_delete_channel_id = None;
                self.channel_ctx_menu = None;
                self.join_pwd_channel = None;
                self.native_metrics = self.runtime.native_audio_stop();
                self.native_test_on = false;

                self.server_url = norm.clone();
                if let Some(s) = self
                    .config
                    .servers
                    .iter()
                    .find(|s| SavedServer::normalized_url(&s.url) == norm)
                {
                    if !s.last_username.is_empty() {
                        self.username = s.last_username.clone();
                    }
                }
                self.config.last_server_url = norm.clone();
                self.config.refresh_token = None;
                let _ = config_store::save_config(&self.config);

                self.probing = true;
                self.server_info = None;
                self.auth_error = None;
                // Isolate registry UI state immediately when switching servers.
                self.plugin_registry_index = None;
                self.plugin_registry_stale = false;
                self.plugin_registry_stale_reason = None;
                self.plugin_registry_fetched_at = None;
                self.plugin_registry_error = None;
                self.plugin_registry_loading = false;
                self.plugin_registry_req_seq = self.plugin_registry_req_seq.wrapping_add(1);
                self.trust_key_prompt = None;
                self.plugin_v2_notice = None;
                self.plugin_registry_resolved =
                    plugin_registry::resolve_registry(None, self.plugin_developer_mode);
                let mut tasks = vec![
                    self.sync_overlay_window(),
                    stop_all_task,
                    Task::perform(
                        api_client::fetch_server_info(norm),
                        Message::ServerInfoLoaded,
                    ),
                ];
                if let Some(lt) = leave_task {
                    tasks.push(lt);
                }
                Task::batch(tasks)
            }
            Message::RemoveSavedServer(url) => {
                self.config.remove_server(&url);
                let _ = config_store::save_config(&self.config);
                Task::none()
            }
            Message::NewServerNameChanged(v) => {
                self.new_server_name = v;
                Task::none()
            }
            Message::NewServerUrlChanged(v) => {
                self.new_server_url = v;
                Task::none()
            }
            Message::AddSavedServer => {
                let norm = SavedServer::normalized_url(&self.new_server_url);
                if norm.is_empty() {
                    self.notice = Some("请输入有效的服务器地址（如 http://ip:8080）。".to_string());
                    return Task::none();
                }
                let name = if self.new_server_name.trim().is_empty() {
                    norm.clone()
                } else {
                    self.new_server_name.trim().to_string()
                };
                self.config.upsert_server(name, &norm, "");
                let _ = config_store::save_config(&self.config);
                self.new_server_name.clear();
                self.new_server_url.clear();
                self.notice = Some(format!("已保存服务器：{norm}"));
                Task::none()
            }

            Message::AuthTabChanged(tab) => {
                self.auth_tab = tab;
                self.auth_error = None;
                Task::none()
            }
            Message::UsernameChanged(v) => {
                self.username = v;
                Task::none()
            }
            Message::DisplayNameChanged(v) => {
                self.display_name = v;
                Task::none()
            }
            Message::PasswordChanged(v) => {
                self.password = v;
                Task::none()
            }
            Message::InviteCodeChanged(v) => {
                self.invite_code = v;
                Task::none()
            }
            Message::SubmitAuth => {
                if self.submitting {
                    return Task::none();
                }
                self.auth_error = None;
                let base = SavedServer::normalized_url(&self.server_url);
                self.server_url = base.clone();
                match self.auth_tab {
                    AuthTab::Guest => {
                        let name = self.display_name.trim().to_string();
                        if name.is_empty() {
                            self.auth_error = Some("请输入临时显示昵称".to_string());
                            return Task::none();
                        }
                        self.submitting = true;
                        let inv = self.invite_code.clone();
                        Task::perform(
                            api_client::guest_login(base, name, inv),
                            Message::AuthCompleted,
                        )
                    }
                    AuthTab::Login => {
                        if self.username.trim().is_empty() || self.password.is_empty() {
                            self.auth_error = Some("请输入用户名和密码".to_string());
                            return Task::none();
                        }
                        self.submitting = true;
                        Task::perform(
                            api_client::password_login(
                                base,
                                self.username.trim().to_string(),
                                self.password.clone(),
                            ),
                            Message::AuthCompleted,
                        )
                    }
                    AuthTab::Register => {
                        if self.username.trim().is_empty() || self.password.len() < 8 {
                            self.auth_error = Some("用户名不能为空且密码至少 8 位".to_string());
                            return Task::none();
                        }
                        self.submitting = true;
                        let disp = if self.display_name.trim().is_empty() {
                            self.username.trim().to_string()
                        } else {
                            self.display_name.trim().to_string()
                        };
                        Task::perform(
                            api_client::register_account(
                                base,
                                self.username.trim().to_string(),
                                disp,
                                self.password.clone(),
                                self.invite_code.clone(),
                            ),
                            Message::AuthCompleted,
                        )
                    }
                }
            }
            Message::AuthCompleted(res) => {
                self.submitting = false;
                match res {
                    Ok(auth) => {
                        self.config.upsert_server(
                            self.server_info
                                .as_ref()
                                .map(|s| s.name.clone())
                                .unwrap_or_else(|| self.server_url.clone()),
                            &self.server_url,
                            &auth.user.username,
                        );
                        self.config.refresh_token = auth.tokens.refresh_token.clone();
                        self.config.last_username = auth.user.username.clone();
                        self.config.last_display_name = auth.user.display_name.clone();
                        self.user = Some(auth.user);
                        self.access_token = auth.tokens.access_token.clone();
                        self.auth_error = None;
                        self.persist_config();
                        self.ws = Some(WsHandle::connect(
                            self.server_url.clone(),
                            auth.tokens.access_token,
                            self.privacy_relay_only,
                            self.plugin_host.active_capabilities(),
                        ));
                        self.notice = Some(
                            "已接入纯 Rust 原生界面（iced GPU 渲染 · 双模 SFU/P2P · 自动保存登录）。"
                                .to_string(),
                        );
                        return self.sync_overlay_window();
                    }
                    Err(e) => {
                        self.auth_error = Some(e);
                    }
                }
                Task::none()
            }
            Message::RefreshCompleted(res) => {
                self.submitting = false;
                match res {
                    Ok(tokens) => {
                        self.access_token = tokens.access_token.clone();
                        if let Some(rt) = tokens.refresh_token {
                            self.config.refresh_token = Some(rt);
                        }
                        // Seed temporary user so workspace opens immediately until `session.snapshot` arrives.
                        if self.user.is_none() {
                            self.user = Some(User {
                                id: String::new(),
                                username: self.config.last_username.clone(),
                                display_name: if self.config.last_display_name.is_empty() {
                                    "已恢复会话".to_string()
                                } else {
                                    self.config.last_display_name.clone()
                                },
                                role: "member".to_string(),
                                is_guest: false,
                            });
                        }
                        self.persist_config();
                        self.ws = Some(WsHandle::connect(
                            self.server_url.clone(),
                            tokens.access_token,
                            self.privacy_relay_only,
                            self.plugin_host.active_capabilities(),
                        ));
                        self.notice = Some("已使用 Refresh Token 自动恢复登录。".to_string());
                    }
                    Err(_) => {
                        self.config.refresh_token = None;
                        let _ = config_store::save_config(&self.config);
                    }
                }
                Task::none()
            }
            Message::Logout => {
                let leave_task = if let Some(ch_id) = self.joined_voice_id.take() {
                    if !self.access_token.is_empty() {
                        Some(Task::perform(
                            api_client::leave_channel(
                                self.server_url.clone(),
                                self.access_token.clone(),
                                ch_id,
                            ),
                            |_| Message::RefreshSidecar,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _ = self.teardown_voice_media();
                self.web_ext_mgr.close_all(ClosingReason::ServerDisconnected);
                self.open_web_ext_ids.clear();
                self.open_web_ext_meta.clear();
                self.plugin_trust_modal = None;
                self.room_plugin_busy_ids.clear();
                let stop_all_task = self.stop_all_easytier_task();
                self.ws = None;
                self.ws_connected = false;
                self.user = None;
                self.access_token.clear();
                self.active_channel_id = None;
                self.channels.clear();
                self.online_users.clear();
                self.voice_states.clear();
                self.speaking_user_ids.clear();
        self.runtime.native_audio_clear_plugin_audio();
                self.messages.clear();
                self.clear_attachment_state();
                self.member_ctx_menu = None;
                self.hovered_member_key = None;
                self.edit_nick_user = None;
                self.edit_ch_id = None;
                self.edit_ch_pwd_open = false;
                self.create_ch_open = false;
                self.confirm_delete_channel_id = None;
                self.channel_ctx_menu = None;
                self.join_pwd_channel = None;
                self.native_metrics = self.runtime.native_audio_stop();
                self.native_test_on = false;
                self.config.refresh_token = None;
                self.persist_config();
                let mut tasks = vec![self.sync_overlay_window(), stop_all_task];
                if let Some(lt) = leave_task {
                    tasks.push(lt);
                }
                Task::batch(tasks)
            }

            Message::SelectChannel(ch_id) => {
                self.active_channel_id = Some(ch_id.clone());
                self.center_tab = CenterTab::Voice;
                Task::perform(
                    api_client::list_messages(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                    ),
                    Message::MessagesLoaded,
                )
            }
            Message::MessagesLoaded(Ok((ch_id, list))) => {
                let tasks = self.enqueue_thumb_fetches(&list);
                self.messages.insert(ch_id, list);
                if tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(tasks)
                }
            }
            Message::MessagesLoaded(Err(_)) => Task::none(),

            Message::VoiceChannelClicked(ch_id) => {
                let is_double = matches!(
                    &self.last_voice_click,
                    Some((prev_id, t)) if prev_id == &ch_id && t.elapsed() <= Duration::from_millis(400)
                );
                self.active_channel_id = Some(ch_id.clone());
                self.center_tab = CenterTab::Voice;

                if is_double {
                    self.last_voice_click = None;
                    if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                        return Task::none();
                    }
                    if let Some(ch) = self.channels.iter().find(|c| c.id == ch_id) {
                        if ch.has_password {
                            self.join_pwd_channel = Some(ch_id);
                            self.join_pwd_input.clear();
                            self.join_pwd_error = None;
                            return Task::none();
                        }
                    }
                    Task::perform(
                        api_client::join_channel(
                            self.server_url.clone(),
                            self.access_token.clone(),
                            ch_id,
                            self.privacy_relay_only,
                            None,
                            self.plugin_host.active_capabilities(),
                        ),
                        Message::VoiceJoined,
                    )
                } else {
                    self.last_voice_click = Some((ch_id.clone(), Instant::now()));
                    Task::perform(
                        api_client::list_messages(
                            self.server_url.clone(),
                            self.access_token.clone(),
                            ch_id,
                        ),
                        Message::MessagesLoaded,
                    )
                }
            }
            Message::VoiceJoined(res) => {
                match res {
                    Ok(joined) => {
                        self.notice = None;
                        self.join_pwd_channel = None;
                        self.join_pwd_input.clear();
                        self.join_pwd_error = None;
                        let media_task = self.start_voice_media(
                            joined.channel_id,
                            joined.rtc.ice_servers,
                            joined.initial_transport,
                            joined.mesh_ticket,
                        );
                        return Task::batch([media_task, self.sync_overlay_window()]);
                    }
                    Err(e) => {
                        if self.join_pwd_channel.is_some() {
                            self.join_pwd_error = Some(e);
                        } else {
                            self.notice = Some(format!("加入语音频道失败：{e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::LeaveVoice => {
                if let Some(ch_id) = self.joined_voice_id.take() {
                    if let Some(me_id) = self.user.as_ref().map(|u| u.id.as_str()) {
                        if let Some(list) = self.voice_states.get_mut(&ch_id) {
                            list.retain(|m| m.user_id != me_id);
                        }
                    }
                    self.runtime.native_audio_play_cue(AudioCue::Leave);
                    let teardown_task = self.teardown_voice_media();
                    let leave_task = Task::perform(
                        api_client::leave_channel(
                            self.server_url.clone(),
                            self.access_token.clone(),
                            ch_id.clone(),
                        ),
                        |_| Message::RefreshSidecar,
                    );
                    if self.cues_enabled && !self.native_test_on {
                        let stop_delay = Task::perform(
                            async {
                                tokio::time::sleep(Duration::from_millis(180)).await;
                            },
                            move |_| Message::FinishStopAudio(ch_id.clone()),
                        );
                        return Task::batch([
                            teardown_task,
                            leave_task,
                            stop_delay,
                            self.sync_overlay_window(),
                        ]);
                    }
                    if !self.native_test_on {
                        self.native_metrics = self.runtime.native_audio_stop();
                    }
                    return Task::batch([teardown_task, leave_task, self.sync_overlay_window()]);
                }
                Task::none()
            }
            Message::FinishStopAudio(_ch_id) => {
                if self.joined_voice_id.is_none() && !self.native_test_on {
                    self.native_metrics = self.runtime.native_audio_stop();
                }
                Task::none()
            }
            Message::ToggleMute => {
                self.muted = !self.muted;
                self.runtime.native_audio_set_muted(self.muted);
                self.runtime.native_audio_play_cue(if self.muted {
                    AudioCue::Mute
                } else {
                    AudioCue::Unmute
                });
                self.send_voice_state_now();
                Task::none()
            }
            Message::ToggleDeafen => {
                self.deafened = !self.deafened;
                self.runtime.native_audio_set_deafened(self.deafened);
                self.runtime.native_audio_play_cue(if self.deafened {
                    AudioCue::Deafen
                } else {
                    AudioCue::Unmute
                });
                self.send_voice_state_now();
                Task::none()
            }
            Message::ToggleDenoise => {
                if self.noise_mode == UiNoiseOption::Off {
                    self.noise_mode = self.last_active_noise;
                } else {
                    self.last_active_noise = self.noise_mode;
                    self.noise_mode = UiNoiseOption::Off;
                }
                self.sync_native_audio_if_active();
                self.persist_config();
                Task::none()
            }
            Message::InputVolumeChanged(v) => {
                let clamped = v.clamp(0.0, 150.0);
                self.input_volume = clamped;
                self.runtime
                    .native_audio_set_input_gain(clamped.round() as u32);
                self.persist_config();
                Task::none()
            }
            Message::OutputVolumeChanged(v) => {
                let clamped = v.clamp(0.0, 100.0);
                self.output_volume = clamped;
                self.runtime
                    .native_audio_set_output_volume(clamped.round() as u32);
                self.persist_config();
                Task::none()
            }
            Message::DockTriggerEnter(kind) => {
                self.hover_trigger = Some(kind);
                self.active_popover = Some(kind);
                self.popover_close_at = None;
                Task::none()
            }
            Message::DockTriggerExit(kind) => {
                if self.hover_trigger == Some(kind) {
                    self.hover_trigger = None;
                    if !self.hover_popover {
                        self.popover_close_at = Some(Instant::now() + Duration::from_millis(300));
                    }
                }
                Task::none()
            }
            Message::DockPopoverEnter => {
                self.hover_popover = true;
                self.popover_close_at = None;
                Task::none()
            }
            Message::DockPopoverExit => {
                self.hover_popover = false;
                if self.hover_trigger.is_none() {
                    self.popover_close_at = Some(Instant::now() + Duration::from_millis(300));
                }
                Task::none()
            }
            Message::ChatDraftChanged(v) => {
                self.chat_draft = v;
                Task::none()
            }
            Message::SendMessage => {
                let content = self.chat_draft.trim().to_string();
                let Some(ch_id) = self.active_channel_id.clone() else {
                    return Task::none();
                };
                let ready_ids: Vec<String> = self
                    .pending_attachments
                    .iter()
                    .filter(|p| p.channel_id == ch_id)
                    .filter_map(|p| p.uploaded.as_ref().map(|a| a.id.clone()))
                    .collect();
                let any_uploading = self
                    .pending_attachments
                    .iter()
                    .any(|p| p.channel_id == ch_id && p.uploading);
                if content.is_empty() && ready_ids.is_empty() {
                    if any_uploading {
                        self.notice = Some("附件仍在上传中，请稍候...".to_string());
                    }
                    return Task::none();
                }
                self.chat_draft.clear();
                self.pending_attachments.retain(|p| {
                    !(p.channel_id == ch_id && p.uploaded.is_some())
                });
                Task::perform(
                    api_client::send_message(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        content,
                        ready_ids,
                    ),
                    Message::MessageSent,
                )
            }
            Message::PickAttachments => {
                if self.user.is_none() || self.active_channel_id.is_none() {
                    return Task::none();
                }
                Task::perform(
                    async {
                        let files = rfd::AsyncFileDialog::new()
                            .set_title("选择要发送的附件")
                            .add_filter("支持的附件", api_client::allowed_attachment_extensions())
                            .pick_files()
                            .await;
                        files
                            .unwrap_or_default()
                            .into_iter()
                            .map(|h| h.path().to_path_buf())
                            .collect::<Vec<PathBuf>>()
                    },
                    Message::FilesPicked,
                )
            }
            Message::FilesPicked(paths) => self.enqueue_attachment_uploads(paths),
            Message::FileDropped(win_id, path) => {
                if self.overlay_window_id == Some(win_id) {
                    return Task::none();
                }
                if self.user.is_none() {
                    return Task::none();
                }
                if self.active_channel_id.is_none() {
                    self.notice = Some("请先选择一个频道再拖拽上传附件。".to_string());
                    return Task::none();
                }
                self.center_tab = CenterTab::Voice;
                self.enqueue_attachment_uploads(vec![path])
            }
            Message::AttachmentUploaded(local_id, res) => {
                if let Some(item) = self
                    .pending_attachments
                    .iter_mut()
                    .find(|p| p.local_id == local_id)
                {
                    item.uploading = false;
                    match res {
                        Ok(att) => {
                            item.size = att.size;
                            item.filename = att.filename.clone();
                            item.error = None;
                            item.uploaded = Some(att);
                        }
                        Err(e) => {
                            item.error = Some(e.clone());
                            self.notice = Some(e);
                        }
                    }
                }
                Task::none()
            }
            Message::RemovePendingAttachment(local_id) => {
                self.pending_attachments.retain(|p| p.local_id != local_id);
                Task::none()
            }
            Message::ThumbLoaded(att_id, res) => {
                self.thumb_inflight.remove(&att_id);
                match res {
                    Ok(bytes) => {
                        self.thumb_failed.remove(&att_id);
                        self.insert_thumb_cache(att_id, image::Handle::from_bytes(bytes));
                    }
                    Err(_) => {
                        self.thumb_failed.insert(att_id);
                    }
                }
                Task::none()
            }
            Message::OpenImagePreview(att) => {
                let att_id = att.id.clone();
                let url = att.url.clone();
                self.image_preview = Some(ImagePreviewState {
                    attachment: att,
                    handle: None,
                    bytes: None,
                    loading: true,
                    error: None,
                });
                Task::perform(
                    api_client::download_attachment(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        url,
                        false,
                    ),
                    move |res| Message::ImagePreviewLoaded(att_id.clone(), res),
                )
            }
            Message::ImagePreviewLoaded(att_id, res) => {
                if let Some(st) = &mut self.image_preview {
                    if st.attachment.id == att_id {
                        st.loading = false;
                        match res {
                            Ok(bytes) => {
                                st.handle = Some(image::Handle::from_bytes(bytes.clone()));
                                st.bytes = Some(bytes);
                                st.error = None;
                            }
                            Err(e) => {
                                st.error = Some(e);
                            }
                        }
                    }
                }
                Task::none()
            }
            Message::CloseImagePreview => {
                self.image_preview = None;
                Task::none()
            }
            Message::SavePreviewImageAs => {
                let Some(st) = &self.image_preview else {
                    return Task::none();
                };
                let filename = st.attachment.filename.clone();
                if let Some(bytes) = st.bytes.clone() {
                    Task::perform(
                        async move {
                            let Some(dest) = rfd::AsyncFileDialog::new()
                                .set_title("另存为")
                                .set_file_name(&filename)
                                .save_file()
                                .await
                            else {
                                return Ok(None);
                            };
                            let path = dest.path().to_path_buf();
                            let display = path.display().to_string();
                            tokio::task::spawn_blocking(move || std::fs::write(&path, &bytes))
                                .await
                                .map_err(|e| format!("保存任务异常: {e}"))?
                                .map_err(|e| format!("写入文件失败: {e}"))?;
                            Ok(Some(display))
                        },
                        Message::AttachmentSaved,
                    )
                } else {
                    let att = st.attachment.clone();
                    self.save_attachment_task(att)
                }
            }
            Message::SaveAttachmentAs(att) => self.save_attachment_task(att),
            Message::AttachmentSaved(res) => {
                match res {
                    Ok(Some(path)) => {
                        self.notice = Some(format!("已保存附件：{path}"));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.notice = Some(e);
                    }
                }
                Task::none()
            }
            Message::MessageSent(Err(e)) => {
                self.notice = Some(e);
                Task::none()
            }
            Message::MessageSent(Ok(_)) => Task::none(),
            Message::DismissNotice => {
                self.notice = None;
                Task::none()
            }

            Message::CenterTabChanged(t) => {
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.center_tab = resolve_center_tab_fallback(
                    t,
                    has_workspace_custom_tab(&self.plugin_snapshots),
                );
                self.easytier_status = self.plugin_host.easytier_cached_status();
                if matches!(self.center_tab, CenterTab::Topo | CenterTab::GameLan) {
                    return self.refresh_easytier_task();
                }
                Task::none()
            }
            Message::SettingsTabChanged(t) => {
                self.settings_tab = t;
                if t == SettingsTab::Plugins {
                    self.plugin_snapshots = self.plugin_host.snapshots();
                    self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
                    self.easytier_status = self.plugin_host.easytier_cached_status();
                    let et_task = self.refresh_easytier_task();
                    if self.plugin_registry_index.is_none() && !self.plugin_registry_loading {
                        let reg_task = self.refresh_plugin_registry_task();
                        return Task::batch(vec![et_task, reg_task]);
                    }
                    return et_task;
                }
                Task::none()
            }
            Message::OpenPluginsSettings => {
                self.center_tab = CenterTab::Settings;
                self.settings_tab = SettingsTab::Plugins;
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
                self.easytier_status = self.plugin_host.easytier_cached_status();
                let et_task = self.refresh_easytier_task();
                if self.plugin_registry_index.is_none() && !self.plugin_registry_loading {
                    let reg_task = self.refresh_plugin_registry_task();
                    return Task::batch(vec![et_task, reg_task]);
                }
                et_task
            }
            Message::RefreshSidecar => {
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.easytier_status = self.plugin_host.easytier_cached_status();
                self.refresh_easytier_task()
            }
            Message::StopSidecar => {
                self.fallback_to_sfu_local();
                if let (Some(ws), Some(ch_id)) = (&self.ws, &self.joined_voice_id) {
                    ws.send_transport_status(ch_id, "sfu", 0);
                }
                self.stop_voice_easytier_task()
            }
            Message::EasyTierStatusUpdated(res) => {
                if let Ok(st) = res {
                    let prev_running = self.easytier_status.game_lan.running;
                    if !st.game_lan.running {
                        self.game_lan_channel_id = None;
                        if prev_running && !self.game_lan_busy {
                            self.show_game_lan_logs = true;
                            let last_log = st
                                .game_lan
                                .recent_logs
                                .iter()
                                .rev()
                                .find(|l| !l.trim().is_empty())
                                .map(|s| s.as_str());
                            self.game_msg = match last_log {
                                Some(line) => format!(
                                    "EasyTier 游戏联机进程已异常退出。最后日志：{line}"
                                ),
                                None => "EasyTier 游戏联机进程已退出。".to_string(),
                            };
                        }
                    }
                    self.easytier_status = st;
                    self.sync_voice_p2p_with_game_lan();
                }
                self.plugin_snapshots = self.plugin_host.snapshots();
                Task::none()
            }
            Message::GameLanStatusUpdated(res) => {
                let was_start = std::mem::take(&mut self.game_lan_last_action_start);
                self.game_lan_busy = false;
                match res {
                    Ok(st) => {
                        let msg = if st.game_lan.running {
                            format!(
                                "已启动 EasyTier TUN 游戏联机 ({})",
                                st.game_lan.virtual_ipv4.as_deref().unwrap_or("active")
                            )
                        } else if was_start {
                            self.game_lan_channel_id = None;
                            self.show_game_lan_logs = true;
                            let last_log = st
                                .game_lan
                                .recent_logs
                                .iter()
                                .rev()
                                .find(|l| !l.trim().is_empty())
                                .map(|s| s.as_str());
                            match last_log {
                                Some(line) => format!(
                                    "EasyTier 进程启动后立即退出（如已授权管理员权限，请检查下方日志）。最后日志：{line}"
                                ),
                                None => "EasyTier 进程启动后立即退出（请检查下方 TUN 日志或确认已允许管理员权限）。".to_string(),
                            }
                        } else {
                            self.game_lan_channel_id = None;
                            "已停止 EasyTier TUN 游戏联机".to_string()
                        };
                        self.easytier_status = st;
                        self.game_msg = msg;
                        self.sync_voice_p2p_with_game_lan();
                    }
                    Err(e) => {
                        if was_start {
                            self.game_lan_channel_id = None;
                        }
                        self.game_msg = e;
                    }
                }
                self.plugin_snapshots = self.plugin_host.snapshots();
                Task::none()
            }
            Message::GameLanTomlExported(res) => {
                match res {
                    Ok(toml) => {
                        self.game_toml = toml;
                        self.game_msg = "已生成 easytier.toml 预览".to_string();
                    }
                    Err(e) => {
                        self.game_msg = e;
                    }
                }
                Task::none()
            }
            Message::JoinGameLan => {
                let Some(ch_id) = self
                    .joined_voice_id
                    .clone()
                    .or_else(|| self.active_channel_id.clone())
                else {
                    self.game_msg = "请先选择一个频道后再获取联机票据".to_string();
                    return Task::none();
                };
                self.auto_start_game_lan_after_ticket = false;
                self.game_msg.clear();
                Task::perform(
                    api_client::join_game_lan(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        self.privacy_relay_only,
                    ),
                    Message::GameLanJoined,
                )
            }
            Message::GameLanJoined(res) => {
                self.game_lan_busy = false;
                match res {
                    Ok(t) => {
                        self.game_msg = format!(
                            "已获取隔离联机票据：{} ({})",
                            t.network_name, t.virtual_ipv4
                        );
                        self.game_ticket = Some(t);
                        if std::mem::take(&mut self.auto_start_game_lan_after_ticket) {
                            return Task::done(Message::StartGameLanTun);
                        }
                    }
                    Err(e) => {
                        self.auto_start_game_lan_after_ticket = false;
                        self.game_msg = format!("获取联机票据失败：{e}");
                    }
                }
                Task::none()
            }
            Message::StartGameLanTun => {
                if self.game_lan_busy {
                    return Task::none();
                }
                if !self.plugin_host.has_capability(CAP_MESH_EASYTIER) {
                    self.auto_start_game_lan_after_ticket = false;
                    self.game_msg =
                        "EasyTier 插件未启用或不可用，请在设置 -> 插件管理中启用".to_string();
                    return Task::none();
                }
                let Some(t) = &self.game_ticket else {
                    let Some(ch_id) = self
                        .joined_voice_id
                        .clone()
                        .or_else(|| self.active_channel_id.clone())
                    else {
                        self.game_msg = "请先选择一个频道后再启动 Game LAN".to_string();
                        return Task::none();
                    };
                    self.auto_start_game_lan_after_ticket = true;
                    self.game_lan_busy = true;
                    self.game_msg = "正在获取当前频道联机票据并启动 Game LAN...".to_string();
                    return Task::perform(
                        api_client::join_game_lan(
                            self.server_url.clone(),
                            self.access_token.clone(),
                            ch_id,
                            self.privacy_relay_only,
                        ),
                        Message::GameLanJoined,
                    );
                };
                self.auto_start_game_lan_after_ticket = false;
                self.game_lan_last_action_start = true;
                self.game_lan_busy = true;
                self.game_lan_channel_id = self
                    .joined_voice_id
                    .clone()
                    .or_else(|| self.active_channel_id.clone());
                let settings = GameLanSettingsInput {
                    enabled: true,
                    mtu: t.mtu,
                    kcp_proxy: t.kcp_proxy,
                    latency_first: t.latency_first,
                    subnet_proxies: t.subnet_proxies.clone(),
                };
                let merged = AppRuntime::merge_game_lan_ticket(&settings, t);
                let base_cfg = AppRuntime::build_launch_config(&merged, true);
                let fallback_host = self
                    .user
                    .as_ref()
                    .map(|u| u.display_name.as_str())
                    .unwrap_or("");
                let launch_cfg = self
                    .et_saved_cfg
                    .apply_to_game_lan_config(base_cfg, fallback_host);
                let host = self.plugin_host.clone();
                if cfg!(windows)
                    && launch_cfg.enable_tun
                    && !rushhush_core::sidecar::is_process_elevated()
                {
                    self.game_msg = "正在启动 EasyTier 游戏联机（如弹出 Windows 管理员权限提示，请点击「是」）...".to_string();
                } else {
                    self.game_msg = "正在通过插件启动 EasyTier 游戏联机...".to_string();
                }
                Task::perform(
                    async move { host.easytier_start_game_lan(launch_cfg).await },
                    Message::GameLanStatusUpdated,
                )
            }
            Message::StopGameLanTun => {
                if self.game_lan_busy {
                    return Task::none();
                }
                self.auto_start_game_lan_after_ticket = false;
                self.game_lan_last_action_start = false;
                self.game_lan_busy = true;
                self.game_lan_channel_id = None;
                self.game_msg = "正在停止 EasyTier TUN 游戏联机...".to_string();
                let host = self.plugin_host.clone();
                Task::perform(
                    async move { host.easytier_stop_game_lan().await },
                    Message::GameLanStatusUpdated,
                )
            }
            Message::ExportGameLanToml => {
                if let Some(t) = &self.game_ticket {
                    let base_cfg = AppRuntime::build_launch_config(t, true);
                    let fallback_host = self
                        .user
                        .as_ref()
                        .map(|u| u.display_name.as_str())
                        .unwrap_or("");
                    let launch_cfg = self
                        .et_saved_cfg
                        .apply_to_game_lan_config(base_cfg, fallback_host);
                    let host = self.plugin_host.clone();
                    return Task::perform(
                        async move { host.easytier_export_toml(&launch_cfg).await },
                        Message::GameLanTomlExported,
                    );
                }
                Task::none()
            }
            Message::GameLanSubTabChanged(tab) => {
                self.game_lan_tab = tab;
                if tab == GameLanSubTab::Config {
                    let host = self.plugin_host.clone();
                    return Task::perform(
                        async move { host.easytier_get_config().await },
                        Message::EtConfigLoaded,
                    );
                }
                Task::none()
            }
            Message::EtConfigLoaded(res) => {
                if let Ok(cfg) = res {
                    let dirty = self.et_draft_cfg != self.et_saved_cfg;
                    self.et_saved_cfg = cfg.clone();
                    if !dirty {
                        self.et_draft_cfg = cfg;
                        self.et_cfg_warnings = self.et_draft_cfg.validate().unwrap_or_default();
                    }
                }
                Task::none()
            }
            Message::EtToggleSecNat => {
                self.et_sec_nat_open = !self.et_sec_nat_open;
                Task::none()
            }
            Message::EtToggleSecNic => {
                self.et_sec_nic_open = !self.et_sec_nic_open;
                Task::none()
            }
            Message::EtToggleSecTools => {
                self.et_sec_tools_open = !self.et_sec_tools_open;
                Task::none()
            }
            Message::EtHostnameChanged(v) => {
                self.et_draft_cfg.hostname = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtIpModeChanged(mode) => {
                self.et_draft_cfg.ip_mode = mode;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtStaticIpv4Changed(v) => {
                self.et_draft_cfg.static_ipv4 = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtNewPeerChanged(v) => {
                self.et_new_peer = v;
                Task::none()
            }
            Message::EtAddPeer => {
                let p = self.et_new_peer.trim().to_string();
                if !p.is_empty() && !self.et_draft_cfg.extra_peers.contains(&p) {
                    self.et_draft_cfg.extra_peers.push(p);
                    self.et_new_peer.clear();
                    self.refresh_et_cfg_validation();
                }
                Task::none()
            }
            Message::EtRemovePeer(idx) => {
                if idx < self.et_draft_cfg.extra_peers.len() {
                    self.et_draft_cfg.extra_peers.remove(idx);
                    self.refresh_et_cfg_validation();
                }
                Task::none()
            }
            Message::EtUdpBroadcastToggled(v) => {
                self.et_draft_cfg.enable_udp_broadcast_relay = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtLatencyFirstToggled(v) => {
                self.et_draft_cfg.latency_first = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtKcpProxyToggled(v) => {
                self.et_draft_cfg.enable_kcp_proxy = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtQuicProxyToggled(v) => {
                self.et_draft_cfg.enable_quic_proxy = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDisableKcpInputToggled(v) => {
                self.et_draft_cfg.disable_kcp_input = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDisableQuicInputToggled(v) => {
                self.et_draft_cfg.disable_quic_input = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDefaultProtocolChanged(v) => {
                self.et_draft_cfg.default_protocol = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtCompressionChanged(v) => {
                self.et_draft_cfg.compression = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDisableP2pToggled(v) => {
                self.et_draft_cfg.disable_p2p = v;
                if v {
                    self.et_draft_cfg.p2p_only = false;
                }
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtP2pOnlyToggled(v) => {
                self.et_draft_cfg.p2p_only = v;
                if v {
                    self.et_draft_cfg.disable_p2p = false;
                }
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDisableUdpHpToggled(v) => {
                self.et_draft_cfg.disable_udp_hole_punching = v;
                Task::none()
            }
            Message::EtDisableTcpHpToggled(v) => {
                self.et_draft_cfg.disable_tcp_hole_punching = v;
                Task::none()
            }
            Message::EtDisableSymHpToggled(v) => {
                self.et_draft_cfg.disable_sym_hole_punching = v;
                Task::none()
            }
            Message::EtDisableUpnpToggled(v) => {
                self.et_draft_cfg.disable_upnp = v;
                Task::none()
            }
            Message::EtDisableIpv6Toggled(v) => {
                self.et_draft_cfg.disable_ipv6 = v;
                Task::none()
            }
            Message::EtDisableEncryptionToggled(v) => {
                self.et_draft_cfg.disable_encryption = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtEncryptionAlgChanged(v) => {
                self.et_draft_cfg.encryption_algorithm = v;
                Task::none()
            }
            Message::EtNoTunToggled(v) => {
                self.et_draft_cfg.no_tun = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtDevNameChanged(v) => {
                self.et_draft_cfg.dev_name = v;
                Task::none()
            }
            Message::EtMtuChanged(v) => {
                self.et_draft_cfg.mtu = v.clamp(1200, 1500);
                Task::none()
            }
            Message::EtMultiThreadToggled(v) => {
                self.et_draft_cfg.multi_thread = v;
                Task::none()
            }
            Message::EtMultiThreadCountChanged(v) => {
                self.et_draft_cfg.multi_thread_count = v.clamp(2, 16);
                Task::none()
            }
            Message::EtSmoltcpToggled(v) => {
                self.et_draft_cfg.use_smoltcp = v;
                Task::none()
            }
            Message::EtBindDeviceToggled(v) => {
                self.et_draft_cfg.bind_device = v;
                Task::none()
            }
            Message::EtNoListenerToggled(v) => {
                self.et_draft_cfg.no_listener = v;
                Task::none()
            }
            Message::EtNewListenerChanged(v) => {
                self.et_new_listener = v;
                Task::none()
            }
            Message::EtAddListener => {
                let l = self.et_new_listener.trim().to_string();
                if !l.is_empty() && !self.et_draft_cfg.listeners.contains(&l) {
                    self.et_draft_cfg.listeners.push(l);
                    self.et_new_listener.clear();
                }
                Task::none()
            }
            Message::EtRemoveListener(idx) => {
                if idx < self.et_draft_cfg.listeners.len() {
                    self.et_draft_cfg.listeners.remove(idx);
                }
                Task::none()
            }
            Message::EtNewSubnetChanged(v) => {
                self.et_new_subnet = v;
                Task::none()
            }
            Message::EtAddSubnet => {
                let s = self.et_new_subnet.trim().to_string();
                if !s.is_empty() && !self.et_draft_cfg.extra_subnet_proxies.contains(&s) {
                    self.et_draft_cfg.extra_subnet_proxies.push(s);
                    self.et_new_subnet.clear();
                }
                Task::none()
            }
            Message::EtRemoveSubnet(idx) => {
                if idx < self.et_draft_cfg.extra_subnet_proxies.len() {
                    self.et_draft_cfg.extra_subnet_proxies.remove(idx);
                }
                Task::none()
            }
            Message::EtNewPfProtoChanged(v) => {
                self.et_new_pf_proto = v;
                Task::none()
            }
            Message::EtNewPfLocalChanged(v) => {
                self.et_new_pf_local = v;
                Task::none()
            }
            Message::EtNewPfRemoteChanged(v) => {
                self.et_new_pf_remote = v;
                Task::none()
            }
            Message::EtAddPortForward => {
                let local = self.et_new_pf_local.trim().to_string();
                let remote = self.et_new_pf_remote.trim().to_string();
                if !local.is_empty() && !remote.is_empty() {
                    let proto = if self.et_new_pf_proto.eq_ignore_ascii_case("tcp") {
                        "tcp"
                    } else {
                        "udp"
                    };
                    let pf = PortForward {
                        proto: proto.to_string(),
                        local_addr: local,
                        remote_addr: remote,
                    };
                    if !self.et_draft_cfg.extra_port_forwards.contains(&pf) {
                        self.et_draft_cfg.extra_port_forwards.push(pf);
                    }
                    self.et_new_pf_local.clear();
                    self.et_new_pf_remote.clear();
                    self.refresh_et_cfg_validation();
                }
                Task::none()
            }
            Message::EtRemovePortForward(idx) => {
                if idx < self.et_draft_cfg.extra_port_forwards.len() {
                    self.et_draft_cfg.extra_port_forwards.remove(idx);
                }
                Task::none()
            }
            Message::EtSocks5PortChanged(v) => {
                let trimmed = v.trim();
                self.et_draft_cfg.socks5_port = if trimmed.is_empty() {
                    None
                } else {
                    trimmed.parse::<u16>().ok().filter(|&p| p > 0)
                };
                Task::none()
            }
            Message::EtAcceptDnsToggled(v) => {
                self.et_draft_cfg.accept_dns = v;
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtCustomBinaryChanged(v) => {
                self.et_draft_cfg.custom_binary_path = v;
                Task::none()
            }
            Message::EtPickCustomBinary => Task::perform(
                async move {
                    let file = rfd::AsyncFileDialog::new()
                        .set_title("选择 easytier-core 可执行文件")
                        .pick_file()
                        .await;
                    file.map(|f| f.path().to_path_buf())
                },
                Message::EtCustomBinaryPicked,
            ),
            Message::EtCustomBinaryPicked(Some(path)) => {
                self.et_draft_cfg.custom_binary_path = path.display().to_string();
                Task::none()
            }
            Message::EtCustomBinaryPicked(None) => Task::none(),
            Message::EtLogLevelChanged(v) => {
                self.et_draft_cfg.console_log_level = v;
                Task::none()
            }
            Message::EtPreviewCliArgs => {
                let fallback_host = self
                    .user
                    .as_ref()
                    .map(|u| u.display_name.as_str())
                    .unwrap_or("");
                let base_cfg = if let Some(t) = &self.game_ticket {
                    AppRuntime::build_launch_config(t, true)
                } else {
                    rushhush_core::sidecar::MeshLaunchConfig {
                        network_name: "<当前频道隔离网>".to_string(),
                        network_secret: "hidden-secret".to_string(),
                        virtual_ipv4: "10.144.20.x/24".to_string(),
                        private_mode: true,
                        enable_tun: true,
                        ..Default::default()
                    }
                };
                let merged = self
                    .et_draft_cfg
                    .apply_to_game_lan_config(base_cfg, fallback_host);
                self.et_cli_preview = merged.to_redacted_cli_preview();
                self.game_toml = merged.to_toml();
                Task::none()
            }
            Message::EtDiscardConfig => {
                self.et_draft_cfg = self.et_saved_cfg.clone();
                self.refresh_et_cfg_validation();
                Task::none()
            }
            Message::EtSaveConfig { restart } => {
                let mut draft = self.et_draft_cfg.clone();
                draft.sanitize();
                if let Err(err) = draft.validate() {
                    self.et_cfg_error = Some(err);
                    return Task::none();
                }
                self.et_cfg_error = None;
                self.et_restart_after_save = restart;
                let host = self.plugin_host.clone();
                Task::perform(
                    async move { host.easytier_set_config(draft).await },
                    Message::EtConfigSaved,
                )
            }
            Message::EtConfigSaved(res) => match res {
                Ok((saved, warnings)) => {
                    self.et_saved_cfg = saved.clone();
                    self.et_draft_cfg = saved;
                    self.et_cfg_warnings = warnings;
                    self.et_cfg_error = None;
                    let restart = self.et_restart_after_save;
                    self.et_restart_after_save = false;
                    self.notice = Some("已保存 EasyTier 配置".to_string());
                    if restart && self.easytier_status.game_lan.running {
                        if let Some(t) = &self.game_ticket {
                            let settings = GameLanSettingsInput {
                                enabled: true,
                                mtu: t.mtu,
                                kcp_proxy: t.kcp_proxy,
                                latency_first: t.latency_first,
                                subnet_proxies: t.subnet_proxies.clone(),
                            };
                            let merged = AppRuntime::merge_game_lan_ticket(&settings, t);
                            let base_cfg = AppRuntime::build_launch_config(&merged, true);
                            let fallback_host = self
                                .user
                                .as_ref()
                                .map(|u| u.display_name.as_str())
                                .unwrap_or("");
                            let launch_cfg = self
                                .et_saved_cfg
                                .apply_to_game_lan_config(base_cfg, fallback_host);
                            let host = self.plugin_host.clone();
                            return Task::perform(
                                async move { host.easytier_start_game_lan(launch_cfg).await },
                                Message::GameLanStatusUpdated,
                            );
                        }
                    }
                    self.refresh_easytier_task()
                }
                Err(err) => {
                    self.et_restart_after_save = false;
                    self.et_cfg_error = Some(err);
                    Task::none()
                }
            },
            Message::EtResetConfig => {
                let host = self.plugin_host.clone();
                Task::perform(
                    async move { host.easytier_reset_config().await },
                    Message::EtConfigResetDone,
                )
            }
            Message::EtConfigResetDone(res) => match res {
                Ok(def) => {
                    self.et_saved_cfg = def.clone();
                    self.et_draft_cfg = def;
                    self.et_cfg_error = None;
                    self.et_cfg_warnings = self.et_draft_cfg.validate().unwrap_or_default();
                    self.notice = Some("已恢复默认 EasyTier 配置".to_string());
                    self.refresh_easytier_task()
                }
                Err(err) => {
                    self.et_cfg_error = Some(err);
                    Task::none()
                }
            },
            Message::ToggleVoiceLogs => {
                self.show_voice_logs = !self.show_voice_logs;
                Task::none()
            }
            Message::ToggleGameLanLogs => {
                self.show_game_lan_logs = !self.show_game_lan_logs;
                Task::none()
            }
            Message::TogglePluginEnabled(plugin_id, enable) => {
                if enable {
                    self.disabled_plugins.retain(|p| p != &plugin_id);
                    self.persist_config();
                    self.plugin_host.enable_plugin(&plugin_id);
                    self.notice = Some(format!("已启用插件 {plugin_id}"));
                } else {
                    if !self.disabled_plugins.contains(&plugin_id) {
                        self.disabled_plugins.push(plugin_id.clone());
                    }
                    self.persist_config();
                    self.plugin_ui_drafts.clear_plugin(&plugin_id);
                    self.plugin_textures
                        .retain(|(pid, _), _| pid != &plugin_id);
                    if plugin_id == SCREENSHARE_PLUGIN_ID {
                        self.plugin_host.set_media_video_sink(None);
                        self.plugin_host.set_media_audio_sink(None);
                        if let Some(sfu) = &self.sfu {
                            sfu.unpublish_screen_video();
                            sfu.unpublish_screen_audio();
                        }
                    }
                    self.plugin_host.disable_plugin(&plugin_id);
                    self.notice = Some(format!("已停用插件 {plugin_id}"));
                }
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.easytier_status = self.plugin_host.easytier_cached_status();
                let tasks = self.handle_host_events();
                if tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(tasks)
                }
            }
            Message::ReloadPlugin(plugin_id) => {
                self.plugin_ui_drafts.clear_plugin(&plugin_id);
                self.plugin_textures
                    .retain(|(pid, _), _| pid != &plugin_id);
                if plugin_id == SCREENSHARE_PLUGIN_ID {
                    self.plugin_host.set_media_video_sink(None);
                    self.plugin_host.set_media_audio_sink(None);
                    if let Some(sfu) = &self.sfu {
                        sfu.unpublish_screen_video();
                        sfu.unpublish_screen_audio();
                    }
                }
                self.plugin_host.reload_plugin(&plugin_id);
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.easytier_status = self.plugin_host.easytier_cached_status();
                self.notice = Some(format!("正在重载插件 {plugin_id}..."));
                let tasks = self.handle_host_events();
                if tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(tasks)
                }
            }
            Message::RefreshPluginRegistry => {
                self.plugin_host.sync_installed_wasm_plugins();
                self.plugin_snapshots = self.plugin_host.snapshots();
                self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
                self.plugin_registry_resolved = plugin_registry::resolve_registry(
                    self.server_info.as_ref(),
                    self.plugin_developer_mode,
                );
                let reg_task = self.refresh_plugin_registry_task();
                let et_task = self.refresh_easytier_task();
                Task::batch(vec![reg_task, et_task])
            }
            Message::PluginRegistryLoaded(seq, fetched_url, res) => {
                // Discard stale responses from a previous server/registry switch.
                if seq != self.plugin_registry_req_seq {
                    return Task::none();
                }
                let expected_url = self
                    .plugin_registry_resolved
                    .as_ref()
                    .ok()
                    .map(|r| r.url.as_str());
                if expected_url != Some(fetched_url.as_str()) {
                    return Task::none();
                }
                self.plugin_registry_loading = false;
                match res {
                    Ok(outcome) => {
                        self.plugin_registry_index = Some(outcome.index);
                        self.plugin_registry_stale = outcome.stale;
                        self.plugin_registry_stale_reason = outcome.stale_reason;
                        self.plugin_registry_fetched_at = Some(outcome.fetched_at);
                        self.plugin_registry_error = None;
                        let sec_tasks = self.sync_plugin_host_security();
                        if !sec_tasks.is_empty() {
                            return Task::batch(sec_tasks);
                        }
                    }
                    Err(err) => {
                        self.plugin_registry_error = Some(err.to_string());
                    }
                }
                Task::none()
            }
            Message::TogglePluginDeveloperMode(enabled) => {
                self.plugin_developer_mode = enabled;
                self.persist_config();
                if !enabled {
                    let unverified_open: Vec<String> = self
                        .open_web_ext_meta
                        .iter()
                        .filter(|(_, info)| info.signature_status != SignatureStatus::Verified)
                        .map(|(pid, _)| pid.clone())
                        .collect();
                    for pid in unverified_open {
                        self.open_web_ext_ids.remove(&pid);
                        self.open_web_ext_meta.remove(&pid);
                        self.web_ext_mgr
                            .close_plugin(&pid, ClosingReason::PluginDisabled);
                    }
                }
                self.plugin_v2_notice = Some((
                    false,
                    if enabled {
                        "已开启插件开发者模式：允许安装未签名或未受信签名的本地插件（仍禁止篡改/无效签名/已吊销密钥）".to_string()
                    } else {
                        "已关闭插件开发者模式：仅允许已验签且受信的插件".to_string()
                    },
                ));
                let mut tasks = self.sync_plugin_host_security();
                // Re-resolve registry URL in case http:// custom source policy changed.
                tasks.push(self.sync_registry_for_server_change(false));
                Task::batch(tasks)
            }
            Message::InstallRegistryPlugin(entry) => self.start_registry_install_task(entry),
            Message::PluginInstallCompleted {
                plugin_id,
                pending_entry,
                result,
            } => {
                if !plugin_id.is_empty() {
                    self.plugin_busy_ids.remove(&plugin_id);
                } else {
                    self.plugin_local_installing = false;
                }
                self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
                match result {
                    Ok(rec) => {
                        if rec.kind == PluginKind::WebExtension && self.open_web_ext_ids.remove(&rec.id)
                        {
                            self.open_web_ext_meta.remove(&rec.id);
                            self.web_ext_mgr
                                .close_plugin(&rec.id, ClosingReason::PluginUpdated);
                        }
                        let status_cn = match rec.signature_status {
                            SignatureStatus::Verified => "已验签",
                            SignatureStatus::Untrusted => "未受信签名 · 开发者模式",
                            SignatureStatus::Unsigned => "未签名 · 开发者模式",
                        };
                        let msg = format!(
                            "已安装 {} ({}) v{} [{}]",
                            rec.name, rec.id, rec.version, status_cn
                        );
                        self.plugin_v2_notice = Some((false, msg.clone()));
                        self.notice = Some(msg);
                        if rec.kind == PluginKind::Wasm
                            && rec.platforms.contains(&PluginPlatform::Desktop)
                        {
                            let mut tasks = self.sync_plugin_host_security();
                            let start_now = !self.disabled_plugins.contains(&rec.id);
                            if let Err(err) = self.plugin_host.load_wasm_plugin(&rec.id, start_now) {
                                self.plugin_v2_notice = Some((true, format!("加载 Wasm 插件失败: {err}")));
                            }
                            self.plugin_snapshots = self.plugin_host.snapshots();
                            tasks.extend(self.handle_host_events());
                            if !tasks.is_empty() {
                                return Task::batch(tasks);
                            }
                        }
                    }
                    Err(err) => {
                        // If a server-advertised key triggered untrusted-key dynamically,
                        // offer the trust confirmation modal instead of failing silently.
                        if err.code == PluginErrorCode::PluginSignatureUntrustedKey {
                            if let (Some((kid, pk)), Some(srv_info)) =
                                (&err.untrusted_key, &self.server_info)
                            {
                                let srv_url = SavedServer::normalized_url(&self.server_url);
                                let index_revoked = self
                                    .plugin_registry_index
                                    .as_ref()
                                    .map(|i| i.revoked_key_ids())
                                    .unwrap_or_default();
                                let pending = self.plugin_trust_store.pending_server_keys(
                                    &srv_url,
                                    &srv_info.plugin_trusted_keys,
                                    &index_revoked,
                                );
                                if pending.iter().any(|p| p.key_id == *kid && p.public_key == *pk) {
                                    let reg_url = self
                                        .plugin_registry_resolved
                                        .as_ref()
                                        .map(|r| r.url.clone())
                                        .unwrap_or_default();
                                    self.trust_key_prompt = Some(TrustKeyPromptState {
                                        server_url: srv_url.clone(),
                                        server_name: if srv_info.name.trim().is_empty() {
                                            srv_url
                                        } else {
                                            srv_info.name.clone()
                                        },
                                        registry_url: reg_url,
                                        key_id: kid.clone(),
                                        public_key: pk.clone(),
                                        pending_install: pending_entry,
                                        pending_room_plugin: None,
                                    });
                                    return Task::none();
                                }
                            }
                        }
                        self.plugin_v2_notice = Some((true, format!("安装失败: {err}")));
                    }
                }
                Task::none()
            }
            Message::UninstallV2Plugin(plugin_id) => {
                if self.open_web_ext_ids.remove(&plugin_id) {
                    self.open_web_ext_meta.remove(&plugin_id);
                    self.web_ext_mgr
                        .close_plugin(&plugin_id, ClosingReason::PluginDisabled);
                }
                if self
                    .room_plugin_trust_store
                    .revoke(LOCAL_SERVER_ORIGIN, &plugin_id)
                {
                    let _ = self.room_plugin_trust_store.save();
                }
                self.web_ext_mgr
                    .kv_store()
                    .delete_plugin_all_namespaces(&plugin_id);
                self.plugin_busy_ids.insert(plugin_id.clone());
                self.plugin_ui_drafts.clear_plugin(&plugin_id);
                let host = self.plugin_host.clone();
                let pkg_mgr = self.plugin_pkg_mgr.clone();
                let id_for_task = plugin_id.clone();
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            // Stop & unload running Wasm worker off the UI thread before removing files.
                            host.unload_plugin(&id_for_task);
                            pkg_mgr.uninstall(&id_for_task)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(PluginError::new(
                                PluginErrorCode::PluginPackageInvalid,
                                format!("uninstall worker panicked: {e}"),
                            ))
                        });
                        (plugin_id, res)
                    },
                    |(id, res)| Message::PluginUninstallCompleted(id, res),
                )
            }
            Message::PluginUninstallCompleted(plugin_id, res) => {
                self.plugin_busy_ids.remove(&plugin_id);
                self.installed_v2_plugins = self.plugin_pkg_mgr.list_installed();
                self.plugin_snapshots = self.plugin_host.snapshots();
                let host_tasks = self.handle_host_events();
                match res {
                    Ok(true) => {
                        let msg = format!("已卸载插件 {plugin_id}");
                        self.plugin_v2_notice = Some((false, msg.clone()));
                        self.notice = Some(msg);
                    }
                    Ok(false) => {
                        self.plugin_v2_notice =
                            Some((true, format!("未找到可卸载的 V2 插件包 {plugin_id}")));
                    }
                    Err(err) => {
                        self.plugin_v2_notice = Some((true, format!("卸载失败: {err}")));
                    }
                }
                if host_tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(host_tasks)
                }
            }
            Message::VerifyInstalledV2Plugin(plugin_id) => {
                let rec = self
                    .installed_v2_plugins
                    .iter()
                    .find(|r| r.id == plugin_id)
                    .cloned();
                let index_revoked = self
                    .plugin_registry_index
                    .as_ref()
                    .map(|i| i.revoked_key_ids())
                    .unwrap_or_default();
                let origin_srv = rec.as_ref().and_then(|r| r.server_url.as_deref());
                let ks = self
                    .plugin_trust_store
                    .effective_keyset_for_installed(origin_srv, &index_revoked);
                let opts = VerifyOptions::desktop_default(
                    ks.trusted_keys,
                    ks.revoked_keys,
                    self.plugin_developer_mode,
                );
                let pkg_mgr = self.plugin_pkg_mgr.clone();
                let id_for_task = plugin_id.clone();
                self.plugin_busy_ids.insert(plugin_id.clone());
                Task::perform(
                    async move {
                        let res = tokio::task::spawn_blocking(move || {
                            pkg_mgr
                                .load_verified_package(&id_for_task, &opts)
                                .map(|v| v.signature_status)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(PluginError::new(
                                PluginErrorCode::PluginPackageInvalid,
                                format!("verify worker panicked: {e}"),
                            ))
                        });
                        (plugin_id, res)
                    },
                    |(id, res)| Message::PluginVerifyCompleted(id, res),
                )
            }
            Message::PluginVerifyCompleted(plugin_id, res) => {
                self.plugin_busy_ids.remove(&plugin_id);
                match res {
                    Ok(status) => {
                        let label = match status {
                            SignatureStatus::Verified => "完整校验通过（已验签）",
                            SignatureStatus::Untrusted => "完整性通过（未受信签名 · 开发者模式）",
                            SignatureStatus::Unsigned => "完整性通过（未签名 · 开发者模式）",
                        };
                        self.plugin_v2_notice = Some((false, format!("{plugin_id}: {label}")));
                    }
                    Err(err) => {
                        self.plugin_v2_notice =
                            Some((true, format!("{plugin_id} 复验失败: {err}")));
                    }
                }
                Task::none()
            }
            Message::OpenWebExtPlugin(plugin_id) => {
                if self.open_web_ext_ids.contains(&plugin_id) {
                    return Task::none();
                }
                let rec = self
                    .installed_v2_plugins
                    .iter()
                    .find(|r| r.id == plugin_id)
                    .cloned();
                let index_revoked = self
                    .plugin_registry_index
                    .as_ref()
                    .map(|i| i.revoked_key_ids())
                    .unwrap_or_default();
                let origin_srv = rec.as_ref().and_then(|r| r.server_url.as_deref());
                let ks = self
                    .plugin_trust_store
                    .effective_keyset_for_installed(origin_srv, &index_revoked);
                let opts = VerifyOptions::desktop_default(
                    ks.trusted_keys,
                    ks.revoked_keys,
                    self.plugin_developer_mode,
                );
                let pkg_mgr = self.plugin_pkg_mgr.clone();
                let id_for_task = plugin_id.clone();
                self.plugin_busy_ids.insert(plugin_id.clone());
                Task::perform(
                    async move {
                        let handle = tokio::runtime::Handle::try_current().ok();
                        let res = tokio::task::spawn_blocking(move || {
                            pkg_mgr.load_verified_package(&id_for_task, &opts)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(PluginError::new(
                                PluginErrorCode::PluginPackageInvalid,
                                format!("load_verified_package worker panicked: {e}"),
                            ))
                        });
                        (plugin_id, res, handle)
                    },
                    |(id, res, handle)| Message::WebExtPackageVerified(id, res, handle),
                )
            }
            Message::WebExtPackageVerified(plugin_id, res, handle) => {
                self.plugin_busy_ids.remove(&plugin_id);
                match res {
                    Ok(verified) => {
                        let pkg_source = PackageSource::from_installed_registry_url(
                            verified.record.registry_url.as_deref(),
                        );
                        let source_key = pkg_source.canonical_key();
                        let source_label = pkg_source.display_label();
                        let check = TrustCheckInput {
                            server_origin: LOCAL_SERVER_ORIGIN,
                            plugin_id: &verified.manifest.id,
                            plugin_name: &verified.manifest.name,
                            version: &verified.manifest.version,
                            key_id: verified.key_id.as_deref(),
                            signature_status: verified.signature_status,
                            package_source_key: &source_key,
                            package_source_label: &source_label,
                            manifest_permissions: &verified.manifest.permissions,
                            channel_id: None,
                        };
                        match self.room_plugin_trust_store.evaluate(&check) {
                            TrustEvaluation::Trusted { updated_record } => {
                                let granted = updated_record.granted_permissions.clone();
                                self.room_plugin_trust_store
                                    .apply_trusted_update(updated_record);
                                let _ = self.room_plugin_trust_store.save();
                                self.launch_verified_web_ext(
                                    verified,
                                    granted,
                                    LaunchSource::User,
                                    LOCAL_SERVER_ORIGIN.to_string(),
                                    None,
                                    None,
                                    handle,
                                );
                            }
                            TrustEvaluation::NeedsConfirmation {
                                reasons,
                                previous_record,
                            } => {
                                let manifest = verified.manifest.clone();
                                let signature_status = verified.signature_status;
                                let key_id = verified.key_id.clone();
                                self.plugin_trust_modal = Some(PluginTrustModalState {
                                    server_origin: LOCAL_SERVER_ORIGIN.to_string(),
                                    server_name: "本地已安装插件".to_string(),
                                    channel_id: None,
                                    channel_name: None,
                                    package_source: pkg_source,
                                    manifest,
                                    signature_status,
                                    key_id,
                                    admin_note: None,
                                    reasons,
                                    previous_record,
                                    payload: PendingPluginTrustPayload::UserInstalled {
                                        package: Box::new(verified),
                                    },
                                    tokio_handle: handle,
                                    finalizing: false,
                                });
                            }
                        }
                    }
                    Err(err) => {
                        self.plugin_v2_notice =
                            Some((true, format!("{plugin_id} 加载期复验失败，已拒绝打开: {err}")));
                    }
                }
                Task::none()
            }
            Message::CloseWebExtPlugin(plugin_id) => {
                self.open_web_ext_ids.remove(&plugin_id);
                self.open_web_ext_meta.remove(&plugin_id);
                self.web_ext_mgr
                    .close_plugin(&plugin_id, ClosingReason::UserClosed);
                self.plugin_v2_notice = Some((false, format!("已关闭插件窗口：{plugin_id}")));
                Task::none()
            }
            Message::ClickRoomPlugin { channel_id, plugin } => {
                self.start_prepare_room_plugin_task(channel_id, plugin)
            }
            Message::RoomPluginPrepared {
                channel_id,
                plugin,
                result,
                tokio_handle,
            } => {
                self.room_plugin_busy_ids.remove(&plugin.id);
                match result {
                    Ok(prepared) => {
                        // Guard against logout, server switch, or channel.updated
                        // removing/mutating the declaration while downloading.
                        let same_server = self.user.is_some()
                            && self.current_server_origin_opt().as_deref()
                                == Some(prepared.server_origin.as_str());
                        if !same_server {
                            return Task::none();
                        }
                        let ch_still_matches = self
                            .channels
                            .iter()
                            .find(|c| c.id == channel_id)
                            .is_some_and(|ch| {
                                effective_room_plugins(ch)
                                    .iter()
                                    .any(|rp| rp == &plugin)
                            });
                        if !ch_still_matches {
                            self.notice = Some(format!(
                                "频道房间插件 {} 声明已移除或变更，请重新点击打开",
                                plugin.id
                            ));
                            return Task::none();
                        }

                        let source_key = prepared.package_source.canonical_key();
                        let source_label = prepared.package_source.display_label();
                        let check = TrustCheckInput {
                            server_origin: &prepared.server_origin,
                            plugin_id: &prepared.manifest.id,
                            plugin_name: &prepared.manifest.name,
                            version: &prepared.manifest.version,
                            key_id: prepared.key_id.as_deref(),
                            signature_status: prepared.signature_status,
                            package_source_key: &source_key,
                            package_source_label: &source_label,
                            manifest_permissions: &prepared.manifest.permissions,
                            channel_id: Some(&channel_id),
                        };

                        match self.room_plugin_trust_store.evaluate(&check) {
                            TrustEvaluation::Trusted { updated_record } => {
                                let server_origin = prepared.server_origin.clone();
                                let package_source = prepared.package_source.clone();
                                let opened_decl = Some(prepared.declaration.clone());
                                let opts = self.build_room_plugin_verify_options(&server_origin);
                                let room_cache = self.room_plugin_cache.clone();
                                self.room_plugin_busy_ids.insert(plugin.id.clone());

                                return Task::perform(
                                    async move {
                                        let mat = tokio::task::spawn_blocking(move || {
                                            prepared.materialize_verified(&room_cache, &opts)
                                        })
                                        .await
                                        .unwrap_or_else(|e| {
                                            Err(PluginError::new(
                                                PluginErrorCode::PluginPackageInvalid,
                                                format!("materialize worker panicked: {e}"),
                                            ))
                                        });
                                        (
                                            server_origin,
                                            Some(channel_id),
                                            opened_decl,
                                            package_source,
                                            mat,
                                            tokio_handle,
                                            Some(updated_record),
                                        )
                                    },
                                    |(
                                        server_origin,
                                        channel_id,
                                        opened_decl,
                                        package_source,
                                        result,
                                        tokio_handle,
                                        pending_trusted_update,
                                    )| {
                                        Message::RoomPluginMaterialized {
                                            server_origin,
                                            channel_id,
                                            opened_decl,
                                            launch_source: LaunchSource::RoomPlugin,
                                            package_source,
                                            result,
                                            tokio_handle,
                                            save_approved_trust: false,
                                            pending_trusted_update,
                                        }
                                    },
                                );
                            }
                            TrustEvaluation::NeedsConfirmation {
                                reasons,
                                previous_record,
                            } => {
                                let server_name = self
                                    .server_info
                                    .as_ref()
                                    .map(|s| s.name.clone())
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| {
                                        display_server_host(&prepared.server_origin)
                                    });
                                let channel_name = self
                                    .channels
                                    .iter()
                                    .find(|c| c.id == channel_id)
                                    .map(|c| c.name.clone())
                                    .unwrap_or_else(|| channel_id.clone());
                                let server_origin = prepared.server_origin.clone();
                                let package_source = prepared.package_source.clone();
                                let manifest = prepared.manifest.clone();
                                let signature_status = prepared.signature_status;
                                let key_id = prepared.key_id.clone();
                                let admin_note = prepared
                                    .declaration
                                    .note
                                    .clone()
                                    .filter(|s| !s.trim().is_empty());

                                self.notice = None;
                                self.plugin_trust_modal = Some(PluginTrustModalState {
                                    server_origin,
                                    server_name,
                                    channel_id: Some(channel_id.clone()),
                                    channel_name: Some(channel_name),
                                    package_source,
                                    manifest,
                                    signature_status,
                                    key_id,
                                    admin_note,
                                    reasons,
                                    previous_record,
                                    payload: PendingPluginTrustPayload::RoomPlugin {
                                        channel_id,
                                        prepared,
                                    },
                                    tokio_handle,
                                    finalizing: false,
                                });
                            }
                        }
                    }
                    Err(err) => {
                        // Spec §8.4 #3: unconfirmed custom server key triggers docs#1 §4.2
                        // key confirmation first; denying cancels with PLUGIN_TRUST_DENIED.
                        if err.code == PluginErrorCode::PluginSignatureUntrustedKey {
                            if let (Some((kid, pk)), Some(srv_info)) =
                                (&err.untrusted_key, &self.server_info)
                            {
                                let srv_url = SavedServer::normalized_url(&self.server_url);
                                let index_revoked = self
                                    .plugin_registry_index
                                    .as_ref()
                                    .map(|i| i.revoked_key_ids())
                                    .unwrap_or_default();
                                let pending = self.plugin_trust_store.pending_server_keys(
                                    &srv_url,
                                    &srv_info.plugin_trusted_keys,
                                    &index_revoked,
                                );
                                if pending.iter().any(|p| p.key_id == *kid && p.public_key == *pk)
                                {
                                    let reg_url = self
                                        .plugin_registry_resolved
                                        .as_ref()
                                        .map(|r| r.url.clone())
                                        .unwrap_or_default();
                                    self.trust_key_prompt = Some(TrustKeyPromptState {
                                        server_url: srv_url.clone(),
                                        server_name: if srv_info.name.trim().is_empty() {
                                            srv_url
                                        } else {
                                            srv_info.name.clone()
                                        },
                                        registry_url: reg_url,
                                        key_id: kid.clone(),
                                        public_key: pk.clone(),
                                        pending_install: None,
                                        pending_room_plugin: Some((channel_id, plugin)),
                                    });
                                    return Task::none();
                                }
                            }
                        }
                        let msg = format!("无法打开房间插件 {}：{err}", plugin.id);
                        self.plugin_v2_notice = Some((true, msg.clone()));
                        self.notice = Some(msg);
                    }
                }
                Task::none()
            }
            Message::DenyPluginTrust => {
                self.deny_plugin_trust_modal();
                Task::none()
            }
            Message::ApprovePluginTrust => {
                let Some(mut modal) = self.plugin_trust_modal.take() else {
                    return Task::none();
                };
                if modal.finalizing {
                    self.plugin_trust_modal = Some(modal);
                    return Task::none();
                }
                match modal.payload {
                    PendingPluginTrustPayload::UserInstalled { package } => {
                        let source_key = modal.package_source.canonical_key();
                        let source_label = modal.package_source.display_label();
                        let check = TrustCheckInput {
                            server_origin: LOCAL_SERVER_ORIGIN,
                            plugin_id: &package.manifest.id,
                            plugin_name: &package.manifest.name,
                            version: &package.manifest.version,
                            key_id: package.key_id.as_deref(),
                            signature_status: package.signature_status,
                            package_source_key: &source_key,
                            package_source_label: &source_label,
                            manifest_permissions: &package.manifest.permissions,
                            channel_id: None,
                        };
                        let approved_rec = match self.room_plugin_trust_store.approve(&check) {
                            Ok(rec) => rec,
                            Err(e) => {
                                self.plugin_v2_notice =
                                    Some((true, format!("保存信任记录失败: {e}")));
                                return Task::none();
                            }
                        };
                        let _ = self.room_plugin_trust_store.save();
                        self.launch_verified_web_ext(
                            *package,
                            approved_rec.granted_permissions,
                            LaunchSource::User,
                            LOCAL_SERVER_ORIGIN.to_string(),
                            None,
                            None,
                            modal.tokio_handle,
                        );
                        Task::none()
                    }
                    PendingPluginTrustPayload::RoomPlugin {
                        channel_id,
                        prepared,
                    } => {
                        modal.finalizing = true;
                        let server_origin = prepared.server_origin.clone();
                        let package_source = prepared.package_source.clone();
                        let opened_decl = Some(prepared.declaration.clone());
                        let plugin_id = prepared.manifest.id.clone();
                        let opts = self.build_room_plugin_verify_options(&server_origin);
                        let room_cache = self.room_plugin_cache.clone();
                        let handle = modal.tokio_handle.clone();
                        self.room_plugin_busy_ids.insert(plugin_id.clone());
                        self.notice = Some(format!("正在解包并启动房间插件 {plugin_id}..."));

                        Task::perform(
                            async move {
                                let mat = tokio::task::spawn_blocking(move || {
                                    prepared.materialize_verified(&room_cache, &opts)
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    Err(PluginError::new(
                                        PluginErrorCode::PluginPackageInvalid,
                                        format!("materialize worker panicked: {e}"),
                                    ))
                                });
                                (
                                    server_origin,
                                    Some(channel_id),
                                    opened_decl,
                                    package_source,
                                    mat,
                                    handle,
                                )
                            },
                            |(
                                server_origin,
                                channel_id,
                                opened_decl,
                                package_source,
                                result,
                                tokio_handle,
                            )| {
                                Message::RoomPluginMaterialized {
                                    server_origin,
                                    channel_id,
                                    opened_decl,
                                    launch_source: LaunchSource::RoomPlugin,
                                    package_source,
                                    result,
                                    tokio_handle,
                                    save_approved_trust: true,
                                    pending_trusted_update: None,
                                }
                            },
                        )
                    }
                }
            }
            Message::RoomPluginMaterialized {
                server_origin,
                channel_id,
                opened_decl,
                launch_source,
                package_source,
                result,
                tokio_handle,
                save_approved_trust,
                pending_trusted_update,
            } => {
                if let Some(decl) = &opened_decl {
                    self.room_plugin_busy_ids.remove(&decl.id);
                }
                match result {
                    Ok(installed) => {
                        self.room_plugin_busy_ids.remove(&installed.manifest.id);
                        if launch_source == LaunchSource::RoomPlugin {
                            let same_server = self.user.is_some()
                                && self.current_server_origin_opt().as_deref()
                                    == Some(server_origin.as_str());
                            if !same_server {
                                return Task::none();
                            }
                        }
                        if let Some(cid) = &channel_id {
                            let still_present = self
                                .channels
                                .iter()
                                .find(|c| c.id == *cid)
                                .is_some_and(|ch| {
                                    effective_room_plugins(ch).iter().any(|rp| {
                                        if let Some(expected_decl) = &opened_decl {
                                            rp == expected_decl
                                        } else {
                                            rp.id == installed.manifest.id
                                        }
                                    })
                                });
                            if !still_present {
                                self.notice = Some(format!(
                                    "频道房间插件 {} 声明已移除或变更，未启动窗口",
                                    installed.manifest.id
                                ));
                                return Task::none();
                            }
                        }
                        let granted_permissions = if save_approved_trust {
                            let source_key = package_source.canonical_key();
                            let source_label = package_source.display_label();
                            let check = TrustCheckInput {
                                server_origin: &server_origin,
                                plugin_id: &installed.manifest.id,
                                plugin_name: &installed.manifest.name,
                                version: &installed.manifest.version,
                                key_id: installed.key_id.as_deref(),
                                signature_status: installed.signature_status,
                                package_source_key: &source_key,
                                package_source_label: &source_label,
                                manifest_permissions: &installed.manifest.permissions,
                                channel_id: channel_id.as_deref(),
                            };
                            match self.room_plugin_trust_store.approve(&check) {
                                Ok(rec) => {
                                    let _ = self.room_plugin_trust_store.save();
                                    rec.granted_permissions
                                }
                                Err(e) => {
                                    self.plugin_v2_notice =
                                        Some((true, format!("保存房间插件信任记录失败: {e}")));
                                    return Task::none();
                                }
                            }
                        } else if let Some(updated_rec) = pending_trusted_update {
                            let granted = updated_rec.granted_permissions.clone();
                            self.room_plugin_trust_store
                                .apply_trusted_update(updated_rec);
                            let _ = self.room_plugin_trust_store.save();
                            granted
                        } else {
                            installed.manifest.permissions.clone()
                        };
                        self.launch_verified_web_ext(
                            installed,
                            granted_permissions,
                            launch_source,
                            server_origin,
                            channel_id,
                            opened_decl,
                            tokio_handle,
                        );
                    }
                    Err(err) => {
                        let msg = format!("解包或复验房间插件失败：{err}");
                        self.plugin_v2_notice = Some((true, msg.clone()));
                        self.notice = Some(msg);
                    }
                }
                Task::none()
            }
            Message::RevokeRoomPluginTrust {
                server_origin,
                plugin_id,
            } => {
                if self
                    .room_plugin_trust_store
                    .revoke(&server_origin, &plugin_id)
                {
                    let _ = self.room_plugin_trust_store.save();
                }
                let should_close = self
                    .open_web_ext_meta
                    .get(&plugin_id)
                    .is_some_and(|info| info.server_origin == server_origin);
                if should_close {
                    self.open_web_ext_ids.remove(&plugin_id);
                    self.open_web_ext_meta.remove(&plugin_id);
                    self.web_ext_mgr
                        .close_plugin(&plugin_id, ClosingReason::PermissionRevoked);
                }
                let msg = format!(
                    "已撤销 {} 在 {} 上的授权（若窗口已打开已立即关闭）",
                    plugin_id,
                    display_server_host(&server_origin)
                );
                self.plugin_v2_notice = Some((false, msg.clone()));
                self.notice = Some(msg);
                Task::none()
            }
            Message::RevokeAllRoomPluginsForServer(server_origin) => {
                let revoked = self
                    .room_plugin_trust_store
                    .revoke_all_for_server(&server_origin);
                let _ = self.room_plugin_trust_store.save();
                for pid in &revoked {
                    if self
                        .open_web_ext_meta
                        .get(pid)
                        .is_some_and(|info| info.server_origin == server_origin)
                    {
                        self.open_web_ext_ids.remove(pid);
                        self.open_web_ext_meta.remove(pid);
                        self.web_ext_mgr
                            .close_plugin(pid, ClosingReason::PermissionRevoked);
                    }
                }
                let msg = format!(
                    "已撤销 {} 上的全部 {} 项插件授权",
                    display_server_host(&server_origin),
                    revoked.len()
                );
                self.plugin_v2_notice = Some((false, msg.clone()));
                self.notice = Some(msg);
                Task::none()
            }
            Message::PickLocalRhplugin => Task::perform(
                async move {
                    let file = rfd::AsyncFileDialog::new()
                        .set_title("选择本地 .rhplugin 插件包")
                        .add_filter("RushHush Plugin Package", &["rhplugin"])
                        .pick_file()
                        .await;
                    file.map(|f| f.path().to_path_buf())
                },
                Message::LocalRhpluginPicked,
            ),
            Message::LocalRhpluginPicked(Some(path)) => self.install_local_rhplugin_task(path),
            Message::LocalRhpluginPicked(None) => Task::none(),
            Message::OpenTrustServerKeyPrompt(pending_key) => {
                let reg_url = self
                    .plugin_registry_resolved
                    .as_ref()
                    .map(|r| r.url.clone())
                    .unwrap_or_default();
                let server_name = self
                    .server_info
                    .as_ref()
                    .map(|s| s.name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| pending_key.server_url.clone());
                self.trust_key_prompt = Some(TrustKeyPromptState {
                    server_url: pending_key.server_url,
                    server_name,
                    registry_url: reg_url,
                    key_id: pending_key.key_id,
                    public_key: pending_key.public_key,
                    pending_install: None,
                    pending_room_plugin: None,
                });
                Task::none()
            }
            Message::ConfirmTrustServerKey => {
                let Some(prompt) = self.trust_key_prompt.take() else {
                    return Task::none();
                };
                match self.plugin_trust_store.confirm_server_key(
                    &prompt.server_url,
                    Some(&prompt.registry_url),
                    &prompt.public_key,
                ) {
                    Ok(_) => {
                        let _ = self.plugin_trust_store.save();
                        self.plugin_v2_notice = Some((
                            false,
                            format!("已确认信任服务器公钥 {}", prompt.key_id),
                        ));
                        let mut tasks = self.sync_plugin_host_security();
                        if let Some(entry) = prompt.pending_install {
                            tasks.push(self.start_registry_install_task(entry));
                        }
                        if let Some((ch_id, rp)) = prompt.pending_room_plugin {
                            tasks.push(self.start_prepare_room_plugin_task(ch_id, rp));
                        }
                        if !tasks.is_empty() {
                            return Task::batch(tasks);
                        }
                    }
                    Err(e) => {
                        self.plugin_v2_notice = Some((true, format!("信任公钥失败: {e}")));
                    }
                }
                Task::none()
            }
            Message::DenyTrustServerKey => {
                self.trust_key_prompt = None;
                self.plugin_v2_notice = Some((
                    true,
                    format!(
                        "{}: 已拒绝信任服务器自定义公钥，操作已取消",
                        PluginErrorCode::PluginTrustDenied
                    ),
                ));
                Task::none()
            }
            Message::UnconfirmServerKey(srv_url, key_id) => {
                if self
                    .plugin_trust_store
                    .unconfirm_server_key(&srv_url, &key_id)
                {
                    let _ = self.plugin_trust_store.save();
                    if !self.plugin_developer_mode {
                        let norm_origin = normalize_server_origin(&srv_url).ok();
                        let affected: Vec<String> = self
                            .open_web_ext_meta
                            .iter()
                            .filter(|(_, info)| {
                                info.key_id.as_deref() == Some(key_id.as_str())
                                    && (norm_origin.as_deref() == Some(info.server_origin.as_str())
                                        || info.server_origin == LOCAL_SERVER_ORIGIN)
                            })
                            .map(|(pid, _)| pid.clone())
                            .collect();
                        for pid in affected {
                            self.open_web_ext_ids.remove(&pid);
                            self.open_web_ext_meta.remove(&pid);
                            self.web_ext_mgr
                                .close_plugin(&pid, ClosingReason::PermissionRevoked);
                        }
                    }
                    self.plugin_v2_notice =
                        Some((false, format!("已取消信任服务器公钥 {key_id}")));
                    let tasks = self.sync_plugin_host_security();
                    if !tasks.is_empty() {
                        return Task::batch(tasks);
                    }
                }
                Task::none()
            }
            Message::RevokePluginKey(key_id) => {
                match self.plugin_trust_store.revoke_key(&key_id) {
                    Ok(()) => {
                        let _ = self.plugin_trust_store.save();
                        let revoked_lower = key_id.trim().to_ascii_lowercase();
                        let affected_open: Vec<String> = self
                            .open_web_ext_meta
                            .iter()
                            .filter(|(_, info)| {
                                info.key_id.as_deref() == Some(revoked_lower.as_str())
                            })
                            .map(|(pid, _)| pid.clone())
                            .collect();
                        for pid in affected_open {
                            self.open_web_ext_ids.remove(&pid);
                            self.open_web_ext_meta.remove(&pid);
                            self.web_ext_mgr
                                .close_plugin(&pid, ClosingReason::PermissionRevoked);
                        }
                        self.plugin_v2_notice = Some((
                            false,
                            format!("已永久吊销公钥 {key_id}（开发者模式也将拒绝）"),
                        ));
                        let tasks = self.sync_plugin_host_security();
                        if !tasks.is_empty() {
                            return Task::batch(tasks);
                        }
                    }
                    Err(e) => {
                        self.plugin_v2_notice = Some((true, format!("吊销失败: {e}")));
                    }
                }
                Task::none()
            }
            Message::PluginUiButton {
                plugin_id,
                slot,
                control_id,
            } => {
                self.plugin_host.send_ui_action(
                    &plugin_id,
                    slot,
                    &control_id,
                    "click",
                    serde_json::Value::Null,
                );
                let tasks = self.handle_host_events();
                if tasks.is_empty() {
                    Task::none()
                } else {
                    Task::batch(tasks)
                }
            }
            Message::PluginUiToggle {
                plugin_id,
                slot,
                control_id,
                value,
            } => {
                self.plugin_ui_drafts
                    .set_toggle(&plugin_id, slot, &control_id, value);
                self.plugin_host.send_ui_action(
                    &plugin_id,
                    slot,
                    &control_id,
                    "change",
                    serde_json::Value::Bool(value),
                );
                Task::none()
            }
            Message::PluginUiSlider {
                plugin_id,
                slot,
                control_id,
                value,
            } => {
                self.plugin_ui_drafts
                    .set_slider(&plugin_id, slot, &control_id, value);
                self.plugin_host.send_ui_action(
                    &plugin_id,
                    slot,
                    &control_id,
                    "change",
                    serde_json::json!(value),
                );
                Task::none()
            }
            Message::PluginUiSelect {
                plugin_id,
                slot,
                control_id,
                value,
            } => {
                self.plugin_ui_drafts
                    .set_select(&plugin_id, slot, &control_id, &value);
                self.plugin_host.send_ui_action(
                    &plugin_id,
                    slot,
                    &control_id,
                    "change",
                    serde_json::Value::String(value),
                );
                Task::none()
            }
            Message::PluginUiText {
                plugin_id,
                slot,
                control_id,
                value,
            } => {
                self.plugin_ui_drafts
                    .set_text(&plugin_id, slot, &control_id, &value);
                self.plugin_host.send_ui_action(
                    &plugin_id,
                    slot,
                    &control_id,
                    "change",
                    serde_json::Value::String(value),
                );
                Task::none()
            }

            Message::NoiseModeChanged(opt) => {
                self.noise_mode = opt;
                if opt != UiNoiseOption::Off {
                    self.last_active_noise = opt;
                }
                self.sync_native_audio_if_active();
                self.persist_config();
                Task::none()
            }
            Message::HighPassToggled(v) => {
                self.high_pass_on = v;
                self.sync_native_audio_if_active();
                self.persist_config();
                Task::none()
            }
            Message::GateToggled(v) => {
                self.gate_enabled = v;
                self.sync_native_audio_if_active();
                self.persist_config();
                Task::none()
            }
            Message::VadThresholdChanged(v) => {
                self.vad_threshold = v;
                self.sync_native_audio_if_active();
                self.persist_config();
                Task::none()
            }
            Message::PrivacyToggled(v) => {
                self.privacy_relay_only = v;
                self.sync_voice_p2p_with_game_lan();
                if let (Some(ws), Some(ch)) = (&self.ws, &self.joined_voice_id) {
                    ws.send_request_transport(ch, None, v);
                }
                self.persist_config();
                Task::none()
            }
            Message::SendBitratePrefChanged(pref) => {
                self.send_bitrate_pref = pref;
                self.adaptive_tier_cap = None;
                self.adaptive_high_rtt_count = 0;
                self.adaptive_good_count = 0;
                self.apply_effective_audio_tier();
                self.persist_config();
                Task::none()
            }
            Message::AdaptiveBitrateToggled(v) => {
                self.adaptive_bitrate = v;
                if !v {
                    self.adaptive_tier_cap = None;
                }
                self.adaptive_high_rtt_count = 0;
                self.adaptive_good_count = 0;
                self.apply_effective_audio_tier();
                self.persist_config();
                Task::none()
            }
            Message::PttToggled(v) => {
                self.ptt_enabled = v;
                self.ptt_held = false;
                if v && self.joined_voice_id.is_some() {
                    self.muted = true;
                    self.runtime.native_audio_set_muted(true);
                    self.send_voice_state_now();
                }
                self.persist_config();
                Task::none()
            }
            Message::PttKeySelected(k) => {
                self.ptt_key = k.clone();
                let _ = self.runtime.set_ptt_key(k);
                self.persist_config();
                Task::none()
            }
            Message::CuesToggled(v) => {
                self.cues_enabled = v;
                self.runtime.native_audio_set_cues_enabled(v);
                self.persist_config();
                Task::none()
            }
            Message::AllowPluginAudioInjectToggled(v) => {
                self.allow_plugin_audio_inject = v;
                self.runtime.native_audio_set_plugin_audio_inject(v);
                self.persist_config();
                Task::none()
            }
            Message::PluginAudioGainChanged(v) => {
                let clamped = v.clamp(0.0, 1.0);
                self.plugin_audio_gain = clamped;
                self.runtime.native_audio_set_plugin_audio_gain(clamped);
                self.persist_config();
                Task::none()
            }
            Message::CloseToTrayToggled(v) => {
                self.close_to_tray = v;
                self.persist_config();
                Task::none()
            }
            Message::OverlayEnabledToggled(v) => {
                self.overlay_enabled = v;
                let _ = self.runtime.set_overlay_enabled(v);
                self.active_popover = None;
                self.persist_config();
                self.sync_overlay_window()
            }
            Message::OverlayLockedToggled(locked) => self.apply_overlay_lock_state(locked),
            Message::OverlayAutoVoiceOnlyToggled(v) => {
                self.overlay_auto_voice_only = v;
                self.persist_config();
                self.sync_overlay_window()
            }
            Message::OverlaySpeakingOnlyToggled(v) => {
                self.overlay_speaking_only = v;
                self.persist_config();
                self.sync_overlay_window()
            }
            Message::OverlayShowHeaderToggled(v) => {
                self.overlay_show_header = v;
                self.persist_config();
                self.sync_overlay_window()
            }
            Message::OverlayAnchorSelected(anchor) => {
                self.overlay_anchor = anchor;
                let target_h = self.overlay_target_height();
                let (x, y) = overlay::compute_anchor_position(
                    anchor,
                    self.overlay_monitor_size.width,
                    self.overlay_monitor_size.height,
                    overlay::OVERLAY_WIDTH,
                    target_h,
                    self.overlay_x,
                    self.overlay_y,
                    overlay::OVERLAY_MARGIN,
                );
                self.overlay_x = x;
                self.overlay_y = y;
                self.persist_config();
                if let Some(oid) = self.overlay_window_id {
                    window::move_to(oid, Point::new(x, y))
                } else {
                    Task::none()
                }
            }
            Message::OverlayOpacityChanged(v) => {
                self.overlay_opacity = v.clamp(0.40, 1.0);
                self.persist_config();
                Task::none()
            }
            Message::OverlayMaxMembersChanged(n) => {
                self.overlay_max_members = n.clamp(2, 16);
                self.persist_config();
                self.sync_overlay_window()
            }
            Message::OverlayToggleHotkeyChanged(k) => {
                self.overlay_toggle_hotkey = k;
                self.overlay_toggle_held = false;
                self.persist_config();
                Task::none()
            }
            Message::OverlayLockHotkeyChanged(k) => {
                self.overlay_lock_hotkey = k;
                self.overlay_lock_held = false;
                self.persist_config();
                Task::none()
            }
            Message::OverlayDragStart => {
                if !self.overlay_locked {
                    if let Some(oid) = self.overlay_window_id {
                        return window::drag(oid);
                    }
                }
                Task::none()
            }
            Message::InputDeviceSelected(d) => {
                self.selected_input = d;
                self.persist_config();
                if self.native_test_on && self.joined_voice_id.is_none() {
                    if let Ok(m) = self
                        .runtime
                        .native_audio_start(self.build_native_audio_cfg(true))
                    {
                        self.native_metrics = m;
                    }
                }
                Task::none()
            }
            Message::OutputDeviceSelected(d) => {
                self.selected_output = d;
                self.persist_config();
                if self.native_test_on && self.joined_voice_id.is_none() {
                    if let Ok(m) = self
                        .runtime
                        .native_audio_start(self.build_native_audio_cfg(true))
                    {
                        self.native_metrics = m;
                    }
                }
                Task::none()
            }
            Message::RefreshAudioDevices => {
                let (ins, outs) = load_device_choices(&self.runtime);
                self.input_devices = ins;
                self.output_devices = outs;
                Task::none()
            }
            Message::ToggleNativeLoopback => {
                if self.joined_voice_id.is_some() {
                    self.native_test_on = !self.native_test_on;
                    self.sync_native_audio_if_active();
                    return Task::none();
                }
                if self.native_test_on {
                    self.native_metrics = self.runtime.native_audio_stop();
                    self.native_test_on = false;
                } else {
                    match self
                        .runtime
                        .native_audio_start(self.build_native_audio_cfg(true))
                    {
                        Ok(m) => {
                            self.native_metrics = m;
                            self.native_test_on = true;
                        }
                        Err(e) => {
                            self.notice = Some(format!("原生音频启动失败：{e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::PeerGainChanged(uid, val) => {
                if val > 0.0 {
                    self.peer_prev_gains.insert(uid.clone(), val);
                }
                self.peer_gains.insert(uid.clone(), val);
                self.runtime.native_audio_set_peer_gain(uid, val / 100.0);
                Task::none()
            }

            // Admin channel config & password join
            Message::EscapePressed => {
                if self.plugin_trust_modal.is_some() {
                    self.deny_plugin_trust_modal();
                } else if self.trust_key_prompt.is_some() {
                    self.trust_key_prompt = None;
                    self.plugin_v2_notice = Some((
                        true,
                        format!(
                            "{}: 已拒绝信任服务器自定义公钥，操作已取消",
                            PluginErrorCode::PluginTrustDenied
                        ),
                    ));
                } else if self.image_preview.is_some() {
                    self.image_preview = None;
                } else if self.edit_nick_user.is_some() {
                    self.edit_nick_user = None;
                    self.edit_nick_error = None;
                } else if self.confirm_delete_channel_id.is_some() {
                    self.confirm_delete_channel_id = None;
                } else if self.member_ctx_menu.is_some() {
                    self.member_ctx_menu = None;
                } else if self.channel_ctx_menu.is_some() {
                    self.channel_ctx_menu = None;
                } else if self.join_pwd_channel.is_some() {
                    self.join_pwd_channel = None;
                } else if self.edit_ch_pwd_open {
                    self.edit_ch_pwd_open = false;
                } else if self.edit_ch_confirm_delete {
                    self.edit_ch_confirm_delete = false;
                } else if self.edit_ch_id.is_some() {
                    self.edit_ch_id = None;
                } else if self.create_ch_open {
                    self.create_ch_open = false;
                }
                Task::none()
            }
            Message::EnterPressed => {
                // Spec §9.2: Default focus is on "Deny", so pressing Enter while a
                // trust confirmation dialog is active safely denies (never auto-approves).
                if self.plugin_trust_modal.is_some() {
                    self.deny_plugin_trust_modal();
                } else if self.trust_key_prompt.is_some() {
                    self.trust_key_prompt = None;
                    self.plugin_v2_notice = Some((
                        true,
                        format!(
                            "{}: 已拒绝信任服务器自定义公钥，操作已取消",
                            PluginErrorCode::PluginTrustDenied
                        ),
                    ));
                }
                Task::none()
            }
            Message::CursorMoved(win_id, p) => {
                if self.main_window_id == Some(win_id) {
                    self.cursor_pos = p;
                }
                Task::none()
            }
            Message::WindowResized(win_id, sz) => {
                if self.main_window_id == Some(win_id) {
                    self.window_size = sz;
                }
                Task::none()
            }
            Message::OpenMemberCtxMenu {
                channel_id,
                user_id,
                display_name,
                server_muted,
            } => {
                self.channel_ctx_menu = None;
                let role = self
                    .online_users
                    .iter()
                    .find(|u| u.id == user_id)
                    .map(|u| u.role.clone())
                    .unwrap_or_default();
                self.member_ctx_menu = Some(MemberCtxState {
                    x: self.cursor_pos.x,
                    y: self.cursor_pos.y,
                    channel_id,
                    user_id,
                    display_name,
                    role,
                    server_muted,
                    submenu: MemberCtxSubmenu::None,
                    confirm_ban: false,
                });
                Task::none()
            }
            Message::CloseMemberCtxMenu => {
                self.member_ctx_menu = None;
                Task::none()
            }
            Message::MemberCtxMention(name) => {
                self.member_ctx_menu = None;
                if !self.chat_draft.is_empty() && !self.chat_draft.ends_with(' ') {
                    self.chat_draft.push(' ');
                }
                self.chat_draft.push('@');
                self.chat_draft.push_str(&name);
                self.chat_draft.push(' ');
                self.center_tab = CenterTab::Voice;
                Task::batch([
                    operation::focus(self.chat_input_id.clone()),
                    operation::move_cursor_to_end(self.chat_input_id.clone()),
                ])
            }
            Message::MemberCtxToggleLocalMute(uid) => {
                let cur = *self.peer_gains.get(&uid).unwrap_or(&100.0);
                let next = if cur > 0.0 {
                    self.peer_prev_gains.insert(uid.clone(), cur);
                    0.0
                } else {
                    *self.peer_prev_gains.get(&uid).unwrap_or(&100.0)
                };
                self.peer_gains.insert(uid.clone(), next);
                self.runtime.native_audio_set_peer_gain(uid, next / 100.0);
                Task::none()
            }
            Message::MemberCtxSubmenuChanged(sub) => {
                if let Some(st) = self.member_ctx_menu.as_mut() {
                    st.submenu = if st.submenu == sub {
                        MemberCtxSubmenu::None
                    } else {
                        sub
                    };
                }
                Task::none()
            }
            Message::MemberCtxConfirmBanToggled(v) => {
                if let Some(st) = self.member_ctx_menu.as_mut() {
                    st.confirm_ban = v;
                }
                Task::none()
            }
            Message::ModMuteMember(ch_id, uid, muted) => {
                self.member_ctx_menu = None;
                Task::perform(
                    api_client::mute_member(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        uid,
                        muted,
                    ),
                    Message::ModMuteResult,
                )
            }
            Message::ModMuteResult(res) => {
                match res {
                    Ok((ch_id, uid, muted)) => {
                        if let Some(list) = self.voice_states.get_mut(&ch_id) {
                            if let Some(m) = list.iter_mut().find(|x| x.user_id == uid) {
                                m.server_muted = muted;
                            }
                        }
                        self.notice = Some(if muted {
                            "已静音该成员麦克风。".to_string()
                        } else {
                            "已解除该成员静音。".to_string()
                        });
                    }
                    Err(e) => self.notice = Some(format!("静音操作失败：{e}")),
                }
                Task::none()
            }
            Message::ModKickMember(ch_id, uid) => {
                self.member_ctx_menu = None;
                Task::perform(
                    api_client::kick_member(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        uid,
                    ),
                    Message::ModActionDone,
                )
            }
            Message::ModMoveMember(from_ch, to_ch, uid) => {
                self.member_ctx_menu = None;
                Task::perform(
                    api_client::move_member(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        from_ch,
                        to_ch,
                        uid,
                    ),
                    Message::ModActionDone,
                )
            }
            Message::ModActionDone(res) => {
                if let Err(e) = res {
                    self.notice = Some(format!("管控操作失败：{e}"));
                }
                Task::none()
            }
            Message::AdminSetMemberRole(uid, role) => {
                self.member_ctx_menu = None;
                let req = AdminUpdateUserRequest {
                    role: Some(role),
                    ..Default::default()
                };
                Task::perform(
                    api_client::admin_update_user(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        uid,
                        req,
                    ),
                    Message::AdminUpdateUserDone,
                )
            }
            Message::AdminBanMember(uid) => {
                self.member_ctx_menu = None;
                let req = AdminUpdateUserRequest {
                    banned: Some(true),
                    ..Default::default()
                };
                Task::perform(
                    api_client::admin_update_user(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        uid,
                        req,
                    ),
                    Message::AdminUpdateUserDone,
                )
            }
            Message::OpenEditMemberNick(uid, cur_name) => {
                self.member_ctx_menu = None;
                self.edit_nick_user = Some((uid, cur_name));
                self.edit_nick_error = None;
                Task::none()
            }
            Message::EditMemberNickChanged(v) => {
                if let Some((_, input)) = self.edit_nick_user.as_mut() {
                    *input = v;
                }
                self.edit_nick_error = None;
                Task::none()
            }
            Message::CloseEditMemberNick => {
                self.edit_nick_user = None;
                self.edit_nick_error = None;
                Task::none()
            }
            Message::SubmitEditMemberNick => {
                let Some((uid, raw_name)) = self.edit_nick_user.clone() else {
                    return Task::none();
                };
                let trimmed = raw_name.trim().to_string();
                let n = trimmed.chars().count();
                if n < 1 || n > 48 {
                    self.edit_nick_error = Some("昵称须为 1–48 个字符".to_string());
                    return Task::none();
                }
                let req = AdminUpdateUserRequest {
                    display_name: Some(trimmed),
                    ..Default::default()
                };
                Task::perform(
                    api_client::admin_update_user(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        uid,
                        req,
                    ),
                    Message::AdminUpdateUserDone,
                )
            }
            Message::AdminUpdateUserDone(res) => {
                match res {
                    Ok((u, banned)) => {
                        self.edit_nick_user = None;
                        self.edit_nick_error = None;
                        if banned {
                            self.online_users.retain(|x| x.id != u.id);
                            for list in self.voice_states.values_mut() {
                                list.retain(|m| m.user_id != u.id);
                            }
                            self.notice = Some(format!("已封禁并移出用户「{}」。", u.display_name));
                        } else {
                            for list in self.voice_states.values_mut() {
                                for m in list.iter_mut() {
                                    if m.user_id == u.id {
                                        m.display_name = u.display_name.clone();
                                    }
                                }
                            }
                            if let Some(slot) = self.online_users.iter_mut().find(|x| x.id == u.id)
                            {
                                *slot = u.clone();
                            }
                            self.notice = Some(format!("已更新成员「{}」。", u.display_name));
                        }
                    }
                    Err(e) => {
                        if self.edit_nick_user.is_some() {
                            self.edit_nick_error = Some(e);
                        } else {
                            self.notice = Some(format!("修改成员失败：{e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::ChannelHoverEnter(id) => {
                self.hovered_channel_id = Some(id);
                Task::none()
            }
            Message::ChannelHoverExit(id) => {
                if self.hovered_channel_id.as_deref() == Some(id.as_str()) {
                    self.hovered_channel_id = None;
                }
                Task::none()
            }
            Message::MemberHoverEnter(ch_id, uid) => {
                self.hovered_member_key = Some((ch_id, uid));
                Task::none()
            }
            Message::MemberHoverExit(ch_id, uid) => {
                if self.hovered_member_key.as_ref() == Some(&(ch_id, uid)) {
                    self.hovered_member_key = None;
                }
                Task::none()
            }
            Message::OpenChannelCtxMenu(id) => {
                if self.is_admin() {
                    self.member_ctx_menu = None;
                    self.ch_ctx_pos = self.cursor_pos;
                    self.channel_ctx_menu = Some(id);
                }
                Task::none()
            }
            Message::CloseChannelCtxMenu => {
                self.channel_ctx_menu = None;
                Task::none()
            }
            Message::OpenCreateChannel(kind) => {
                self.channel_ctx_menu = None;
                self.create_ch_open = true;
                self.create_ch_kind = if kind == "text" {
                    "text".to_string()
                } else {
                    "voice".to_string()
                };
                self.create_ch_name.clear();
                self.create_ch_mode = "auto".to_string();
                self.create_ch_audio = "voice".to_string();
                self.create_ch_p2p_max = 6;
                self.create_ch_limit = 0;
                self.create_ch_password.clear();
                self.create_ch_pwd_visible = false;
                self.create_ch_error = None;
                self.create_ch_saving = false;
                Task::none()
            }
            Message::CloseCreateChannel => {
                self.create_ch_open = false;
                Task::none()
            }
            Message::CreateChKindChanged(k) => {
                self.create_ch_kind = k;
                Task::none()
            }
            Message::CreateChNameChanged(v) => {
                self.create_ch_name = v;
                self.create_ch_error = None;
                Task::none()
            }
            Message::CreateChModeChanged(m) => {
                self.create_ch_mode = m;
                Task::none()
            }
            Message::CreateChAudioChanged(a) => {
                self.create_ch_audio = a;
                Task::none()
            }
            Message::CreateChP2pMaxChanged(v) => {
                if self.create_ch_mode != "server" {
                    self.create_ch_p2p_max = (v.round() as u32).clamp(2, 16);
                }
                Task::none()
            }
            Message::CreateChLimitChanged(v) => {
                self.create_ch_limit = (v.round().max(0.0) as u32).min(64);
                Task::none()
            }
            Message::CreateChPasswordChanged(v) => {
                self.create_ch_password = v;
                Task::none()
            }
            Message::ToggleCreateChPwdVisible => {
                self.create_ch_pwd_visible = !self.create_ch_pwd_visible;
                Task::none()
            }
            Message::SubmitCreateChannel => {
                let name = self.create_ch_name.trim().to_string();
                let len = name.chars().count();
                if !(1..=64).contains(&len) {
                    self.create_ch_error = Some("频道名称须为 1–64 个字符".to_string());
                    return Task::none();
                }
                self.create_ch_saving = true;
                self.create_ch_error = None;
                let pw = self.create_ch_password.trim().to_string();
                let req = CreateChannelRequest {
                    parent_id: None,
                    name,
                    kind: self.create_ch_kind.clone(),
                    user_limit: if self.create_ch_kind == "voice" {
                        self.create_ch_limit.min(64)
                    } else {
                        0
                    },
                    password: if self.create_ch_kind == "voice" && !pw.is_empty() {
                        Some(pw)
                    } else {
                        None
                    },
                    transport_mode: self.create_ch_mode.clone(),
                    p2p_max_peers: self.create_ch_p2p_max.clamp(2, 16),
                    audio_profile: self.create_ch_audio.clone(),
                };
                Task::perform(
                    api_client::create_channel(self.server_url.clone(), self.access_token.clone(), req),
                    Message::ChannelCreated,
                )
            }
            Message::ChannelCreated(res) => {
                self.create_ch_saving = false;
                match res {
                    Ok(ch) => {
                        if !self.channels.iter().any(|c| c.id == ch.id) {
                            self.channels.push(ch);
                            sort_channels(&mut self.channels);
                        }
                        self.create_ch_open = false;
                        self.notice = Some("已创建频道。".to_string());
                    }
                    Err(e) => self.create_ch_error = Some(e),
                }
                Task::none()
            }
            Message::OpenEditChannel(id) => {
                self.channel_ctx_menu = None;
                if let Some(ch) = self.channels.iter().find(|c| c.id == id).cloned() {
                    self.load_edit_channel_draft(&ch);
                }
                Task::none()
            }
            Message::CloseEditChannel => {
                self.edit_ch_id = None;
                self.edit_ch_pwd_open = false;
                self.edit_ch_confirm_delete = false;
                Task::none()
            }
            Message::EditChTabChanged(t) => {
                self.edit_ch_tab = t;
                Task::none()
            }
            Message::EditChNameChanged(v) => {
                self.edit_ch_name = v;
                self.edit_ch_error = None;
                Task::none()
            }
            Message::EditChPosChanged(v) => {
                self.edit_ch_pos = v;
                Task::none()
            }
            Message::EditChModeChanged(m) => {
                self.edit_ch_mode = m;
                Task::none()
            }
            Message::EditChP2pMaxChanged(v) => {
                if self.edit_ch_mode != "server" {
                    self.edit_ch_p2p_max = (v.round() as u32).clamp(2, 16);
                }
                Task::none()
            }
            Message::EditChLimitChanged(v) => {
                self.edit_ch_limit = (v.round().max(0.0) as u32).min(64);
                Task::none()
            }
            Message::EditChAudioChanged(a) => {
                self.edit_ch_audio = a;
                Task::none()
            }
            Message::ResetEditChannelDraft => {
                if let Some(id) = self.edit_ch_id.clone() {
                    if let Some(ch) = self.channels.iter().find(|c| c.id == id).cloned() {
                        self.load_edit_channel_draft(&ch);
                    }
                }
                Task::none()
            }
            Message::SubmitEditChannel => {
                let Some(ch_id) = self.edit_ch_id.clone() else {
                    return Task::none();
                };
                let name = self.edit_ch_name.trim().to_string();
                let len = name.chars().count();
                if len < 1 || len > 64 {
                    self.edit_ch_error = Some("频道名称须为 1–64 个字符".to_string());
                    return Task::none();
                }
                let is_voice = self
                    .channels
                    .iter()
                    .find(|c| c.id == ch_id)
                    .map(|c| c.kind == "voice")
                    .unwrap_or(false);
                let pos = self.edit_ch_pos.trim().parse::<i32>().unwrap_or(0);
                let req = UpdateChannelRequest {
                    name: Some(name),
                    position: Some(pos),
                    user_limit: if is_voice { Some(self.edit_ch_limit) } else { None },
                    password: None,
                    transport_mode: if is_voice {
                        Some(self.edit_ch_mode.clone())
                    } else {
                        None
                    },
                    p2p_max_peers: if is_voice {
                        Some(self.edit_ch_p2p_max.clamp(2, 16))
                    } else {
                        None
                    },
                    audio_profile: if is_voice {
                        Some(self.edit_ch_audio.clone())
                    } else {
                        None
                    },
                };
                self.edit_ch_saving = true;
                self.edit_ch_error = None;
                Task::perform(
                    api_client::update_channel(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        req,
                    ),
                    Message::ChannelUpdated,
                )
            }
            Message::ChannelUpdated(res) => {
                self.edit_ch_saving = false;
                match res {
                    Ok(ch) => {
                        let ch_id = ch.id.clone();
                        if let Some(slot) = self.channels.iter_mut().find(|c| c.id == ch_id) {
                            *slot = ch.clone();
                        }
                        sort_channels(&mut self.channels);
                        if self.edit_ch_id.as_deref() == Some(ch_id.as_str()) {
                            self.edit_ch_name = ch.name.clone();
                            self.edit_ch_pos = ch.position.to_string();
                            self.edit_ch_mode = ch.transport_mode.clone();
                            self.edit_ch_p2p_max = ch.p2p_max_peers.clamp(2, 16);
                            self.edit_ch_limit = ch.user_limit;
                            self.edit_ch_audio = ch.audio_profile.clone();
                            self.edit_ch_error = None;
                            self.edit_ch_pwd_open = false;
                            self.edit_ch_pwd_input.clear();
                        }
                        if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                            self.apply_effective_audio_tier();
                        }
                        self.notice = Some("频道配置已保存并同步。".to_string());
                    }
                    Err(e) => {
                        if self.edit_ch_pwd_open {
                            self.edit_ch_pwd_error = Some(e);
                        } else {
                            self.edit_ch_error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            Message::ToggleEditChannelPwdSwitch => {
                let Some(ch_id) = self.edit_ch_id.clone() else {
                    return Task::none();
                };
                let has_pw = self
                    .channels
                    .iter()
                    .find(|c| c.id == ch_id)
                    .map(|c| c.has_password)
                    .unwrap_or(false);
                if !has_pw {
                    self.edit_ch_pwd_open = true;
                    self.edit_ch_pwd_input.clear();
                    self.edit_ch_pwd_visible = false;
                    self.edit_ch_pwd_error = None;
                    return Task::none();
                }
                let req = UpdateChannelRequest {
                    password: Some(String::new()),
                    ..Default::default()
                };
                self.edit_ch_saving = true;
                Task::perform(
                    api_client::update_channel(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        req,
                    ),
                    Message::ChannelUpdated,
                )
            }
            Message::OpenEditChannelPwdDialog => {
                self.edit_ch_pwd_open = true;
                self.edit_ch_pwd_input.clear();
                self.edit_ch_pwd_visible = false;
                self.edit_ch_pwd_error = None;
                Task::none()
            }
            Message::CloseEditChannelPwdDialog => {
                self.edit_ch_pwd_open = false;
                Task::none()
            }
            Message::EditChPwdInputChanged(v) => {
                self.edit_ch_pwd_input = v;
                self.edit_ch_pwd_error = None;
                Task::none()
            }
            Message::ToggleEditChPwdVisible => {
                self.edit_ch_pwd_visible = !self.edit_ch_pwd_visible;
                Task::none()
            }
            Message::SubmitEditChannelPwd => {
                let Some(ch_id) = self.edit_ch_id.clone() else {
                    return Task::none();
                };
                let pw = self.edit_ch_pwd_input.trim().to_string();
                if pw.is_empty() {
                    self.edit_ch_pwd_error = Some("请输入频道密码".to_string());
                    return Task::none();
                }
                let req = UpdateChannelRequest {
                    password: Some(pw),
                    ..Default::default()
                };
                self.edit_ch_saving = true;
                self.edit_ch_pwd_error = None;
                Task::perform(
                    api_client::update_channel(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        req,
                    ),
                    Message::ChannelUpdated,
                )
            }
            Message::EditChConfirmDeleteToggled(v) => {
                self.edit_ch_confirm_delete = v;
                Task::none()
            }
            Message::RequestDeleteChannel(ch_id) => {
                self.channel_ctx_menu = None;
                self.confirm_delete_channel_id = Some(ch_id);
                Task::none()
            }
            Message::CancelDeleteChannel => {
                self.confirm_delete_channel_id = None;
                Task::none()
            }
            Message::SubmitDeleteChannel(ch_id) => {
                self.channel_ctx_menu = None;
                self.confirm_delete_channel_id = None;
                self.edit_ch_saving = true;
                Task::perform(
                    api_client::delete_channel(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                    ),
                    Message::ChannelDeleted,
                )
            }
            Message::Noop => Task::none(),
            Message::SelectSkin(id) => {
                let resolved = self.skin_registry.resolve(&id);
                self.active_skin_id = resolved.id().to_string();
                th::set_active_skin(resolved.tokens());
                self.skin_notice = Some(format!("已切换皮肤：{}", resolved.name()));
                self.persist_config();
                Task::none()
            }
            Message::CycleSkin => {
                let next = self.skin_registry.next_id(&self.active_skin_id);
                let resolved = self.skin_registry.resolve(&next);
                self.active_skin_id = resolved.id().to_string();
                th::set_active_skin(resolved.tokens());
                self.persist_config();
                Task::none()
            }
            Message::ReloadSkins => {
                self.skin_registry = th::SkinRegistry::load_all(&config_store::skins_dir());
                let resolved = self.skin_registry.resolve(&self.active_skin_id);
                self.active_skin_id = resolved.id().to_string();
                th::set_active_skin(resolved.tokens());
                self.skin_notice = Some(format!(
                    "已重新扫描皮肤（共 {} 套，含 {} 套自定义）",
                    self.skin_registry.list().len(),
                    self.skin_registry.custom_count()
                ));
                Task::none()
            }
            Message::ExportSkinTemplate => {
                let dest = config_store::skins_dir().join("custom-skin-template.json");
                let skin = self.skin_registry.resolve(&self.active_skin_id);
                match th::SkinRegistry::export_template(skin, &dest) {
                    Ok(()) => {
                        self.skin_notice = Some(format!("已导出模板：{}", dest.display()));
                    }
                    Err(e) => {
                        self.skin_notice = Some(format!("导出失败：{e}"));
                    }
                }
                Task::none()
            }
            Message::OpenSkinsFolder => {
                let dir = config_store::skins_dir();
                let _ = std::fs::create_dir_all(&dir);
                #[cfg(windows)]
                let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                #[cfg(target_os = "macos")]
                let _ = std::process::Command::new("open").arg(&dir).spawn();
                #[cfg(all(not(windows), not(target_os = "macos")))]
                let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
                Task::none()
            }
            Message::UiDensityChanged(compact) => {
                self.ui_density_compact = compact;
                th::set_compact(compact);
                self.persist_config();
                Task::none()
            }
            Message::ToggleInspector => {
                self.inspector_open = !self.inspector_open;
                self.persist_config();
                Task::none()
            }
            Message::ToggleVoiceStage => {
                self.voice_stage_collapsed = !self.voice_stage_collapsed;
                self.persist_config();
                Task::none()
            }
            Message::OpenAppearanceSettings => {
                if self.user.is_none() {
                    return self.update(Message::CycleSkin);
                } else {
                    self.center_tab = CenterTab::Settings;
                    self.settings_tab = SettingsTab::Appearance;
                }
                Task::none()
            }
            Message::TitlebarPress => {
                let Some(id) = self.main_window_id else {
                    return Task::none();
                };
                let now = Instant::now();
                let is_dbl = self
                    .last_titlebar_click
                    .map(|prev| now.duration_since(prev) <= Duration::from_millis(350))
                    .unwrap_or(false);
                if is_dbl {
                    self.last_titlebar_click = None;
                    return window::toggle_maximize(id).chain(
                        window::is_maximized(id).map(Message::WindowMaximizedChecked),
                    );
                }
                self.last_titlebar_click = Some(now);
                window::drag(id)
            }
            Message::TitlebarMinimize => {
                if let Some(id) = self.main_window_id {
                    window::minimize(id, true)
                } else {
                    Task::none()
                }
            }
            Message::TitlebarToggleMaximize => {
                if let Some(id) = self.main_window_id {
                    window::toggle_maximize(id).chain(
                        window::is_maximized(id).map(Message::WindowMaximizedChecked),
                    )
                } else {
                    Task::none()
                }
            }
            Message::WindowMaximizedChecked(m) => {
                self.window_maximized = m;
                Task::none()
            }
            Message::WindowDragResize(dir) => {
                if let Some(id) = self.main_window_id {
                    window::drag_resize(id, dir)
                } else {
                    Task::none()
                }
            }
            Message::TitlebarClose => {
                if let Some(id) = self.main_window_id {
                    if self.close_to_tray && self.joined_voice_id.is_some() {
                        return window::minimize(id, true);
                    }
                }
                self.persist_config();
                let _ = self.teardown_voice_media();
                let _ = self.runtime.native_audio_stop();
                self.web_ext_mgr.close_all(ClosingReason::HostShutdown);
                self.open_web_ext_ids.clear();
                self.plugin_host.stop_all();
                iced::exit()
            }
            Message::ChannelDeleted(res) => {
                self.edit_ch_saving = false;
                match res {
                    Ok(ch_id) => {
                        self.channels.retain(|c| c.id != ch_id);
                        self.voice_states.remove(&ch_id);
                        if self.confirm_delete_channel_id.as_deref() == Some(ch_id.as_str()) {
                            self.confirm_delete_channel_id = None;
                        }
                        if self.edit_ch_id.as_deref() == Some(ch_id.as_str()) {
                            self.edit_ch_id = None;
                            self.edit_ch_confirm_delete = false;
                            self.edit_ch_pwd_open = false;
                        }
                        if self.active_channel_id.as_deref() == Some(ch_id.as_str()) {
                            self.active_channel_id = self.channels.first().map(|c| c.id.clone());
                        }
                        let mut teardown_task = Task::none();
                        if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                            teardown_task = self.teardown_voice_media();
                            self.joined_voice_id = None;
                            if !self.native_test_on {
                                self.native_metrics = self.runtime.native_audio_stop();
                            }
                        }
                        self.notice = Some("已删除频道。".to_string());
                        return teardown_task;
                    }
                    Err(e) => self.edit_ch_error = Some(e),
                }
                Task::none()
            }
            Message::JoinPwdInputChanged(v) => {
                self.join_pwd_input = v;
                self.join_pwd_error = None;
                Task::none()
            }
            Message::CloseJoinPwdDialog => {
                self.join_pwd_channel = None;
                self.join_pwd_input.clear();
                self.join_pwd_error = None;
                Task::none()
            }
            Message::SubmitJoinWithPwd => {
                let Some(ch_id) = self.join_pwd_channel.clone() else {
                    return Task::none();
                };
                let pw = self.join_pwd_input.trim().to_string();
                if pw.is_empty() {
                    self.join_pwd_error = Some("请输入频道密码".to_string());
                    return Task::none();
                }
                self.active_channel_id = Some(ch_id.clone());
                self.center_tab = CenterTab::Voice;
                Task::perform(
                    api_client::join_channel(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        ch_id,
                        self.privacy_relay_only,
                        Some(pw),
                        self.plugin_host.active_capabilities(),
                    ),
                    Message::VoiceJoined,
                )
            }
        }
    }

    fn view(&self, win: window::Id) -> Element<'_, Message> {
        if self.overlay_window_id == Some(win) {
            return self.view_game_overlay();
        }
        let skin = self.skin_registry.resolve(&self.active_skin_id);
        let (title, subtitle, connected, skin_tip) = if self.user.is_none() {
            (
                "RushHush".to_string(),
                format!("{} · 登录", skin.name()),
                self.server_info.is_some(),
                "点击切换皮肤",
            )
        } else {
            let srv = self
                .server_info
                .as_ref()
                .map(|s| s.name.as_str())
                .unwrap_or("RushHush");
            (
                srv.to_string(),
                if self.ws_connected {
                    "已连接".to_string()
                } else {
                    "重连中...".to_string()
                },
                self.ws_connected,
                "外观与皮肤设置",
            )
        };
        let bar = frameless_titlebar(
            self.logo_handle.clone(),
            title,
            subtitle,
            connected,
            self.window_maximized,
            skin_tip,
            Message::TitlebarPress,
            Message::OpenAppearanceSettings,
            Message::TitlebarMinimize,
            Message::TitlebarToggleMaximize,
            Message::TitlebarClose,
        );
        let body = if self.user.is_none() {
            self.view_login()
        } else {
            self.view_workspace()
        };
        frameless_window_frame(
            column![bar, body]
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            self.window_maximized,
            Message::WindowDragResize,
        )
    }

    fn view_game_overlay(&self) -> Element<'_, Message> {
        let opacity = self.overlay_opacity.clamp(0.40, 1.0);
        let capsule_alpha = 0.478 * opacity; // #0000007A scaled by user opacity
        let idle_capsule_alpha = capsule_alpha * 0.65;
        let capsule_radius = Radius {
            top_left: 14.0,
            top_right: 5.0,
            bottom_right: 5.0,
            bottom_left: 14.0,
        };

        let mut root_col = column![].spacing(overlay::OVERLAY_ROW_GAP);

        if !self.overlay_locked {
            let drag_bar = container(
                row![
                    mouse_area(
                        container(
                            text("⋮⋮ 拖动调整位置")
                                .size(11)
                                .color(th::c().text_primary),
                        )
                        .width(Length::Fill)
                        .padding([4, 6]),
                    )
                    .on_press(Message::OverlayDragStart)
                    .interaction(mouse::Interaction::Grab),
                    button(text("锁定").size(10))
                        .padding([3, 8])
                        .style(th::btn_p2p)
                        .on_press(Message::OverlayLockedToggled(true)),
                    button(text("×").size(11).color(th::c().text_secondary))
                        .width(20)
                        .height(20)
                        .padding(0)
                        .style(th::btn_channel(false))
                        .on_press(Message::OverlayEnabledToggled(false)),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            )
            .height(overlay::OVERLAY_DRAG_BAR_H)
            .padding([0, 4])
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .style(th::overlay_drag_bar());
            root_col = root_col.push(drag_bar);
        }

        if self.overlay_show_header {
            let ch_name = self
                .joined_voice_id
                .as_deref()
                .and_then(|id| self.channels.iter().find(|c| c.id == id))
                .map(|c| c.name.as_str())
                .unwrap_or("未加入语音频道");
            let (tr_short, tr_color) = match self.active_transport.as_str() {
                "p2p_direct" | "p2p" => ("P2P", th::c().status_p2p),
                "p2p_relayed" => ("Relay", th::c().status_relay),
                _ => ("SFU", th::c().accent_sfu),
            };
            let meta = if self.joined_voice_id.is_some() {
                if let Some(rtt) = self.active_rtt_ms {
                    format!("{tr_short} {rtt}ms")
                } else {
                    tr_short.to_string()
                }
            } else {
                self.overlay_toggle_hotkey.clone()
            };
            let header_bg = iced::Color::from_rgba(0.0, 0.0, 0.0, (0.50 * opacity).clamp(0.15, 0.85));
            let mut header_row = row![
                container("")
                    .width(6)
                    .height(6)
                    .style(th::circle_fill(if self.joined_voice_id.is_some() {
                        tr_color
                    } else {
                        th::c().text_muted
                    })),
                text(ch_name).size(11).color(th::c().text_primary),
                container("").width(Length::Fill),
                text(meta).size(10).font(th::MONO_FONT).color(if self.joined_voice_id.is_some() {
                    tr_color
                } else {
                    th::c().text_muted
                }),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            if self.deafened {
                header_row = header_row.push(text("耳麦关").size(10).color(th::c().status_danger));
            } else if self.muted {
                header_row = header_row.push(text("闭麦").size(10).color(th::c().status_danger));
            }

            root_col = root_col.push(
                container(header_row)
                    .height(overlay::OVERLAY_HEADER_H)
                    .padding([0, 9])
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .style(th::box_style(
                        header_bg,
                        iced::Color::from_rgba(1.0, 1.0, 1.0, 0.08 * opacity),
                        6.0,
                    )),
            );
        }

        let mut overlay_badge_items: Vec<Element<'_, Message>> = Vec::new();
        for snap in &self.plugin_snapshots {
            if !matches!(
                snap.state,
                PluginRuntimeState::Running | PluginRuntimeState::BuiltinActive
            ) {
                continue;
            }
            if let Some(nodes) = snap.ui_specs.get(&PluginSlot::OverlayBadge) {
                if !nodes.is_empty() {
                    overlay_badge_items.push(self.render_plugin_nodes(
                        &snap.id,
                        PluginSlot::OverlayBadge,
                        nodes,
                        true,
                    ));
                }
            }
        }
        if !overlay_badge_items.is_empty() {
            let badge_bg =
                iced::Color::from_rgba(0.0, 0.0, 0.0, (0.45 * opacity).clamp(0.12, 0.80));
            root_col = root_col.push(
                container(
                    row(overlay_badge_items)
                        .spacing(6)
                        .align_y(Alignment::Center),
                )
                .height(overlay::OVERLAY_BADGE_ROW_H)
                .padding([0, 8])
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .style(th::box_style(
                    badge_bg,
                    iced::Color::from_rgba(1.0, 1.0, 1.0, 0.06 * opacity),
                    5.0,
                )),
            );
        }

        let members = self.overlay_visible_members();
        if members.is_empty() {
            if !self.overlay_locked && self.joined_voice_id.is_none() {
                // Show 2 lightweight preview capsules while positioning outside a voice channel.
                for (sample_name, sample_speaking) in [("说话中示例", true), ("待机成员示例", false)] {
                    let ring_color = if sample_speaking {
                        th::c().status_p2p
                    } else {
                        iced::Color::TRANSPARENT
                    };
                    let bg = iced::Color::from_rgba(
                        0.0,
                        0.0,
                        0.0,
                        if sample_speaking {
                            capsule_alpha
                        } else {
                            idle_capsule_alpha
                        },
                    );
                    let border = if sample_speaking {
                        th::c().status_p2p
                    } else {
                        iced::Color::from_rgba(1.0, 1.0, 1.0, 0.05 * opacity)
                    };
                    let name_color = if sample_speaking {
                        th::c().text_primary
                    } else {
                        iced::Color::from_rgba(0.824, 0.827, 0.843, 0.55)
                    };
                    let mut r = row![
                        dual_ring_avatar(
                            sample_name,
                            ring_color,
                            iced::Color::from_rgba(0.0, 0.0, 0.0, 0.65 * opacity),
                            if sample_speaking {
                                th::c().bg_elevated
                            } else {
                                th::c().bg_recessed
                            },
                        ),
                        text(sample_name).size(12).color(name_color),
                        container("").width(Length::Fill),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center);
                    if sample_speaking {
                        r = r.push(text("说话中").size(10).color(th::c().status_p2p));
                    }
                    root_col = root_col.push(
                        container(r)
                            .height(overlay::OVERLAY_ROW_H)
                            .padding(Padding {
                                top: 2.0,
                                right: 10.0,
                                bottom: 2.0,
                                left: 3.0,
                            })
                            .align_y(Alignment::Center)
                            .width(Length::Fill)
                            .style(th::box_asymmetric_radius(bg, border, capsule_radius)),
                    );
                }
            } else if !self.overlay_speaking_only || self.joined_voice_id.is_none() {
                let placeholder = if self.joined_voice_id.is_none() {
                    "未加入语音频道"
                } else {
                    "当前无人说话"
                };
                root_col = root_col.push(
                    container(text(placeholder).size(11).color(th::c().text_muted))
                        .height(overlay::OVERLAY_ROW_H)
                        .padding([0, 12])
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                        .style(th::box_asymmetric_radius(
                            iced::Color::from_rgba(0.0, 0.0, 0.0, idle_capsule_alpha),
                            iced::Color::from_rgba(1.0, 1.0, 1.0, 0.06 * opacity),
                            capsule_radius,
                        )),
                );
            }
        } else {
            for m in members {
                let speaking = self.is_member_speaking(&m.user_id);
                let is_muted = m.muted || m.server_muted || m.deafened;
                let ring_color = if is_muted {
                    th::c().status_danger
                } else if speaking {
                    th::c().status_p2p
                } else {
                    iced::Color::TRANSPARENT
                };
                let bg = iced::Color::from_rgba(
                    0.0,
                    0.0,
                    0.0,
                    if speaking {
                        capsule_alpha
                    } else {
                        idle_capsule_alpha
                    },
                );
                let border_color = if speaking {
                    th::c().status_p2p
                } else if is_muted {
                    iced::Color::from_rgba(0.965, 0.306, 0.329, 0.55 * opacity)
                } else {
                    iced::Color::from_rgba(1.0, 1.0, 1.0, 0.05 * opacity)
                };
                let name_color = if speaking {
                    th::c().text_primary
                } else if is_muted {
                    iced::Color::from_rgba(0.824, 0.827, 0.843, 0.72)
                } else {
                    iced::Color::from_rgba(0.824, 0.827, 0.843, 0.55)
                };
                let state_text = if m.server_muted {
                    "禁言"
                } else if m.deafened {
                    "耳麦关"
                } else if m.muted {
                    "静音"
                } else if speaking {
                    "说话中"
                } else {
                    ""
                };
                let mut row_content = row![
                    dual_ring_avatar(
                        &m.display_name,
                        ring_color,
                        iced::Color::from_rgba(0.0, 0.0, 0.0, 0.65 * opacity),
                        if speaking {
                            th::c().bg_elevated
                        } else {
                            th::c().bg_recessed
                        },
                    ),
                    text(&m.display_name).size(12).color(name_color),
                    container("").width(Length::Fill),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if !state_text.is_empty() {
                    row_content = row_content.push(text(state_text).size(10).color(if is_muted {
                        th::c().status_danger
                    } else {
                        th::c().status_p2p
                    }));
                }
                root_col = root_col.push(
                    container(row_content)
                        .height(overlay::OVERLAY_ROW_H)
                        .padding(Padding {
                            top: 2.0,
                            right: 10.0,
                            bottom: 2.0,
                            left: 3.0,
                        })
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                        .style(th::box_asymmetric_radius(bg, border_color, capsule_radius)),
                );
            }
        }

        let inner = container(root_col)
            .padding(overlay::OVERLAY_PADDING)
            .width(Length::Fill)
            .height(Length::Fill);

        if !self.overlay_locked {
            inner.style(th::overlay_unlocked_frame()).into()
        } else {
            inner.style(th::transparent_panel()).into()
        }
    }

    fn view_login(&self) -> Element<'_, Message> {
        let online = self.server_info.is_some();
        let allow_guest = self
            .server_info
            .as_ref()
            .map(|s| s.allow_guest)
            .unwrap_or(true);

        let brand_mark = image(self.logo_handle.clone()).width(44).height(44);

        let mut saved_row = row![].spacing(6);
        for s in self.config.servers.iter().take(4) {
            let active = SavedServer::normalized_url(&s.url)
                == SavedServer::normalized_url(&self.server_url);
            saved_row = saved_row.push(
                button(text(&s.name).size(11))
                    .padding([5, 9])
                    .style(th::btn_secondary(active))
                    .on_press(Message::SwitchSavedServer(s.url.clone())),
            );
        }

        let left_card = container(
            column![
                row![
                    column![
                        text(
                            self.server_info
                                .as_ref()
                                .map(|s| s.name.as_str())
                                .unwrap_or("RushHush Server")
                        )
                        .size(16)
                        .color(th::c().text_primary),
                        text(&self.server_url).size(12).color(th::c().text_muted),
                    ]
                    .spacing(3),
                    container("").width(Length::Fill),
                    pill(
                        if self.probing {
                            "探测中..."
                        } else if online {
                            "服务器在线"
                        } else {
                            "未连接"
                        },
                        if online {
                            th::c().status_p2p_soft
                        } else {
                            th::c().status_relay_soft
                        },
                        if online {
                            th::c().status_p2p
                        } else {
                            th::c().status_relay
                        },
                    ),
                ]
                .align_y(Alignment::Center),
                row![
                    meta_box(
                        "SFU 转发",
                        if self
                            .server_info
                            .as_ref()
                            .map(|s| s.sfu_enabled)
                            .unwrap_or(false)
                        {
                            "内嵌 Pion"
                        } else {
                            "—"
                        },
                        th::c().accent_sfu,
                    ),
                    meta_box(
                        "原生 P2P",
                        if self
                            .server_info
                            .as_ref()
                            .map(|s| s.p2p_enabled)
                            .unwrap_or(false)
                        {
                            "EasyTier"
                        } else {
                            "—"
                        },
                        th::c().status_p2p,
                    ),
                    meta_box("降噪引擎", "DFNet3 / RNNoise", th::c().status_p2p),
                ]
                .spacing(10),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
                column![
                    text("服务器地址").size(11).color(th::c().text_muted),
                    row![
                        text_input("http://8.156.68.40:8080", &self.server_url)
                            .on_input(Message::ServerUrlChanged)
                            .on_submit(Message::ProbeServer)
                            .padding(9)
                            .size(12)
                            .style(th::input_style),
                        button(text(if self.probing { "..." } else { "探测" }).size(12))
                            .padding([9, 14])
                            .style(th::btn_secondary(false))
                            .on_press(Message::ProbeServer),
                    ]
                    .spacing(8),
                ]
                .spacing(6),
            ]
            .spacing(14),
        )
        .padding(18)
        .width(Length::Fill)
        .style(th::card_style(th::c().border_subtle));

        let left_col = container(
            column![
                row![
                    brand_mark,
                    column![
                        text("RushHush").size(22).color(th::c().text_primary),
                        text("纯 Rust 原生桌面端 · iced GPU 渲染 · 零 WebView")
                            .size(12)
                            .color(th::c().text_muted),
                    ]
                    .spacing(2),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                container("").height(Length::Fill),
                text("低延迟自托管语聊，\n开箱原生 AI 降噪。")
                    .size(34)
                    .color(th::c().text_primary),
                text("摆脱浏览器权限弹窗与 WebView 内存占用，直连 Windows 原生 WASAPI 采集，内嵌 DeepFilterNet3 与 RNNoise。")
                    .size(13)
                    .color(th::c().text_secondary),
                left_card,
                column![
                    text("已保存的服务器实例").size(11).color(th::c().text_muted),
                    scrollable(saved_row)
                        .direction(scrollable::Direction::Horizontal(th::thin_h_scrollbar()))
                        .style(th::dark_scrollable),
                ]
                .spacing(6),
                container("").height(Length::Fill),
                text("Pure Rust iced 0.14 + cpal + DeepFilterNet3 + EasyTier Plugin (LGPL-3.0)")
                    .size(11)
                    .color(th::c().text_muted),
            ]
            .spacing(16),
        )
        .padding(44)
        .width(Length::FillPortion(11))
        .height(Length::Fill)
        .style(|_| iced::widget::container::Style {
            background: Some(iced::Background::Gradient(th::hero_gradient())),
            text_color: Some(th::c().text_primary),
            ..Default::default()
        });

        let mut tabs = row![
            button(text("账号登录").size(13))
                .padding([8, 14])
                .width(Length::Fill)
                .style(th::btn_secondary(self.auth_tab == AuthTab::Login))
                .on_press(Message::AuthTabChanged(AuthTab::Login)),
            button(text("邀请码注册").size(13))
                .padding([8, 14])
                .width(Length::Fill)
                .style(th::btn_secondary(self.auth_tab == AuthTab::Register))
                .on_press(Message::AuthTabChanged(AuthTab::Register)),
        ]
        .spacing(8);

        if allow_guest {
            tabs = tabs.push(
                button(text("访客加入").size(13))
                    .padding([8, 14])
                    .width(Length::Fill)
                    .style(th::btn_secondary(self.auth_tab == AuthTab::Guest))
                    .on_press(Message::AuthTabChanged(AuthTab::Guest)),
            );
        }

        let mut form_fields = column![
            row![
                column![
                    text(format!(
                        "加入 {}",
                        self.server_info
                            .as_ref()
                            .map(|s| s.name.as_str())
                            .unwrap_or("RushHush")
                    ))
                    .size(22)
                    .color(th::c().text_primary),
                    text("选择登录方式即可连接，凭据自动安全保存在本地。")
                        .size(12)
                        .color(th::c().text_secondary),
                ]
                .spacing(4),
                container("").width(Length::Fill),
                if allow_guest {
                    pill("允许访客", th::c().status_p2p_soft, th::c().status_p2p)
                } else {
                    pill("仅成员", th::c().accent_sfu_soft, th::c().accent_sfu)
                }
            ]
            .align_y(Alignment::Center),
            tabs,
        ]
        .spacing(14);

        if self.auth_tab == AuthTab::Login || self.auth_tab == AuthTab::Register {
            form_fields = form_fields.push(
                column![
                    text("用户名").size(12).color(th::c().text_secondary),
                    text_input("admin / linche", &self.username)
                        .on_input(Message::UsernameChanged)
                        .on_submit(Message::SubmitAuth)
                        .padding(10)
                        .size(13)
                        .style(th::input_style),
                ]
                .spacing(6),
            );
        }

        if self.auth_tab == AuthTab::Guest || self.auth_tab == AuthTab::Register {
            form_fields = form_fields.push(
                column![
                    text(if self.auth_tab == AuthTab::Guest {
                        "临时显示昵称"
                    } else {
                        "显示昵称"
                    })
                    .size(12)
                    .color(th::c().text_secondary),
                    text_input("你的昵称", &self.display_name)
                        .on_input(Message::DisplayNameChanged)
                        .on_submit(Message::SubmitAuth)
                        .padding(10)
                        .size(13)
                        .style(th::input_style),
                ]
                .spacing(6),
            );
        }

        if self.auth_tab == AuthTab::Login || self.auth_tab == AuthTab::Register {
            form_fields = form_fields.push(
                column![
                    text("密码").size(12).color(th::c().text_secondary),
                    text_input("至少 8 位密码", &self.password)
                        .secure(true)
                        .on_input(Message::PasswordChanged)
                        .on_submit(Message::SubmitAuth)
                        .padding(10)
                        .size(13)
                        .style(th::input_style),
                ]
                .spacing(6),
            );
        }

        if self.auth_tab == AuthTab::Register || self.auth_tab == AuthTab::Guest {
            form_fields = form_fields.push(
                column![
                    text(if self.auth_tab == AuthTab::Guest {
                        "邀请码（可选）"
                    } else {
                        "邀请码"
                    })
                    .size(12)
                    .color(th::c().text_secondary),
                    text_input("RH-XXXX-XX", &self.invite_code)
                        .on_input(Message::InviteCodeChanged)
                        .on_submit(Message::SubmitAuth)
                        .padding(10)
                        .size(13)
                        .style(th::input_style),
                ]
                .spacing(6),
            );
        }

        if let Some(err) = &self.auth_error {
            form_fields = form_fields.push(
                container(text(err).size(12).color(th::c().status_danger))
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 8.0)),
            );
        }

        let submit_label = if self.submitting {
            "连接中..."
        } else {
            match self.auth_tab {
                AuthTab::Login => "登录进入",
                AuthTab::Register => "注册并进入",
                AuthTab::Guest => "以访客身份进入",
            }
        };

        form_fields = form_fields.push(
            button(
                container(text(submit_label).size(14))
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
            )
            .padding(12)
            .width(Length::Fill)
            .style(th::btn_primary)
            .on_press(Message::SubmitAuth),
        );

        let auth_card = container(form_fields)
            .padding(28)
            .width(448)
            .style(th::modal_style);

        let right_col = container(auth_card)
            .width(Length::FillPortion(10))
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(th::panel(th::c().bg_main));

        row![left_col, right_col]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_workspace(&self) -> Element<'_, Message> {
        let srv_name = self
            .server_info
            .as_ref()
            .map(|s| s.name.as_str())
            .unwrap_or("RushHush");

        // 1. Left Rail (64px) — saved server icons + divider + '+' only
        let mut rail_col = column![]
            .spacing(10)
            .align_x(Alignment::Center);

        for s in self.config.servers.iter().take(6) {
            let active = SavedServer::normalized_url(&s.url)
                == SavedServer::normalized_url(&self.server_url);
            let abbr: String = s.name.chars().take(2).collect();
            let indicator = container("")
                .width(3)
                .height(if active { 20 } else { 0 })
                .style(th::box_style(th::c().status_p2p, th::c().status_p2p, 2.0));
            let srv_btn = button(
                container(text(abbr.to_uppercase()).size(12))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(42)
            .height(42)
            .padding(0)
            .style(th::btn_rail_server(active))
            .on_press(Message::SwitchSavedServer(s.url.clone()));

            let icon_widget: Element<'_, Message> = if active {
                let dot = container("")
                    .width(12)
                    .height(12)
                    .style(th::circle_border(
                        if self.ws_connected {
                            th::c().status_p2p
                        } else {
                            th::c().status_relay
                        },
                        th::c().bg_rail,
                        2.0,
                    ));
                stack![
                    srv_btn,
                    container(dot)
                        .width(42)
                        .height(42)
                        .align_x(Alignment::End)
                        .align_y(Alignment::Start),
                ]
                .into()
            } else {
                srv_btn.into()
            };

            rail_col = rail_col.push(
                container(
                    row![
                        indicator,
                        with_tooltip(icon_widget, s.name.clone(), tooltip::Position::Right),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .align_x(Alignment::Start)
                .padding(Padding {
                    top: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: 3.0,
                }),
            );
        }

        rail_col = rail_col
            .push(
                container("")
                    .width(42)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
            )
            .push(with_tooltip(
                button(
                    container(icon(Icon::Plus, 18.0, th::c().text_secondary))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                )
                .width(42)
                .height(42)
                .padding(0)
                .style(th::btn_rail_server(false))
                .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                "管理服务器与设置",
                tooltip::Position::Right,
            ))
            .push(container("").height(Length::Fill))
            .push(with_tooltip(
                button(
                    container(icon(Icon::Palette, 16.0, th::c().text_secondary))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                )
                .width(38)
                .height(38)
                .padding(0)
                .style(th::btn_channel(
                    self.center_tab == CenterTab::Settings
                        && self.settings_tab == SettingsTab::Appearance,
                ))
                .on_press(Message::OpenAppearanceSettings),
                "外观与皮肤",
                tooltip::Position::Right,
            ));

        let rail = container(rail_col)
            .padding(Padding {
                top: 12.0,
                right: 0.0,
                bottom: 12.0,
                left: 0.0,
            })
            .width(64)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .style(th::panel(th::c().bg_rail));

        let is_admin = self.is_admin();

        // 2. Channel Sidebar (248px)
        let mut voice_cat = row![
            text("语音频道").size(11).color(th::c().text_muted),
            container("").width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if is_admin {
            voice_cat = voice_cat.push(with_tooltip(
                button(icon(Icon::Plus, 13.0, th::c().text_muted))
                    .padding([3, 5])
                    .style(th::btn_channel(false))
                    .on_press(Message::OpenCreateChannel("voice".to_string())),
                "新建语音频道",
                tooltip::Position::Top,
            ));
        }
        let mut ch_col = column![voice_cat].spacing(6);

        for ch in self.channels.iter().filter(|c| c.kind == "voice") {
            let active = self.active_channel_id.as_deref() == Some(ch.id.as_str());
            let hovered = self.hovered_channel_id.as_deref() == Some(ch.id.as_str());
            let members = self.voice_states.get(&ch.id);
            let count = members.map(|m| m.len()).unwrap_or(0);
            let badge = if ch.transport_mode == "p2p" {
                "P2P".to_string()
            } else if ch.user_limit > 0 {
                format!("{count}/{}", ch.user_limit)
            } else {
                format!("{count}")
            };

            let rp_count = effective_room_plugins(ch).len();
            let ch_icon_color = if active {
                th::c().status_p2p
            } else {
                th::c().text_muted
            };
            let mut row_inner = row![icon(Icon::Volume, 14.0, ch_icon_color)]
                .spacing(7)
                .align_y(Alignment::Center);
            if ch.has_password {
                row_inner = row_inner.push(icon(Icon::Lock, 12.0, th::c().status_relay));
            }
            row_inner = row_inner
                .push(
                    text(&ch.name)
                        .size(13)
                        .font(if active {
                            th::UI_FONT_MEDIUM
                        } else {
                            th::UI_FONT
                        }),
                )
                .push(container("").width(Length::Fill));
            if rp_count > 0 {
                row_inner = row_inner.push(
                    container(
                        row![
                            icon(Icon::Puzzle, 10.0, th::c().accent_sfu),
                            text(format!("{rp_count}"))
                                .size(10)
                                .font(th::NUMERIC_FONT)
                                .color(th::c().accent_sfu),
                        ]
                        .spacing(3)
                        .align_y(Alignment::Center),
                    )
                    .padding([2, 6])
                    .style(th::pill_style(th::c().accent_sfu_soft, th::c().accent_sfu)),
                );
            }
            row_inner = row_inner.push(
                text(badge)
                    .size(11)
                    .font(th::NUMERIC_FONT)
                    .color(if ch.transport_mode == "p2p" {
                        th::c().status_p2p
                    } else {
                        th::c().text_muted
                    }),
            );

            let main_btn = button(row_inner)
                .padding([7, 9])
                .width(Length::Fill)
                .style(th::btn_channel(active))
                .on_press(Message::VoiceChannelClicked(ch.id.clone()));

            let mut ch_row_box = row![main_btn].align_y(Alignment::Center).spacing(2);
            if is_admin && hovered {
                ch_row_box = ch_row_box.push(with_tooltip(
                    button(icon(Icon::Settings, 13.0, th::c().text_secondary))
                        .padding([6, 6])
                        .style(th::btn_secondary(false))
                        .on_press(Message::OpenEditChannel(ch.id.clone())),
                    "频道设置",
                    tooltip::Position::Top,
                ));
            }

            ch_col = ch_col.push(
                mouse_area(ch_row_box)
                    .on_enter(Message::ChannelHoverEnter(ch.id.clone()))
                    .on_exit(Message::ChannelHoverExit(ch.id.clone()))
                    .on_right_press(Message::OpenChannelCtxMenu(ch.id.clone())),
            );

            if let Some(list) = members {
                for m in list {
                    let speaking = self.is_member_speaking(&m.user_id);
                    let mem_hovered = self.hovered_member_key.as_ref()
                        == Some(&(ch.id.clone(), m.user_id.clone()))
                        || self
                            .member_ctx_menu
                            .as_ref()
                            .map(|st| {
                                st.channel_id.as_deref() == Some(ch.id.as_str())
                                    && st.user_id == m.user_id
                            })
                            .unwrap_or(false);
                    let is_m_muted = m.muted || m.server_muted;
                    ch_col = ch_col.push(
                        mouse_area(
                            container(
                                row![
                                    deterministic_avatar(
                                        &m.user_id,
                                        &m.display_name,
                                        24.0,
                                        speaking,
                                        is_m_muted,
                                    ),
                                    text(&m.display_name)
                                        .size(12)
                                        .color(if speaking {
                                            th::c().status_p2p
                                        } else if mem_hovered {
                                            th::c().text_primary
                                        } else {
                                            th::c().text_secondary
                                        }),
                                    container("").width(Length::Fill),
                                    text(if m.server_muted {
                                        "禁言"
                                    } else if m.muted {
                                        "静音"
                                    } else {
                                        m.platform.as_str()
                                    })
                                    .size(10)
                                    .color(if m.muted || m.server_muted {
                                        th::c().status_danger
                                    } else if mem_hovered {
                                        th::c().text_secondary
                                    } else {
                                        th::c().text_muted
                                    }),
                                ]
                                .spacing(8)
                                .align_y(Alignment::Center),
                            )
                            .width(Length::Fill)
                            .padding(Padding {
                                top: 3.0,
                                right: 10.0,
                                bottom: 3.0,
                                left: 16.0,
                            })
                            .style(th::box_style(
                                if mem_hovered {
                                    th::c().opacity_active
                                } else if speaking {
                                    th::c().status_p2p_soft
                                } else {
                                    iced::Color::TRANSPARENT
                                },
                                iced::Color::TRANSPARENT,
                                5.0,
                            )),
                        )
                        .interaction(mouse::Interaction::Pointer)
                        .on_enter(Message::MemberHoverEnter(ch.id.clone(), m.user_id.clone()))
                        .on_exit(Message::MemberHoverExit(ch.id.clone(), m.user_id.clone()))
                        .on_right_press(Message::OpenMemberCtxMenu {
                            channel_id: Some(ch.id.clone()),
                            user_id: m.user_id.clone(),
                            display_name: m.display_name.clone(),
                            server_muted: m.server_muted,
                        }),
                    );
                }
            }

            for rp in effective_room_plugins(ch) {
                ch_col = ch_col.push(self.view_sidebar_room_plugin_row(&ch.id, rp));
            }
        }

        ch_col = ch_col.push(container("").height(8));
        let mut text_cat = row![
            text("文字频道").size(11).color(th::c().text_muted),
            container("").width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if is_admin {
            text_cat = text_cat.push(with_tooltip(
                button(icon(Icon::Plus, 13.0, th::c().text_muted))
                    .padding([3, 5])
                    .style(th::btn_channel(false))
                    .on_press(Message::OpenCreateChannel("text".to_string())),
                "新建文字频道",
                tooltip::Position::Top,
            ));
        }
        ch_col = ch_col.push(text_cat);
        for ch in self.channels.iter().filter(|c| c.kind == "text") {
            let active = self.active_channel_id.as_deref() == Some(ch.id.as_str());
            let hovered = self.hovered_channel_id.as_deref() == Some(ch.id.as_str());
            let rp_count = effective_room_plugins(ch).len();
            let mut text_row_inner = row![
                icon(
                    Icon::Hash,
                    14.0,
                    if active {
                        th::c().text_primary
                    } else {
                        th::c().text_muted
                    },
                ),
                text(&ch.name)
                    .size(13)
                    .font(if active {
                        th::UI_FONT_MEDIUM
                    } else {
                        th::UI_FONT
                    }),
                container("").width(Length::Fill),
            ]
            .spacing(7)
            .align_y(Alignment::Center);
            if rp_count > 0 {
                text_row_inner = text_row_inner.push(
                    container(
                        row![
                            icon(Icon::Puzzle, 10.0, th::c().accent_sfu),
                            text(format!("{rp_count}"))
                                .size(10)
                                .font(th::NUMERIC_FONT)
                                .color(th::c().accent_sfu),
                        ]
                        .spacing(3)
                        .align_y(Alignment::Center),
                    )
                    .padding([2, 6])
                    .style(th::pill_style(th::c().accent_sfu_soft, th::c().accent_sfu)),
                );
            }
            let main_btn = button(text_row_inner)
                .padding([7, 9])
                .width(Length::Fill)
                .style(th::btn_channel(active))
                .on_press(Message::SelectChannel(ch.id.clone()));

            let mut ch_row_box = row![main_btn].align_y(Alignment::Center).spacing(2);
            if is_admin && hovered {
                ch_row_box = ch_row_box.push(with_tooltip(
                    button(icon(Icon::Settings, 13.0, th::c().text_secondary))
                        .padding([6, 6])
                        .style(th::btn_secondary(false))
                        .on_press(Message::OpenEditChannel(ch.id.clone())),
                    "频道设置",
                    tooltip::Position::Top,
                ));
            }
            ch_col = ch_col.push(
                mouse_area(ch_row_box)
                    .on_enter(Message::ChannelHoverEnter(ch.id.clone()))
                    .on_exit(Message::ChannelHoverExit(ch.id.clone()))
                    .on_right_press(Message::OpenChannelCtxMenu(ch.id.clone())),
            );
            for rp in effective_room_plugins(ch) {
                ch_col = ch_col.push(self.view_sidebar_room_plugin_row(&ch.id, rp));
            }
        }

        let joined_name = self
            .joined_voice_id
            .as_deref()
            .and_then(|id| self.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str());

        let noise_on = self.noise_mode != UiNoiseOption::Off;
        let user_label = self
            .user
            .as_ref()
            .map(|u| u.display_name.as_str())
            .unwrap_or("我");
        let sub_state = if self.ptt_enabled && !self.ptt_held && self.joined_voice_id.is_some() {
            "PTT 待命"
        } else if self.muted {
            "麦克风已禁用"
        } else if self.deafened {
            "扬声器已禁用"
        } else {
            "在线"
        };
        let (tr_label, tr_color, _) = self.transport_label();
        let eff_tier = self.effective_audio_tier();
        let opus_tag = if eff_tier.frame_ms() == 40 {
            format!("Opus {}k/40ms", eff_tier.bitrate_kbps())
        } else {
            format!("Opus {}k", eff_tier.bitrate_kbps())
        };
        let adapt_suffix = if self.adaptive_bitrate && self.adaptive_tier_cap.is_some() {
            " · 弱网"
        } else {
            ""
        };
        let dock_status_sub = joined_name
            .map(|_| {
                let sfu_lbl = self
                    .sfu
                    .as_ref()
                    .map(|s| s.status_label())
                    .unwrap_or_default();
                if let Some(rtt) = self.active_rtt_ms {
                    format!("{tr_label} · {rtt}ms · {opus_tag}{adapt_suffix}")
                } else if self.active_transport == "sfu" && !sfu_lbl.is_empty() {
                    format!("{tr_label} · {sfu_lbl} · {opus_tag}{adapt_suffix}")
                } else {
                    format!("{tr_label} · {opus_tag}{adapt_suffix}")
                }
            })
            .unwrap_or_else(|| "双击左侧语音频道加入".to_string());

        let my_seed = self
            .user
            .as_ref()
            .map(|u| u.id.as_str())
            .unwrap_or(user_label);
        let my_avatar = stack![
            deterministic_avatar(my_seed, user_label, 30.0, false, false),
            container(
                container("")
                    .width(10)
                    .height(10)
                    .style(th::circle_border(
                        if self.muted || self.deafened {
                            th::c().status_danger
                        } else if self.ws_connected {
                            th::c().status_p2p
                        } else {
                            th::c().status_relay
                        },
                        th::c().bg_input,
                        2.0,
                    )),
            )
            .width(30)
            .height(30)
            .align_x(Alignment::End)
            .align_y(Alignment::End),
        ];

        let voice_status_card_border = if joined_name.is_some() {
            iced::Color { a: 0.35, ..tr_color }
        } else {
            th::c().border_subtle
        };
        let voice_status_card = container(
            column![
                row![
                    signal_meter(
                        joined_name.is_some(),
                        &self.active_transport,
                        self.active_rtt_ms,
                    ),
                    column![
                        text(if let Some(name) = joined_name {
                            format!("已连接 · {name}")
                        } else {
                            "未加入语音频道".to_string()
                        })
                        .size(12)
                        .font(th::UI_FONT_MEDIUM)
                        .color(if joined_name.is_some() {
                            tr_color
                        } else {
                            th::c().text_secondary
                        }),
                        text(dock_status_sub)
                            .size(10)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    with_tooltip(
                        button(
                            container(icon(
                                Icon::Layers,
                                13.0,
                                if self.overlay_enabled {
                                    th::c().status_p2p
                                } else {
                                    th::c().text_secondary
                                },
                            ))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                        )
                        .width(26)
                        .height(26)
                        .padding(0)
                        .style(th::btn_dock_icon(self.overlay_enabled, false, false))
                        .on_press(Message::OverlayEnabledToggled(!self.overlay_enabled)),
                        "开关游戏悬浮窗",
                        tooltip::Position::Top,
                    ),
                    with_tooltip(
                        button(
                            container(icon(Icon::PhoneOff, 13.0, iced::Color::WHITE))
                                .center_x(Length::Fill)
                                .center_y(Length::Fill),
                        )
                        .width(26)
                        .height(26)
                        .padding(0)
                        .style(th::btn_hangup)
                        .on_press_maybe(self.joined_voice_id.as_ref().map(|_| Message::LeaveVoice)),
                        "退出语音频道",
                        tooltip::Position::Top,
                    ),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
                {
                    let mut dock_row = row![
                        button(
                            container(
                                text(if self.native_test_on {
                                    "停止测试"
                                } else {
                                    "音频测试"
                                })
                                .size(11)
                            )
                            .width(Length::Fill)
                            .align_x(Alignment::Center)
                        )
                        .padding([5, 4])
                        .width(Length::Fill)
                        .style(th::btn_secondary(self.native_test_on))
                        .on_press(Message::ToggleNativeLoopback),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center);

                    for snap in &self.plugin_snapshots {
                        if !matches!(
                            snap.state,
                            PluginRuntimeState::Running | PluginRuntimeState::BuiltinActive
                        ) {
                            continue;
                        }
                        if let Some(nodes) = snap.ui_specs.get(&PluginSlot::VoiceDockAction) {
                            if !nodes.is_empty() {
                                dock_row = dock_row.push(self.render_plugin_nodes(
                                    &snap.id,
                                    PluginSlot::VoiceDockAction,
                                    nodes,
                                    true,
                                ));
                            }
                        }
                    }
                    dock_row
                },
                self.view_dock_room_plugins_strip(),
            ]
            .spacing(8),
        )
        .padding(9)
        .width(Length::Fill)
        .style(if th::c().dock_card_elevated {
            th::box_style(th::c().bg_surface, voice_status_card_border, th::c().radius_md)
        } else {
            th::box_style(th::c().bg_input, iced::Color::TRANSPARENT, 0.0)
        });

        let dock = container(
            column![
                voice_status_card,
                row![
                    button(
                        row![
                            my_avatar,
                            column![
                                text(user_label)
                                    .size(12)
                                    .font(th::UI_FONT_MEDIUM)
                                    .color(th::c().text_primary),
                                text(sub_state).size(10).color(if self.muted || self.deafened {
                                    th::c().status_danger
                                } else {
                                    th::c().text_muted
                                }),
                            ]
                            .spacing(1),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding([2, 4])
                    .style(th::btn_channel(false))
                    .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                    container("").width(Length::Fill),
                    mouse_area(with_tooltip(
                        button(
                            container(icon(
                                Icon::Sparkles,
                                14.0,
                                if noise_on {
                                    th::c().status_p2p
                                } else {
                                    th::c().text_muted
                                },
                            ))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                        )
                        .width(28)
                        .height(28)
                        .padding(0)
                        .style(th::btn_dock_icon(
                            noise_on,
                            false,
                            self.active_popover == Some(DockPopover::Denoise),
                        ))
                        .on_press(Message::ToggleDenoise),
                        "AI 降噪设置",
                        tooltip::Position::Top,
                    ))
                    .on_enter(Message::DockTriggerEnter(DockPopover::Denoise))
                    .on_exit(Message::DockTriggerExit(DockPopover::Denoise)),
                    mouse_area(with_tooltip(
                        button(
                            container(icon(
                                if self.muted {
                                    Icon::MicOff
                                } else {
                                    Icon::Mic
                                },
                                14.0,
                                if self.muted {
                                    th::c().status_danger
                                } else {
                                    th::c().status_p2p
                                },
                            ))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                        )
                        .width(28)
                        .height(28)
                        .padding(0)
                        .style(th::btn_dock_icon(
                            !self.muted,
                            self.muted,
                            self.active_popover == Some(DockPopover::Input),
                        ))
                        .on_press(Message::ToggleMute),
                        if self.muted { "取消静音" } else { "麦克风静音" },
                        tooltip::Position::Top,
                    ))
                    .on_enter(Message::DockTriggerEnter(DockPopover::Input))
                    .on_exit(Message::DockTriggerExit(DockPopover::Input)),
                    mouse_area(with_tooltip(
                        button(
                            container(icon(
                                if self.deafened {
                                    Icon::HeadphoneOff
                                } else {
                                    Icon::Headphones
                                },
                                14.0,
                                if self.deafened {
                                    th::c().status_danger
                                } else {
                                    th::c().text_secondary
                                },
                            ))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                        )
                        .width(28)
                        .height(28)
                        .padding(0)
                        .style(th::btn_dock_icon(
                            false,
                            self.deafened,
                            self.active_popover == Some(DockPopover::Output),
                        ))
                        .on_press(Message::ToggleDeafen),
                        if self.deafened { "开启扬声器" } else { "关闭扬声器" },
                        tooltip::Position::Top,
                    ))
                    .on_enter(Message::DockTriggerEnter(DockPopover::Output))
                    .on_exit(Message::DockTriggerExit(DockPopover::Output)),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            ]
            .spacing(8),
        )
        .padding(8)
        .width(Length::Fill)
        .style(th::panel(th::c().bg_input));

        let sidebar = container(
            column![
                container(
                    row![
                        column![
                            text(srv_name).size(14).color(th::c().text_primary),
                            text(if self.ws_connected {
                                "信令已连接"
                            } else {
                                "连接中..."
                            })
                            .size(11)
                            .color(if self.ws_connected {
                                th::c().status_p2p
                            } else {
                                th::c().status_relay
                            }),
                        ]
                        .spacing(2),
                        container("").width(Length::Fill),
                        with_tooltip(
                            button(
                                container(icon(Icon::Settings, 14.0, th::c().text_secondary))
                                    .center_x(Length::Fill)
                                    .center_y(Length::Fill),
                            )
                            .width(28)
                            .height(28)
                            .padding(0)
                            .style(th::btn_channel(self.center_tab == CenterTab::Settings))
                            .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                            "客户端设置",
                            tooltip::Position::Bottom,
                        ),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([12, 14])
                .width(Length::Fill),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
                slim_scrollable(container(ch_col).padding(10)).height(Length::Fill),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
                dock,
            ]
            .height(Length::Fill),
        )
        .width(248)
        .height(Length::Fill)
        .style(th::panel_top_left_rounded(
            th::c().bg_sidebar,
            if th::c().floating_island {
                th::c().radius_island
            } else {
                0.0
            },
        ));

        let raw_center = self.view_center();
        let center: Element<'_, Message> = if th::c().floating_island {
            container(
                container(raw_center)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .clip(true)
                    .style(|_| iced::widget::container::Style {
                        background: Some(iced::Background::Color(th::c().bg_main)),
                        border: iced::Border {
                            color: th::c().border_subtle,
                            width: 1.0,
                            radius: th::c().radius_island.into(),
                        },
                        shadow: th::c().subtle_shadow(),
                        ..Default::default()
                    }),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(th::c().island_gap)
            .style(th::panel(th::c().bg_rail))
            .into()
        } else {
            raw_center
        };

        let base = if self.inspector_open {
            row![rail, sidebar, center, self.view_inspector()]
                .width(Length::Fill)
                .height(Length::Fill)
        } else {
            row![rail, sidebar, center]
                .width(Length::Fill)
                .height(Length::Fill)
        };

        let mut root: Element<'_, Message> = if let Some(pop_kind) = self.active_popover {
            let pop_card: Element<'_, Message> = match pop_kind {
                DockPopover::Denoise => {
                    let mut col = column![
                        row![
                            text("AI 降噪")
                                .size(13)
                                .font(th::UI_FONT_SEMIBOLD)
                                .color(th::c().text_primary),
                            container("").width(Length::Fill),
                            toggle_switch(noise_on, Message::ToggleDenoise),
                        ]
                        .align_y(Alignment::Center),
                        text("消除键盘与环境底噪，仅保留清晰人声")
                            .size(10)
                            .color(th::c().text_muted),
                        canvas_widgets::view_audio_meter(
                            &self.rms_history.iter().copied().collect::<Vec<_>>(),
                            self.native_metrics.rms_level,
                            self.native_metrics.vad_prob,
                            self.gate_enabled,
                            self.vad_threshold,
                            self.native_metrics.gate_open,
                            self.native_metrics.active,
                            true,
                        ),
                        container("")
                            .width(Length::Fill)
                            .height(1)
                            .style(th::panel(th::c().border_subtle)),
                        text("降噪引擎").size(11).color(th::c().text_muted),
                    ]
                    .spacing(6);

                    for opt in [UiNoiseOption::Rnnoise, UiNoiseOption::DeepFilterNet] {
                        let active = self.noise_mode == opt;
                        let mark = if active { "●" } else { "○" };
                        let label = if opt == UiNoiseOption::Rnnoise {
                            "RNNoise (轻量)"
                        } else {
                            "DeepFilterNet3"
                        };
                        col = col.push(
                            button(
                                row![
                                    text(label).size(12),
                                    container("").width(Length::Fill),
                                    text(mark).size(11).color(if active {
                                        th::c().status_p2p
                                    } else {
                                        th::c().text_muted
                                    }),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_pop_row(active))
                            .on_press(Message::NoiseModeChanged(opt)),
                        );
                    }

                    col = col
                        .push(
                            container("")
                                .width(Length::Fill)
                                .height(1)
                                .style(th::panel(th::c().border_subtle)),
                        )
                        .push(
                            row![
                                text("低切高通 (80Hz)").size(12).color(th::c().text_secondary),
                                container("").width(Length::Fill),
                                toggle_switch(
                                    self.high_pass_on,
                                    Message::HighPassToggled(!self.high_pass_on),
                                ),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .push(
                            row![
                                text("噪声门 (防漏麦)").size(12).color(th::c().text_secondary),
                                container("").width(Length::Fill),
                                toggle_switch(
                                    self.gate_enabled,
                                    Message::GateToggled(!self.gate_enabled),
                                ),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .push(
                            button(text("更多声音设置 ›").size(11))
                                .width(Length::Fill)
                                .padding([5, 8])
                                .style(th::btn_pop_row(false))
                                .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                        );

                    container(col)
                        .width(236)
                        .padding(10)
                        .style(th::popover_style)
                        .into()
                }
                DockPopover::Input => {
                    if self.muted {
                        container(
                            text("麦克风已禁用（单击恢复）")
                                .size(11)
                                .color(th::c().status_danger),
                        )
                        .padding([7, 11])
                        .style(th::box_style(th::c().bg_popover, th::c().status_danger, 6.0))
                        .into()
                    } else {
                        let mut col =
                            column![text("输入设备").size(11).color(th::c().text_muted)].spacing(3);
                        for dev in self.input_devices.iter().take(5) {
                            let active = self.selected_input.id == dev.id;
                            let mark = if active { "●" } else { "○" };
                            col = col.push(
                                button(
                                    row![
                                        text(&dev.label).size(12),
                                        container("").width(Length::Fill),
                                        text(mark).size(11).color(if active {
                                            th::c().status_p2p
                                        } else {
                                            th::c().text_muted
                                        }),
                                    ]
                                    .align_y(Alignment::Center),
                                )
                                .width(Length::Fill)
                                .padding([5, 8])
                                .style(th::btn_pop_row(active))
                                .on_press(Message::InputDeviceSelected(dev.clone())),
                            );
                        }
                        col = col
                            .push(
                                container("")
                                    .width(Length::Fill)
                                    .height(1)
                                    .style(th::panel(th::c().border_subtle)),
                            )
                            .push(
                                text("发送音质（多码率共存）")
                                    .size(11)
                                    .color(th::c().text_muted),
                            )
                            .push({
                                let mut tier_row = row![].spacing(4);
                                for pref in UserBitratePref::ALL {
                                    let active = self.send_bitrate_pref == pref;
                                    tier_row = tier_row.push(
                                        button(
                                            container(text(pref.short_label()).size(10))
                                                .width(Length::Fill)
                                                .align_x(Alignment::Center),
                                        )
                                        .width(Length::Fill)
                                        .padding([4, 2])
                                        .style(th::btn_card_select(
                                            active,
                                            th::c().status_p2p,
                                            th::c().status_p2p_soft,
                                        ))
                                        .on_press(Message::SendBitratePrefChanged(pref)),
                                    );
                                }
                                tier_row
                            })
                            .push(
                                row![
                                    text("弱网自动降码率")
                                        .size(12)
                                        .color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    checkbox(self.adaptive_bitrate)
                                        .on_toggle(Message::AdaptiveBitrateToggled),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(
                                row![
                                    text(format!("按键说话 ({})", self.ptt_key))
                                        .size(12)
                                        .color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    checkbox(self.ptt_enabled).on_toggle(Message::PttToggled),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(
                                row![
                                    text(format!("输入音量  {}%", self.input_volume.round() as u32))
                                        .size(12)
                                        .color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    button(text("静音").size(10))
                                        .padding([2, 6])
                                        .style(th::btn_pop_row(false))
                                        .on_press(Message::ToggleMute),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(slider(
                                0.0..=150.0,
                                self.input_volume,
                                Message::InputVolumeChanged,
                            ))
                            .push(
                                text("0–150%，超过 100% 可能增大底噪")
                                    .size(10)
                                    .color(th::c().text_muted),
                            )
                            .push(
                                button(text("更多声音设置 ›").size(11))
                                    .width(Length::Fill)
                                    .padding([5, 8])
                                    .style(th::btn_pop_row(false))
                                    .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                            );
                        container(col)
                            .width(236)
                            .padding(10)
                            .style(th::popover_style)
                            .into()
                    }
                }
                DockPopover::Output => {
                    if self.deafened {
                        container(
                            text("扬声器已禁用（单击恢复）")
                                .size(11)
                                .color(th::c().status_danger),
                        )
                        .padding([7, 11])
                        .style(th::box_style(th::c().bg_popover, th::c().status_danger, 6.0))
                        .into()
                    } else {
                        let mut col =
                            column![text("输出设备").size(11).color(th::c().text_muted)].spacing(3);
                        for dev in self.output_devices.iter().take(5) {
                            let active = self.selected_output.id == dev.id;
                            let mark = if active { "●" } else { "○" };
                            col = col.push(
                                button(
                                    row![
                                        text(&dev.label).size(12),
                                        container("").width(Length::Fill),
                                        text(mark).size(11).color(if active {
                                            th::c().status_p2p
                                        } else {
                                            th::c().text_muted
                                        }),
                                    ]
                                    .align_y(Alignment::Center),
                                )
                                .width(Length::Fill)
                                .padding([5, 8])
                                .style(th::btn_pop_row(active))
                                .on_press(Message::OutputDeviceSelected(dev.clone())),
                            );
                        }
                        col = col
                            .push(
                                container("")
                                    .width(Length::Fill)
                                    .height(1)
                                    .style(th::panel(th::c().border_subtle)),
                            )
                            .push(
                                row![
                                    text(format!("输出音量  {}%", self.output_volume.round() as u32))
                                        .size(12)
                                        .color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    button(text("静音").size(10))
                                        .padding([2, 6])
                                        .style(th::btn_pop_row(false))
                                        .on_press(Message::ToggleDeafen),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(slider(
                                0.0..=100.0,
                                self.output_volume,
                                Message::OutputVolumeChanged,
                            ))
                            .push(
                                text("单击「输出」按钮切换禁用扬声器")
                                    .size(10)
                                    .color(th::c().text_muted),
                            );
                        container(col)
                            .width(236)
                            .padding(10)
                            .style(th::popover_style)
                            .into()
                    }
                }
            };

            let anchor_center_x = match pop_kind {
                DockPopover::Denoise => 225.0_f32,
                DockPopover::Input => 257.0_f32,
                DockPopover::Output => 289.0_f32,
            };
            let pop_w = 236.0_f32;
            let pop_left = (anchor_center_x - pop_w / 2.0)
                .clamp(8.0, (self.window_size.width - pop_w - 8.0).max(8.0));
            let pop_bottom = 44.0_f32;

            let overlay = container(
                mouse_area(pop_card)
                    .on_enter(Message::DockPopoverEnter)
                    .on_exit(Message::DockPopoverExit),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Start)
            .align_y(Alignment::End)
            .padding(Padding {
                top: 0.0,
                right: 0.0,
                bottom: pop_bottom,
                left: pop_left,
            });

            stack![base, overlay].into()
        } else {
            base.into()
        };

        if let Some(ctx_ch_id) = &self.channel_ctx_menu {
            if let Some(ch) = self.channels.iter().find(|c| &c.id == ctx_ch_id) {
                let menu_card = container(
                    column![
                        text(format!("频道操作 · {}", ch.name))
                            .size(10)
                            .color(th::c().text_muted),
                        button(text("编辑频道").size(12))
                            .width(Length::Fill)
                            .padding([6, 10])
                            .style(th::btn_pop_row(true))
                            .on_press(Message::OpenEditChannel(ch.id.clone())),
                        button(text("创建频道").size(12))
                            .width(Length::Fill)
                            .padding([6, 10])
                            .style(th::btn_pop_row(false))
                            .on_press(Message::OpenCreateChannel(ch.kind.clone())),
                        container("")
                            .width(Length::Fill)
                            .height(1)
                            .style(th::panel(th::c().line_divider)),
                        button(text("删除频道").size(12).color(th::c().status_danger))
                            .width(Length::Fill)
                            .padding([6, 10])
                            .style(th::btn_pop_row(false))
                            .on_press(Message::RequestDeleteChannel(ch.id.clone())),
                    ]
                    .spacing(3),
                )
                .width(184)
                .padding(8)
                .style(th::popover_style);

                let left = self
                    .ch_ctx_pos
                    .x
                    .clamp(8.0, (self.window_size.width - 196.0).max(8.0));
                let top = self
                    .ch_ctx_pos
                    .y
                    .clamp(8.0, (self.window_size.height - 160.0).max(8.0));

                let ctx_overlay = mouse_area(
                    container(menu_card)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(Alignment::Start)
                        .align_y(Alignment::Start)
                        .padding(Padding {
                            top,
                            right: 0.0,
                            bottom: 0.0,
                            left,
                        }),
                )
                .on_press(Message::CloseChannelCtxMenu);
                root = stack![root, ctx_overlay].into();
            }
        }

        if let Some(mctx) = &self.member_ctx_menu {
            root = stack![root, self.view_member_context_menu(mctx)].into();
        }

        if self.edit_nick_user.is_some() {
            root = stack![root, self.view_edit_member_nick_modal()].into();
        }

        if self.create_ch_open {
            root = stack![root, self.view_create_channel_modal()].into();
        }

        if self.edit_ch_id.is_some() {
            root = stack![root, self.view_channel_settings_overlay()].into();
        }

        if self.edit_ch_pwd_open {
            root = stack![root, self.view_edit_channel_pwd_dialog()].into();
        }

        if self.confirm_delete_channel_id.is_some() {
            root = stack![root, self.view_confirm_delete_channel_modal()].into();
        }

        if self.join_pwd_channel.is_some() {
            root = stack![root, self.view_join_pwd_dialog()].into();
        }

        if let Some(preview) = &self.image_preview {
            root = stack![root, self.view_image_preview_modal(preview)].into();
        }

        if self.trust_key_prompt.is_some() {
            root = stack![root, self.view_trust_key_modal()].into();
        }

        if self.plugin_trust_modal.is_some() {
            root = stack![root, self.view_plugin_trust_modal()].into();
        }

        root
    }

    fn view_member_context_menu<'a>(&'a self, st: &'a MemberCtxState) -> Element<'a, Message> {
        let is_self = self.user.as_ref().map(|u| u.id.as_str()) == Some(st.user_id.as_str());
        let in_voice = st.channel_id.is_some();
        let gain = *self.peer_gains.get(&st.user_id).unwrap_or(&100.0);
        let is_local_muted = gain <= 0.01;

        let mut col = column![
            row![
                text(&st.display_name).size(13).color(th::c().text_primary),
                container("").width(Length::Fill),
                text(if st.role.is_empty() {
                    "USER".to_string()
                } else {
                    st.role.to_uppercase()
                })
                .size(9)
                .color(th::c().text_muted),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(4);

        if !is_self {
            col = col
                .push(
                    container("")
                        .width(Length::Fill)
                        .height(1)
                        .style(th::panel(th::c().line_divider)),
                )
                .push(
                    button(text("@TA（插入聊天框）").size(12))
                        .width(Length::Fill)
                        .padding([6, 10])
                        .style(th::btn_pop_row(false))
                        .on_press(Message::MemberCtxMention(st.display_name.clone())),
                );
        }

        if !is_self && in_voice {
            let uid_for_slider = st.user_id.clone();
            col = col
                .push(
                    container("")
                        .width(Length::Fill)
                        .height(1)
                        .style(th::panel(th::c().line_divider)),
                )
                .push(
                    container(
                        column![
                            row![
                                button(
                                    text(if is_local_muted {
                                        "🔇 本地已静音"
                                    } else {
                                        "🎤 设置用户音量"
                                    })
                                    .size(11)
                                    .color(if is_local_muted {
                                        th::c().status_danger
                                    } else {
                                        th::c().text_primary
                                    }),
                                )
                                .padding(0)
                                .style(th::btn_channel(false))
                                .on_press(Message::MemberCtxToggleLocalMute(st.user_id.clone())),
                                container("").width(Length::Fill),
                                text(format!("{}%", gain.round() as u32))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(if is_local_muted {
                                        th::c().status_danger
                                    } else {
                                        th::c().status_p2p
                                    }),
                            ]
                            .align_y(Alignment::Center),
                            slider(0.0..=150.0, gain, move |v| {
                                Message::PeerGainChanged(uid_for_slider.clone(), v)
                            }),
                            text("0–150%，点击文字快速静音/恢复")
                                .size(9)
                                .color(th::c().text_muted),
                        ]
                        .spacing(5),
                    )
                    .padding([8, 10])
                    .style(th::panel(th::c().bg_recessed)),
                );
        }

        if !is_self && self.is_moderator() {
            if let Some(ch_id) = &st.channel_id {
                let has_other_voice = self
                    .channels
                    .iter()
                    .any(|c| c.kind == "voice" && c.id != *ch_id);
                col = col
                    .push(
                        container("")
                            .width(Length::Fill)
                            .height(1)
                            .style(th::panel(th::c().line_divider)),
                    )
                    .push(
                        button(
                            row![
                                text(if st.server_muted {
                                    "解除频道内静音"
                                } else {
                                    "频道内麦克风静音"
                                })
                                .size(12),
                                container("").width(Length::Fill),
                                text("MOD+").size(9).color(th::c().text_muted),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .width(Length::Fill)
                        .padding([6, 10])
                        .style(th::btn_pop_row(false))
                        .on_press(Message::ModMuteMember(
                            ch_id.clone(),
                            st.user_id.clone(),
                            !st.server_muted,
                        )),
                    );

                if has_other_voice {
                    col = col.push(
                        button(
                            row![
                                text("移动成员至").size(12),
                                container("").width(Length::Fill),
                                text("›").size(13),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .width(Length::Fill)
                        .padding([6, 10])
                        .style(th::btn_pop_row(st.submenu == MemberCtxSubmenu::Move))
                        .on_press(Message::MemberCtxSubmenuChanged(MemberCtxSubmenu::Move)),
                    );
                }

                col = col.push(
                    button(
                        row![
                            text("移出频道").size(12),
                            container("").width(Length::Fill),
                            text("MOD+").size(9).color(th::c().text_muted),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_pop_row(false))
                    .on_press(Message::ModKickMember(ch_id.clone(), st.user_id.clone())),
                );
            }
        }

        if !is_self && self.is_admin() {
            col = col
                .push(
                    container("")
                        .width(Length::Fill)
                        .height(1)
                        .style(th::panel(th::c().line_divider)),
                )
                .push(
                    button(
                        row![
                            text("设置成员角色").size(12),
                            container("").width(Length::Fill),
                            text("›").size(13),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_pop_row(st.submenu == MemberCtxSubmenu::Role))
                    .on_press(Message::MemberCtxSubmenuChanged(MemberCtxSubmenu::Role)),
                )
                .push(
                    button(
                        row![
                            text("修改成员昵称").size(12),
                            container("").width(Length::Fill),
                            text("ADMIN").size(9).color(th::c().accent_sfu),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_pop_row(false))
                    .on_press(Message::OpenEditMemberNick(
                        st.user_id.clone(),
                        st.display_name.clone(),
                    )),
                );

            if !st.confirm_ban {
                col = col.push(
                    button(
                        row![
                            text("封禁并移出").size(12).color(th::c().status_danger),
                            container("").width(Length::Fill),
                            text("ADMIN").size(9).color(th::c().status_danger),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_pop_row(false))
                    .on_press(Message::MemberCtxConfirmBanToggled(true)),
                );
            } else {
                col = col.push(
                    container(
                        column![
                            text(format!("确定封禁「{}」？", st.display_name))
                                .size(11)
                                .color(th::c().status_danger),
                            row![
                                button(text("取消").size(10))
                                    .width(Length::Fill)
                                    .padding([4, 6])
                                    .style(th::btn_secondary(false))
                                    .on_press(Message::MemberCtxConfirmBanToggled(false)),
                                button(text("确认封禁").size(10))
                                    .width(Length::Fill)
                                    .padding([4, 6])
                                    .style(th::btn_danger)
                                    .on_press(Message::AdminBanMember(st.user_id.clone())),
                            ]
                            .spacing(6),
                        ]
                        .spacing(6),
                    )
                    .padding(8)
                    .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
                );
            }
        }

        let menu_card = container(col).width(236).padding(8).style(th::popover_style);

        let mut panel_row = row![menu_card].spacing(8).align_y(Alignment::Start);
        if st.submenu == MemberCtxSubmenu::Move {
            if let Some(ch_id) = &st.channel_id {
                let mut sub = column![text("选择目标语音频道").size(10).color(th::c().text_muted)].spacing(3);
                for ch in self.channels.iter().filter(|c| c.kind == "voice" && c.id != *ch_id) {
                    sub = sub.push(
                        button(text(format!("🔊 {}", ch.name)).size(12))
                            .width(Length::Fill)
                            .padding([6, 10])
                            .style(th::btn_pop_row(false))
                            .on_press(Message::ModMoveMember(
                                ch_id.clone(),
                                ch.id.clone(),
                                st.user_id.clone(),
                            )),
                    );
                }
                panel_row = panel_row.push(
                    container(sub)
                        .width(200)
                        .padding(8)
                        .style(th::popover_style),
                );
            }
        } else if st.submenu == MemberCtxSubmenu::Role {
            let mut sub = column![text("切换成员权限").size(10).color(th::c().text_muted)].spacing(3);
            for (r, label) in [
                ("admin", "admin · 管理员"),
                ("moderator", "moderator · 版主"),
                ("member", "member · 成员"),
            ] {
                let active = st.role == r;
                sub = sub.push(
                    button(
                        row![
                            text(label).size(12),
                            container("").width(Length::Fill),
                            text(if active { "●" } else { "○" })
                                .size(11)
                                .color(if active { th::c().status_p2p } else { th::c().text_muted }),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_pop_row(active))
                    .on_press(Message::AdminSetMemberRole(
                        st.user_id.clone(),
                        r.to_string(),
                    )),
                );
            }
            panel_row = panel_row.push(
                container(sub)
                    .width(200)
                    .padding(8)
                    .style(th::popover_style),
            );
        }

        let approx_w = if st.submenu == MemberCtxSubmenu::None {
            248.0
        } else {
            460.0
        };
        let left = st
            .x
            .clamp(8.0, (self.window_size.width - approx_w).max(8.0));
        let top = st
            .y
            .clamp(8.0, (self.window_size.height - 340.0).max(8.0));

        mouse_area(
            container(panel_row)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Start)
                .align_y(Alignment::Start)
                .padding(Padding {
                    top,
                    right: 0.0,
                    bottom: 0.0,
                    left,
                }),
        )
        .on_press(Message::CloseMemberCtxMenu)
        .into()
    }

    fn clear_attachment_state(&mut self) {
        self.pending_attachments.clear();
        self.thumb_cache.clear();
        self.thumb_order.clear();
        self.thumb_inflight.clear();
        self.thumb_failed.clear();
        self.image_preview = None;
    }

    fn insert_thumb_cache(&mut self, att_id: String, handle: image::Handle) {
        if self.thumb_cache.contains_key(&att_id) {
            self.thumb_order.retain(|k| k != &att_id);
        }
        self.thumb_cache.insert(att_id.clone(), handle);
        self.thumb_order.push_back(att_id);
        while self.thumb_order.len() > MAX_THUMB_CACHE_ENTRIES {
            if let Some(oldest) = self.thumb_order.pop_front() {
                self.thumb_cache.remove(&oldest);
            }
        }
    }

    fn enqueue_thumb_fetches(&mut self, messages: &[ChatMessage]) -> Vec<Task<Message>> {
        let mut tasks = Vec::new();
        for m in messages {
            for att in &m.attachments {
                if !att.is_image {
                    continue;
                }
                if self.thumb_cache.contains_key(&att.id)
                    || self.thumb_inflight.contains(&att.id)
                    || self.thumb_failed.contains(&att.id)
                {
                    continue;
                }
                let att_id = att.id.clone();
                let url = att.url.clone();
                self.thumb_inflight.insert(att_id.clone());
                tasks.push(Task::perform(
                    api_client::download_attachment(
                        self.server_url.clone(),
                        self.access_token.clone(),
                        url,
                        true,
                    ),
                    move |res| Message::ThumbLoaded(att_id.clone(), res),
                ));
            }
        }
        tasks
    }

    fn enqueue_attachment_uploads(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        let Some(ch_id) = self.active_channel_id.clone() else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        for path in paths {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
                .unwrap_or_default();
            if filename.is_empty() {
                continue;
            }
            if !api_client::is_allowed_attachment_filename(&filename) {
                self.notice = Some(format!(
                    "不支持的文件类型：{filename}（允许：{}）",
                    api_client::allowed_attachment_extensions().join(", ")
                ));
                continue;
            }
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let local_id = self.next_pending_att_id;
            self.next_pending_att_id += 1;
            self.pending_attachments.push(PendingAttachment {
                local_id,
                channel_id: ch_id.clone(),
                filename,
                size,
                uploading: true,
                error: None,
                uploaded: None,
            });
            tasks.push(Task::perform(
                api_client::upload_attachment(
                    self.server_url.clone(),
                    self.access_token.clone(),
                    ch_id.clone(),
                    path,
                ),
                move |res| Message::AttachmentUploaded(local_id, res),
            ));
        }
        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn save_attachment_task(&self, att: Attachment) -> Task<Message> {
        let base_url = self.server_url.clone();
        let token = self.access_token.clone();
        Task::perform(
            async move {
                let Some(dest) = rfd::AsyncFileDialog::new()
                    .set_title("另存为")
                    .set_file_name(&att.filename)
                    .save_file()
                    .await
                else {
                    return Ok(None);
                };
                let bytes = api_client::download_attachment(base_url, token, att.url, false).await?;
                let path = dest.path().to_path_buf();
                let display = path.display().to_string();
                tokio::task::spawn_blocking(move || std::fs::write(&path, &bytes))
                    .await
                    .map_err(|e| format!("保存任务异常: {e}"))?
                    .map_err(|e| format!("写入文件失败: {e}"))?;
                Ok(Some(display))
            },
            Message::AttachmentSaved,
        )
    }

    fn view_message_attachment<'a>(&'a self, att: &'a Attachment) -> Element<'a, Message> {
        let size_label = api_client::format_file_size(att.size);
        if att.is_image {
            if let Some(handle) = self.thumb_cache.get(&att.id) {
                let thumb = container(
                    image(handle.clone()).content_fit(iced::ContentFit::ScaleDown),
                )
                .max_width(220.0)
                .max_height(220.0)
                .padding(2)
                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 6.0));
                mouse_area(thumb)
                    .on_press(Message::OpenImagePreview(att.clone()))
                    .into()
            } else {
                let hint = if self.thumb_failed.contains(&att.id) {
                    "缩略图加载失败 · 点击预览"
                } else {
                    "加载缩略图..."
                };
                let card = container(
                    column![
                        text(truncate_label(&att.filename, 28))
                            .size(12)
                            .color(th::c().text_primary),
                        text(format!("{size_label} · {hint}"))
                            .size(10)
                            .color(th::c().text_muted),
                    ]
                    .spacing(3),
                )
                .padding([10, 12])
                .max_width(220.0)
                .style(th::box_style(th::c().bg_surface, th::c().border_subtle, 6.0));
                mouse_area(card)
                    .on_press(Message::OpenImagePreview(att.clone()))
                    .into()
            }
        } else {
            container(
                row![
                    column![
                        text(truncate_label(&att.filename, 32))
                            .size(12)
                            .color(th::c().text_primary),
                        text(size_label).size(10).color(th::c().text_muted),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    button(text("另存为").size(11))
                        .padding([5, 10])
                        .style(th::btn_secondary(false))
                        .on_press(Message::SaveAttachmentAs(att.clone())),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            )
            .width(300)
            .padding([8, 12])
            .style(th::box_style(th::c().bg_surface, th::c().border_subtle, 6.0))
            .into()
        }
    }

    fn view_image_preview_modal<'a>(
        &'a self,
        preview: &'a ImagePreviewState,
    ) -> Element<'a, Message> {
        let max_w = (self.window_size.width - 120.0).max(320.0);
        let max_h = (self.window_size.height - 180.0).max(240.0);
        let header = row![
            column![
                text(truncate_label(&preview.attachment.filename, 48))
                    .size(14)
                    .color(th::c().text_primary),
                text(api_client::format_file_size(preview.attachment.size))
                    .size(11)
                    .color(th::c().text_muted),
            ]
            .spacing(2),
            container("").width(Length::Fill),
            button(text("另存为").size(12))
                .padding([6, 14])
                .style(th::btn_primary)
                .on_press(Message::SavePreviewImageAs),
            button(text("关闭").size(12))
                .padding([6, 12])
                .style(th::btn_secondary(false))
                .on_press(Message::CloseImagePreview),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let body: Element<'a, Message> = if let Some(handle) = &preview.handle {
            container(image(handle.clone()).content_fit(iced::ContentFit::Contain))
                .max_width(max_w)
                .max_height(max_h)
                .center_x(Length::Shrink)
                .center_y(Length::Shrink)
                .into()
        } else if let Some(err) = &preview.error {
            container(
                text(format!("加载原图失败：{err}"))
                    .size(13)
                    .color(th::c().status_danger),
            )
            .padding([36, 48])
            .into()
        } else {
            container(text("正在加载原图...").size(13).color(th::c().text_muted))
                .padding([36, 48])
                .into()
        };

        let card = mouse_area(
            container(column![header, body].spacing(12).align_x(Alignment::Center))
                .padding(16)
                .max_width(max_w + 32.0)
                .style(th::box_style(th::c().bg_sidebar, th::c().border_strong, 10.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.78))),
        )
        .on_press(Message::CloseImagePreview)
        .into()
    }

    fn view_edit_member_nick_modal(&self) -> Element<'_, Message> {
        let (target_uid, input_val) = self
            .edit_nick_user
            .as_ref()
            .map(|(uid, v)| (uid.as_str(), v.as_str()))
            .unwrap_or(("", ""));
        let target_username = self
            .online_users
            .iter()
            .find(|u| u.id == target_uid)
            .map(|u| u.username.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(target_uid);
        let mut col = column![
            column![
                text("修改成员昵称").size(15).color(th::c().text_primary),
                text(format!("@{target_username}"))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::c().text_muted),
            ]
            .spacing(2),
            text_input("新显示名称（1–48 字符）", input_val)
                .on_input(Message::EditMemberNickChanged)
                .on_submit(Message::SubmitEditMemberNick)
                .padding(10)
                .style(th::input_style),
            text("保存后将通过 WebSocket 实时同步刷新。")
                .size(11)
                .color(th::c().text_muted),
        ]
        .spacing(12);
        if let Some(err) = &self.edit_nick_error {
            col = col.push(text(err).size(12).color(th::c().status_danger));
        }
        col = col.push(
            row![
                container("").width(Length::Fill),
                button(text("取消").size(12))
                    .padding([7, 14])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseEditMemberNick),
                button(text("保存昵称").size(12))
                    .padding([7, 16])
                    .style(th::btn_primary)
                    .on_press(Message::SubmitEditMemberNick),
            ]
            .spacing(8),
        );
        let card = mouse_area(
            container(col)
                .width(360)
                .padding(20)
                .style(th::box_style(th::c().bg_sidebar, th::c().border_strong, 10.0)),
        )
        .on_press(Message::Noop);
        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.65))),
        )
        .on_press(Message::CloseEditMemberNick)
        .into()
    }

    fn view_create_channel_modal(&self) -> Element<'_, Message> {
        let is_voice = self.create_ch_kind == "voice";
        let voice_card = button(
            row![
                column![
                    text("🔊 语音频道").size(13).color(if is_voice {
                        th::c().text_primary
                    } else {
                        th::c().text_secondary
                    }),
                    text("支持 Server SFU 与 EasyTier P2P 双模")
                        .size(10)
                        .color(th::c().text_muted),
                ]
                .spacing(2),
                container("").width(Length::Fill),
                text(if is_voice { "●" } else { "○" })
                    .size(12)
                    .color(if is_voice {
                        th::c().status_p2p
                    } else {
                        th::c().text_muted
                    }),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 12])
        .style(th::btn_card_select(
            is_voice,
            th::c().status_p2p,
            th::c().status_p2p_soft,
        ))
        .on_press(Message::CreateChKindChanged("voice".to_string()));

        let text_card = button(
            row![
                column![
                    text("# 文字频道").size(13).color(if !is_voice {
                        th::c().text_primary
                    } else {
                        th::c().text_secondary
                    }),
                    text("Markdown 聊天、附件上传与精华置顶")
                        .size(10)
                        .color(th::c().text_muted),
                ]
                .spacing(2),
                container("").width(Length::Fill),
                text(if !is_voice { "●" } else { "○" })
                    .size(12)
                    .color(if !is_voice {
                        th::c().status_p2p
                    } else {
                        th::c().text_muted
                    }),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 12])
        .style(th::btn_card_select(
            !is_voice,
            th::c().status_p2p,
            th::c().status_p2p_soft,
        ))
        .on_press(Message::CreateChKindChanged("text".to_string()));

        let mut form = column![
            row![
                text("创建频道").size(16).color(th::c().text_primary),
                container("").width(Length::Fill),
                button(text("×").size(16))
                    .padding([2, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseCreateChannel),
            ]
            .align_y(Alignment::Center),
            text("频道类型").size(11).color(th::c().text_muted),
            voice_card,
            text_card,
            text("频道名称（1–64 字符）").size(11).color(th::c().text_muted),
            text_input("例如：周末五排房", &self.create_ch_name)
                .on_input(Message::CreateChNameChanged)
                .on_submit(Message::SubmitCreateChannel)
                .padding(10)
                .style(th::input_style),
        ]
        .spacing(10);

        if is_voice {
            form = form
                .push(
                    row![
                        button(text("auto 双模").size(11))
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_card_select(
                                self.create_ch_mode == "auto",
                                th::c().status_p2p,
                                th::c().status_p2p_soft
                            ))
                            .on_press(Message::CreateChModeChanged("auto".to_string())),
                        button(text("server SFU").size(11))
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_card_select(
                                self.create_ch_mode == "server",
                                th::c().accent_sfu,
                                th::c().accent_sfu_soft
                            ))
                            .on_press(Message::CreateChModeChanged("server".to_string())),
                        button(text("p2p 直连").size(11))
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_card_select(
                                self.create_ch_mode == "p2p",
                                th::c().status_p2p,
                                th::c().status_p2p_soft
                            ))
                            .on_press(Message::CreateChModeChanged("p2p".to_string())),
                    ]
                    .spacing(6),
                )
                .push(
                    column![
                        row![
                            button(text("省流 32k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "low",
                                    th::c().status_p2p,
                                    th::c().status_p2p_soft
                                ))
                                .on_press(Message::CreateChAudioChanged("low".to_string())),
                            button(text("标准 64k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "voice",
                                    th::c().status_p2p,
                                    th::c().status_p2p_soft
                                ))
                                .on_press(Message::CreateChAudioChanged("voice".to_string())),
                        ]
                        .spacing(6),
                        row![
                            button(text("高清 96k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "high",
                                    th::c().accent_sfu,
                                    th::c().accent_sfu_soft
                                ))
                                .on_press(Message::CreateChAudioChanged("high".to_string())),
                            button(text("音乐 128k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "music",
                                    th::c().accent_sfu,
                                    th::c().accent_sfu_soft
                                ))
                                .on_press(Message::CreateChAudioChanged("music".to_string())),
                        ]
                        .spacing(6),
                    ]
                    .spacing(6),
                )
                .push({
                    let p2p_disabled = self.create_ch_mode == "server";
                    row![
                        text(if self.create_ch_limit == 0 {
                            "人数上限: 不限".to_string()
                        } else {
                            format!("人数上限: {} 人", self.create_ch_limit)
                        })
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                        container("").width(Length::Fill),
                        text(if p2p_disabled {
                            format!("P2P 上限: {} 人 (已禁用)", self.create_ch_p2p_max)
                        } else {
                            format!("P2P 上限: {} 人", self.create_ch_p2p_max)
                        })
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(if p2p_disabled {
                            th::c().text_disabled
                        } else {
                            th::c().accent_sfu
                        }),
                    ]
                    .align_y(Alignment::Center)
                })
                .push({
                    let p2p_disabled = self.create_ch_mode == "server";
                    let p2p_slider = slider(
                        2.0..=16.0,
                        self.create_ch_p2p_max as f32,
                        Message::CreateChP2pMaxChanged,
                    );
                    let p2p_slider = if p2p_disabled {
                        p2p_slider.style(th::slider_disabled)
                    } else {
                        p2p_slider
                    };
                    row![
                        slider(
                            0.0..=64.0,
                            self.create_ch_limit.min(64) as f32,
                            Message::CreateChLimitChanged
                        ),
                        p2p_slider,
                    ]
                    .spacing(12)
                })
                .push(
                    row![
                        text_input("初始访问密码（可选，留空无密码）", &self.create_ch_password)
                            .secure(!self.create_ch_pwd_visible)
                            .on_input(Message::CreateChPasswordChanged)
                            .padding(8)
                            .style(th::input_style),
                        button(
                            text(if self.create_ch_pwd_visible {
                                "隐"
                            } else {
                                "显"
                            })
                            .size(12),
                        )
                        .padding([8, 10])
                        .style(th::btn_secondary(false))
                        .on_press(Message::ToggleCreateChPwdVisible),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
        }

        if let Some(err) = &self.create_ch_error {
            form = form.push(text(err).size(12).color(th::c().status_danger));
        }

        form = form.push(
            row![
                container("").width(Length::Fill),
                button(text("取消").size(12))
                    .padding([8, 16])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseCreateChannel),
                button(
                    text(if self.create_ch_saving {
                        "创建中..."
                    } else {
                        "创建频道"
                    })
                    .size(12)
                )
                .padding([8, 18])
                .style(th::btn_primary)
                .on_press_maybe((!self.create_ch_saving).then_some(Message::SubmitCreateChannel)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        let card = mouse_area(
            container(form)
                .width(416)
                .padding(24)
                .style(th::box_style(th::c().bg_sidebar, th::c().border_subtle, 12.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.72))),
        )
        .on_press(Message::CloseCreateChannel)
        .into()
    }

    fn view_channel_settings_overlay(&self) -> Element<'_, Message> {
        let Some(ch) = self
            .edit_ch_id
            .as_deref()
            .and_then(|id| self.channels.iter().find(|c| c.id == id))
        else {
            return container("").into();
        };
        let is_voice = ch.kind == "voice";
        let cur_mode = if ch.transport_mode.is_empty() {
            "auto"
        } else {
            ch.transport_mode.as_str()
        };
        let cur_audio = if ch.audio_profile.is_empty() {
            "voice"
        } else {
            ch.audio_profile.as_str()
        };
        let parsed_pos = self.edit_ch_pos.trim().parse::<i32>().unwrap_or(ch.position);
        let dirty = self.edit_ch_name.trim() != ch.name
            || parsed_pos != ch.position
            || (is_voice
                && (self.edit_ch_mode != cur_mode
                    || self.edit_ch_p2p_max != ch.p2p_max_peers.clamp(2, 16)
                    || self.edit_ch_limit != ch.user_limit
                    || self.edit_ch_audio != cur_audio));

        let mut nav = column![
            text(if is_voice { "语音频道" } else { "文字频道" })
                .size(11)
                .color(th::c().text_muted),
            text(&ch.name).size(15).color(th::c().text_primary),
            container("").height(8),
            button(text("频道概况").size(13))
                .width(Length::Fill)
                .padding([8, 10])
                .style(th::btn_nav_tab(
                    self.edit_ch_tab == ChannelSettingsTab::Overview,
                    false
                ))
                .on_press(Message::EditChTabChanged(ChannelSettingsTab::Overview)),
        ]
        .spacing(6);

        if is_voice {
            nav = nav.push(
                button(text("传输与音质").size(13))
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(th::btn_nav_tab(
                        self.edit_ch_tab == ChannelSettingsTab::Media,
                        false,
                    ))
                    .on_press(Message::EditChTabChanged(ChannelSettingsTab::Media)),
            );
        }

        nav = nav.push(
            container("")
                .width(Length::Fill)
                .height(1)
                .style(th::panel(th::c().line_divider)),
        );

        if !self.edit_ch_confirm_delete {
            nav = nav.push(
                button(
                    row![
                        text("删除频道").size(13),
                        container("").width(Length::Fill),
                        text("×").size(13),
                    ]
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding([8, 10])
                .style(th::btn_nav_tab(false, true))
                .on_press(Message::EditChConfirmDeleteToggled(true)),
            );
        } else {
            nav = nav.push(
                container(
                    column![
                        text(format!("确定删除「{}」？房内成员将自动断开。", ch.name))
                            .size(11)
                            .color(th::c().status_danger),
                        row![
                            button(text("取消").size(11))
                                .width(Length::Fill)
                                .padding([5, 6])
                                .style(th::btn_secondary(false))
                                .on_press(Message::EditChConfirmDeleteToggled(false)),
                            button(text("确认删除").size(11))
                                .width(Length::Fill)
                                .padding([5, 6])
                                .style(th::btn_danger)
                                .on_press(Message::SubmitDeleteChannel(ch.id.clone())),
                        ]
                        .spacing(6),
                    ]
                    .spacing(8),
                )
                .padding(10)
                .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 8.0)),
            );
        }

        nav = nav.push(container("").height(Length::Fill)).push(
            container(
                column![
                    text("实时同步提示").size(11).color(th::c().text_secondary),
                    text(if is_voice {
                        "切换传输模式将重新评估全房链路并下发 transport.switch；密码变更仅影响新加入成员。"
                    } else {
                        "频道名称与排序将实时同步至所有在线客户端。"
                    })
                    .size(10)
                    .color(th::c().text_muted),
                ]
                .spacing(4),
            )
            .width(Length::Fill)
            .padding(10)
            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0)),
        );

        let right_head = row![
            column![
                text(if self.edit_ch_tab == ChannelSettingsTab::Overview {
                    "频道概况"
                } else {
                    "传输与音质"
                })
                .size(17)
                .color(th::c().text_primary),
                text("仅管理员（owner / admin）可修改 · 实时同步至全端")
                    .size(11)
                    .color(th::c().text_muted),
            ]
            .spacing(2),
            container("").width(Length::Fill),
            button(text("ESC").size(11))
                .padding([6, 12])
                .style(th::btn_secondary(false))
                .on_press(Message::CloseEditChannel),
        ]
        .align_y(Alignment::Center);

        let mut content = column![].spacing(14);
        match self.edit_ch_tab {
            ChannelSettingsTab::Overview => {
                content = content.push(
                    row![
                        column![
                            text("频道名称（1–64 字符）").size(12).color(th::c().text_muted),
                            text_input("频道名称", &self.edit_ch_name)
                                .on_input(Message::EditChNameChanged)
                                .padding(10)
                                .style(th::input_style),
                        ]
                        .width(Length::Fill)
                        .spacing(6),
                        column![
                            text("排序权重").size(12).color(th::c().text_muted),
                            text_input("0", &self.edit_ch_pos)
                                .on_input(Message::EditChPosChanged)
                                .padding(10)
                                .style(th::input_style),
                        ]
                        .width(120)
                        .spacing(6),
                    ]
                    .spacing(12),
                );
            }
            ChannelSettingsTab::Media if is_voice => {
                let p2p_disabled = self.edit_ch_mode == "server";
                let mut pwd_right = row![].spacing(10).align_y(Alignment::Center);
                if ch.has_password {
                    pwd_right = pwd_right.push(
                        button(text("重置").size(11))
                            .padding([5, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::OpenEditChannelPwdDialog),
                    );
                }
                pwd_right = pwd_right.push(
                    button(
                        text(if ch.has_password { "  ●" } else { "●  " })
                            .size(11)
                            .color(iced::Color::WHITE),
                    )
                    .width(40)
                    .height(22)
                    .padding([0, 4])
                    .style(th::btn_switch(ch.has_password))
                    .on_press(Message::ToggleEditChannelPwdSwitch),
                );

                content = content
                    .push(text("隐私").size(12).color(th::c().text_muted))
                    .push(
                        container(
                            row![
                                column![
                                    text(if ch.has_password {
                                        "🔒 频道密码（已开启）"
                                    } else {
                                        "🔓 频道密码（未开启）"
                                    })
                                    .size(13)
                                    .color(th::c().text_primary),
                                    text("开启后设置密码，仅影响新加入成员，不会踢出房内成员")
                                        .size(11)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(2),
                                container("").width(Length::Fill),
                                pwd_right,
                            ]
                            .align_y(Alignment::Center),
                        )
                        .width(Length::Fill)
                        .padding([14, 16])
                        .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0)),
                    )
                    .push(
                        text("传输模式（transportMode）")
                            .size(12)
                            .color(th::c().text_muted),
                    )
                    .push(
                        row![
                            button(
                                column![
                                    text("auto · 智能双模").size(12),
                                    text("原生端直连，大房回退 SFU")
                                        .size(10)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "auto",
                                th::c().status_p2p,
                                th::c().status_p2p_soft,
                            ))
                            .on_press(Message::EditChModeChanged("auto".to_string())),
                            button(
                                column![
                                    text("server · 强制 SFU").size(12),
                                    text("服务器转发，隐藏公网 IP")
                                        .size(10)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "server",
                                th::c().accent_sfu,
                                th::c().accent_sfu_soft,
                            ))
                            .on_press(Message::EditChModeChanged("server".to_string())),
                            button(
                                column![
                                    text("p2p · 优先直连").size(12),
                                    text("EasyTier P2P 最低延迟")
                                        .size(10)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "p2p",
                                th::c().status_p2p,
                                th::c().status_p2p_soft,
                            ))
                            .on_press(Message::EditChModeChanged("p2p".to_string())),
                        ]
                        .spacing(10),
                    )
                    .push(
                        row![
                            column![
                                row![
                                    text("频道最大人数").size(12).color(th::c().text_muted),
                                    container("").width(Length::Fill),
                                    text(if self.edit_ch_limit == 0 {
                                        "0 人（不限）".to_string()
                                    } else {
                                        format!("{} 人", self.edit_ch_limit)
                                    })
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().status_p2p),
                                ],
                                slider(
                                    0.0..=64.0,
                                    self.edit_ch_limit.min(64) as f32,
                                    Message::EditChLimitChanged
                                ),
                            ]
                            .width(Length::Fill)
                            .spacing(6),
                            column![
                                row![
                                    text("P2P 直连人数上限").size(12).color(if p2p_disabled {
                                        th::c().text_disabled
                                    } else {
                                        th::c().text_muted
                                    }),
                                    container("").width(Length::Fill),
                                    text(if p2p_disabled {
                                        format!("{} 人（已禁用）", self.edit_ch_p2p_max)
                                    } else {
                                        format!("{} 人（2–16）", self.edit_ch_p2p_max)
                                    })
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(if p2p_disabled {
                                        th::c().text_disabled
                                    } else {
                                        th::c().accent_sfu
                                    }),
                                ],
                                {
                                    let s = slider(
                                        2.0..=16.0,
                                        self.edit_ch_p2p_max as f32,
                                        Message::EditChP2pMaxChanged,
                                    );
                                    if p2p_disabled {
                                        s.style(th::slider_disabled)
                                    } else {
                                        s
                                    }
                                },
                            ]
                            .width(Length::Fill)
                            .spacing(6),
                        ]
                        .spacing(16),
                    )
                    .push(
                        text("频道最高音质上限（支持同房多码率共存 · 在线热切换）")
                            .size(12)
                            .color(th::c().text_muted),
                    )
                    .push(
                        column![
                            row![
                                button(
                                    column![
                                        text("Low · 省流 32k").size(12),
                                        text("40ms 打包减半包头，热点/弱网省流")
                                            .size(10)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "low",
                                    th::c().status_p2p,
                                    th::c().status_p2p_soft,
                                ))
                                .on_press(Message::EditChAudioChanged("low".to_string())),
                                button(
                                    column![
                                        text("Voice · 标准人声 64k").size(12),
                                        text("默认推荐，启用降噪与噪声门")
                                            .size(10)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "voice",
                                    th::c().status_p2p,
                                    th::c().status_p2p_soft,
                                ))
                                .on_press(Message::EditChAudioChanged("voice".to_string())),
                            ]
                            .spacing(10),
                            row![
                                button(
                                    column![
                                        text("High · 高清语音 96k").size(12),
                                        text("饱满人声细节，保留降噪与 FEC")
                                            .size(10)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "high",
                                    th::c().accent_sfu,
                                    th::c().accent_sfu_soft,
                                ))
                                .on_press(Message::EditChAudioChanged("high".to_string())),
                                button(
                                    column![
                                        text("Music · 高保真音乐 128k").size(12),
                                        text("自动旁路降噪，保留音乐细节")
                                            .size(10)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "music",
                                    th::c().accent_sfu,
                                    th::c().accent_sfu_soft,
                                ))
                                .on_press(Message::EditChAudioChanged("music".to_string())),
                            ]
                            .spacing(10),
                        ]
                        .spacing(10),
                    );
            }
            _ => {}
        }

        if let Some(err) = &self.edit_ch_error {
            content = content.push(text(err).size(12).color(th::c().status_danger));
        }

        let mut right_col = column![
            right_head,
            scrollable(content)
                .direction(scrollable::Direction::Vertical(th::thin_scrollbar()))
                .style(th::dark_scrollable)
                .height(Length::Fill)
        ]
        .spacing(16);
        if dirty {
            right_col = right_col.push(
                container(
                    row![
                        text("● 检测到未保存的频道配置更改")
                            .size(12)
                            .color(th::c().status_relay),
                        container("").width(Length::Fill),
                        button(text("放弃修改").size(12))
                            .padding([6, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::ResetEditChannelDraft),
                        button(
                            text(if self.edit_ch_saving {
                                "保存中..."
                            } else {
                                "保存更改"
                            })
                            .size(12)
                        )
                        .padding([6, 14])
                        .style(th::btn_primary)
                        .on_press_maybe(
                            (!self.edit_ch_saving).then_some(Message::SubmitEditChannel)
                        ),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding([10, 14])
                .style(th::box_style(th::c().bg_popover, th::c().border_strong, 10.0)),
            );
        }

        let shell = mouse_area(
            container(
                row![
                    container(nav)
                        .width(232)
                        .height(Length::Fill)
                        .padding([20, 14])
                        .style(th::panel(th::c().bg_sidebar)),
                    container(right_col)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .padding([22, 28])
                        .style(th::panel(th::c().bg_main)),
                ]
                .height(Length::Fill),
            )
            .width(920)
            .height(600)
            .style(th::box_style(th::c().bg_main, th::c().border_subtle, 16.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(shell)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.72))),
        )
        .on_press(Message::CloseEditChannel)
        .into()
    }

    fn view_edit_channel_pwd_dialog(&self) -> Element<'_, Message> {
        let has_pw = self
            .edit_ch_id
            .as_deref()
            .and_then(|id| self.channels.iter().find(|c| c.id == id))
            .map(|c| c.has_password)
            .unwrap_or(false);
        let mut col = column![
            row![
                text(if has_pw {
                    "重置频道密码"
                } else {
                    "设置频道密码"
                })
                .size(15)
                .color(th::c().text_primary),
                container("").width(Length::Fill),
                button(text("×").size(15))
                    .padding([2, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseEditChannelPwdDialog),
            ]
            .align_y(Alignment::Center),
            row![
                text_input("输入新的频道密码", &self.edit_ch_pwd_input)
                    .secure(!self.edit_ch_pwd_visible)
                    .on_input(Message::EditChPwdInputChanged)
                    .on_submit(Message::SubmitEditChannelPwd)
                    .padding(10)
                    .style(th::input_style),
                button(text(if self.edit_ch_pwd_visible { "隐" } else { "显" }).size(12))
                    .padding([8, 10])
                    .style(th::btn_secondary(false))
                    .on_press(Message::ToggleEditChPwdVisible),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text("保存后仅对新加入成员生效，不会踢出房内已有成员。")
                .size(11)
                .color(th::c().text_muted),
        ]
        .spacing(12);

        if let Some(err) = &self.edit_ch_pwd_error {
            col = col.push(text(err).size(12).color(th::c().status_danger));
        }

        col = col.push(
            row![
                container("").width(Length::Fill),
                button(text("取消").size(12))
                    .padding([7, 14])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseEditChannelPwdDialog),
                button(text("确定").size(12))
                    .padding([7, 16])
                    .style(th::btn_primary)
                    .on_press(Message::SubmitEditChannelPwd),
            ]
            .spacing(8),
        );

        let card = mouse_area(
            container(col)
                .width(380)
                .padding(20)
                .style(th::box_style(th::c().bg_sidebar, th::c().border_strong, 10.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.65))),
        )
        .on_press(Message::CloseEditChannelPwdDialog)
        .into()
    }

    fn view_confirm_delete_channel_modal(&self) -> Element<'_, Message> {
        let Some(ch_id) = self.confirm_delete_channel_id.as_deref() else {
            return container("").into();
        };
        let ch_name = self
            .channels
            .iter()
            .find(|c| c.id == ch_id)
            .map(|c| c.name.as_str())
            .unwrap_or("该频道");
        let col = column![
            row![
                text("删除频道").size(16).color(th::c().status_danger),
                container("").width(Length::Fill),
                button(text("×").size(15))
                    .padding([2, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CancelDeleteChannel),
            ]
            .align_y(Alignment::Center),
            text(format!(
                "确定要永久删除频道「{ch_name}」吗？\n删除后房内所有成员将自动断开连接，且无法恢复。"
            ))
            .size(12)
            .color(th::c().text_secondary),
            row![
                container("").width(Length::Fill),
                button(text("取消").size(12))
                    .padding([7, 14])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CancelDeleteChannel),
                button(text("确认删除").size(12))
                    .padding([7, 16])
                    .style(th::btn_danger)
                    .on_press(Message::SubmitDeleteChannel(ch_id.to_string())),
            ]
            .spacing(8),
        ]
        .spacing(14);

        let card = mouse_area(
            container(col)
                .width(380)
                .padding(22)
                .style(th::box_style(th::c().bg_sidebar, th::c().status_danger, 10.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.72))),
        )
        .on_press(Message::CancelDeleteChannel)
        .into()
    }

    fn view_join_pwd_dialog(&self) -> Element<'_, Message> {
        let ch_name = self
            .join_pwd_channel
            .as_deref()
            .and_then(|id| self.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str())
            .unwrap_or("语音频道");
        let mut col = column![
            text(format!("🔒 加入加密频道：{ch_name}"))
                .size(15)
                .color(th::c().text_primary),
            text_input("请输入频道访问密码", &self.join_pwd_input)
                .secure(true)
                .on_input(Message::JoinPwdInputChanged)
                .on_submit(Message::SubmitJoinWithPwd)
                .padding(10)
                .style(th::input_style),
        ]
        .spacing(12);
        if let Some(err) = &self.join_pwd_error {
            col = col.push(text(err).size(12).color(th::c().status_danger));
        }
        col = col.push(
            row![
                container("").width(Length::Fill),
                button(text("取消").size(12))
                    .padding([7, 14])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseJoinPwdDialog),
                button(text("加入频道").size(12))
                    .padding([7, 16])
                    .style(th::btn_primary)
                    .on_press(Message::SubmitJoinWithPwd),
            ]
            .spacing(8),
        );
        let card = mouse_area(
            container(col)
                .width(360)
                .padding(20)
                .style(th::box_style(th::c().bg_sidebar, th::c().border_strong, 10.0)),
        )
        .on_press(Message::Noop);
        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.68))),
        )
        .on_press(Message::CloseJoinPwdDialog)
        .into()
    }

    fn view_center(&self) -> Element<'_, Message> {
        let active_ch = self.active_channel();
        let has_workspace_tab = has_workspace_custom_tab(&self.plugin_snapshots);
        let ch_title = match self.center_tab {
            CenterTab::Settings => "客户端设置",
            CenterTab::GameLan => "虚拟局域网联机 (TUN)",
            CenterTab::PluginWorkspace => "插件面板",
            _ => active_ch.map(|c| c.name.as_str()).unwrap_or("请选择频道"),
        };
        let active_members = self
            .active_channel_id
            .as_deref()
            .and_then(|id| self.voice_states.get(id))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let mut head_left = row![]
            .spacing(10)
            .align_y(Alignment::Center);
        match self.center_tab {
            CenterTab::Settings => {
                head_left = head_left.push(icon(Icon::Settings, 16.0, th::c().text_secondary));
            }
            CenterTab::GameLan => {
                head_left = head_left.push(icon(Icon::Gamepad, 16.0, th::c().status_p2p));
            }
            _ => {
                if let Some(ch) = active_ch {
                    head_left = head_left.push(icon(
                        if ch.kind == "voice" {
                            Icon::Volume
                        } else {
                            Icon::Hash
                        },
                        16.0,
                        if ch.kind == "voice" {
                            th::c().status_p2p
                        } else {
                            th::c().text_muted
                        },
                    ));
                }
            }
        }
        head_left = head_left.push(
            text(ch_title)
                .size(16)
                .font(th::UI_FONT_SEMIBOLD)
                .color(th::c().text_primary),
        );

        if matches!(self.center_tab, CenterTab::Voice | CenterTab::Topo) {
            if let Some(ch) = active_ch {
                if ch.kind == "voice" {
                    head_left = head_left.push(pill_mono(
                        format!("{} 人", active_members.len()),
                        th::c().status_p2p_soft,
                        th::c().status_p2p,
                    ));
                }
            }
        }

        let mut header_actions = row![].spacing(6).align_y(Alignment::Center);
        match self.center_tab {
            CenterTab::Settings | CenterTab::GameLan => {
                header_actions = header_actions.push(
                    button(text("← 返回频道").size(12))
                        .padding([6, 12])
                        .style(th::btn_secondary(false))
                        .on_press(Message::CenterTabChanged(CenterTab::Voice)),
                );
            }
            CenterTab::Voice | CenterTab::Topo | CenterTab::PluginWorkspace => {
                let is_voice_ch = active_ch.map(|c| c.kind == "voice").unwrap_or(false);
                if self.is_admin() && self.center_tab != CenterTab::PluginWorkspace {
                    if let Some(ch) = active_ch {
                        header_actions = header_actions.push(
                            button(
                                row![
                                    icon(Icon::Settings, 13.0, th::c().text_secondary),
                                    text("频道设置").size(12),
                                ]
                                .spacing(5)
                                .align_y(Alignment::Center),
                            )
                            .padding([6, 10])
                            .style(th::btn_secondary(false))
                            .on_press(Message::OpenEditChannel(ch.id.clone())),
                        );
                    }
                }
                if is_voice_ch || has_workspace_tab {
                    header_actions = header_actions.push(
                        button(text("语音与聊天").size(12))
                            .padding([6, 10])
                            .style(th::btn_secondary(self.center_tab == CenterTab::Voice))
                            .on_press(Message::CenterTabChanged(CenterTab::Voice)),
                    );
                }
                if is_voice_ch {
                    header_actions = header_actions.push(
                        button(
                            row![
                                icon(
                                    Icon::Network,
                                    13.0,
                                    if self.center_tab == CenterTab::Topo {
                                        th::c().text_primary
                                    } else {
                                        th::c().text_secondary
                                    },
                                ),
                                text("连接拓扑").size(12),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .padding([6, 10])
                        .style(th::btn_secondary(self.center_tab == CenterTab::Topo))
                        .on_press(Message::CenterTabChanged(CenterTab::Topo)),
                    );
                }
                if has_workspace_tab {
                    header_actions = header_actions.push(
                        button(
                            row![
                                icon(
                                    Icon::Puzzle,
                                    13.0,
                                    if self.center_tab == CenterTab::PluginWorkspace {
                                        th::c().text_primary
                                    } else {
                                        th::c().text_secondary
                                    },
                                ),
                                text("插件面板").size(12),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .padding([6, 10])
                        .style(th::btn_secondary(
                            self.center_tab == CenterTab::PluginWorkspace,
                        ))
                        .on_press(Message::CenterTabChanged(CenterTab::PluginWorkspace)),
                    );
                }
            }
        }
        header_actions = header_actions.push(with_tooltip(
            button(
                container(icon(
                    Icon::SidebarRight,
                    15.0,
                    if self.inspector_open {
                        th::c().status_p2p
                    } else {
                        th::c().text_muted
                    },
                ))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
            )
            .width(30)
            .height(30)
            .padding(0)
            .style(th::btn_channel(self.inspector_open))
            .on_press(Message::ToggleInspector),
            if self.inspector_open {
                "收起右侧栏"
            } else {
                "展开右侧栏"
            },
            tooltip::Position::Bottom,
        ));

        let header = column![
            container(
                row![head_left, container("").width(Length::Fill), header_actions]
                    .align_y(Alignment::Center),
            )
            .padding([11, 18])
            .width(Length::Fill)
            .style(th::panel(th::c().bg_main)),
            container("")
                .width(Length::Fill)
                .height(1)
                .style(th::panel(th::c().line_divider)),
        ];

        let mut body = column![header].height(Length::Fill).width(Length::Fill);

        if let Some(n) = &self.notice {
            body = body.push(
                container(
                    container(
                        row![
                            text(n).size(12).color(th::c().accent_sfu),
                            container("").width(Length::Fill),
                            button(text("关闭").size(11))
                                .padding([3, 8])
                                .style(th::btn_secondary(false))
                                .on_press(Message::DismissNotice),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .padding([8, 12])
                    .width(Length::Fill)
                    .style(th::box_style(th::c().accent_sfu_soft, th::c().accent_sfu, 8.0)),
                )
                .padding([10, 18]),
            );
        }

        if matches!(self.center_tab, CenterTab::Voice | CenterTab::Topo) {
            if let Some(ch) = active_ch {
                let rps = effective_room_plugins(ch);
                if !rps.is_empty() {
                    body = body.push(self.view_channel_room_plugins_bar(ch, rps));
                }
            }
        }

        match self.center_tab {
            CenterTab::Voice => {
                if active_ch.map(|c| c.kind == "voice").unwrap_or(false) {
                    let stage_header = row![
                        button(
                            row![
                                icon(
                                    if self.voice_stage_collapsed {
                                        Icon::ChevronRight
                                    } else {
                                        Icon::ChevronDown
                                    },
                                    13.0,
                                    th::c().text_muted,
                                ),
                                text(format!("语音舞台 · {} 人", active_members.len()))
                                    .size(11)
                                    .font(th::UI_FONT_MEDIUM)
                                    .color(th::c().text_muted),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .padding([2, 4])
                        .style(th::btn_channel(false))
                        .on_press(Message::ToggleVoiceStage),
                        container("").width(Length::Fill),
                    ]
                    .align_y(Alignment::Center);

                    let mut stage_col = column![stage_header].spacing(10);

                    if !self.voice_stage_collapsed {
                        if active_members.is_empty() {
                            stage_col = stage_col.push(
                                container(
                                    row![
                                        icon(Icon::Volume, 16.0, th::c().text_muted),
                                        text("当前房间暂无成员，双击左侧语音频道即可加入。")
                                            .size(12)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(8)
                                    .align_y(Alignment::Center),
                                )
                                .padding([14, 16])
                                .width(Length::Fill)
                                .style(th::box_style(
                                    th::c().bg_recessed,
                                    th::c().border_subtle,
                                    th::c().radius_md,
                                )),
                            );
                        } else {
                            let chrome_w = 64.0 + 248.0 + if self.inspector_open { 276.0 } else { 0.0 } + 48.0;
                            let avail_w = (self.window_size.width - chrome_w).max(380.0);
                            let cols = ((avail_w / 184.0).floor() as usize).clamp(2, 4);
                            let active_ch_id_str = self.active_channel_id.clone().unwrap_or_default();

                            let mut grid_col = column![].spacing(10);
                            for chunk in active_members.chunks(cols) {
                                let mut r = row![].spacing(10);
                                for m in chunk {
                                    let speaking = self.is_member_speaking(&m.user_id);
                                    let is_muted = m.muted || m.server_muted;
                                    let gain_pct = *self.peer_gains.get(&m.user_id).unwrap_or(&100.0) as u32;
                                    let metric_txt = match m.audio_bitrate_kbps {
                                        Some(k) => format!("{k}k · {gain_pct}%"),
                                        None => format!("{gain_pct}%"),
                                    };
                                    let tile_hovered = self.hovered_member_key.as_ref()
                                        == Some(&(active_ch_id_str.clone(), m.user_id.clone()))
                                        || self
                                            .member_ctx_menu
                                            .as_ref()
                                            .map(|st| {
                                                st.channel_id.as_deref() == self.active_channel_id.as_deref()
                                                    && st.user_id == m.user_id
                                            })
                                            .unwrap_or(false);

                                    let status_badge: Element<'_, Message> = if m.server_muted || m.muted {
                                        container(icon(Icon::MicOff, 11.0, th::c().status_danger))
                                            .padding(4)
                                            .style(th::circle_fill(th::c().status_danger_soft))
                                            .into()
                                    } else if speaking {
                                        container(icon(Icon::Mic, 11.0, th::c().status_p2p))
                                            .padding(4)
                                            .style(th::circle_fill(th::c().status_p2p_soft))
                                            .into()
                                    } else {
                                        container(text("").size(1)).into()
                                    };

                                    let card_bg = if tile_hovered {
                                        th::c().bg_surface
                                    } else {
                                        th::c().bg_recessed
                                    };
                                    let card_border = if speaking {
                                        th::c().status_p2p
                                    } else if is_muted {
                                        iced::Color { a: 0.40, ..th::c().status_danger }
                                    } else if tile_hovered {
                                        th::c().border_strong
                                    } else {
                                        th::c().border_subtle
                                    };

                                    let card = container(
                                        column![
                                            row![
                                                text(if m.platform.is_empty() {
                                                    "desktop"
                                                } else {
                                                    m.platform.as_str()
                                                })
                                                .size(9.5)
                                                .font(th::NUMERIC_FONT)
                                                .color(th::c().text_muted),
                                                container("").width(Length::Fill),
                                                status_badge,
                                            ]
                                            .align_y(Alignment::Center),
                                            deterministic_avatar(
                                                &m.user_id,
                                                &m.display_name,
                                                48.0,
                                                speaking,
                                                is_muted,
                                            ),
                                            text(&m.display_name)
                                                .size(13)
                                                .font(th::UI_FONT_MEDIUM)
                                                .color(th::c().text_primary),
                                            container(
                                                text(metric_txt)
                                                    .size(10)
                                                    .font(th::NUMERIC_FONT)
                                                    .color(if speaking {
                                                        th::c().status_p2p
                                                    } else if is_muted {
                                                        th::c().status_danger
                                                    } else {
                                                        th::c().text_muted
                                                    }),
                                            )
                                            .padding([2, 8])
                                            .style(th::box_style(
                                                th::c().bg_main,
                                                th::c().border_subtle,
                                                999.0,
                                            )),
                                        ]
                                        .spacing(6)
                                        .align_x(Alignment::Center),
                                    )
                                    .padding([10, 12])
                                    .width(Length::Fill)
                                    .style(move |_| iced::widget::container::Style {
                                        background: Some(iced::Background::Color(card_bg)),
                                        text_color: Some(th::c().text_primary),
                                        border: iced::Border {
                                            color: card_border,
                                            width: if speaking { 1.5 } else { 1.0 },
                                            radius: th::c().radius_md.into(),
                                        },
                                        shadow: if speaking {
                                            th::c().glow_shadow(th::c().status_p2p, 0.30)
                                        } else {
                                            iced::Shadow::default()
                                        },
                                        ..Default::default()
                                    });

                                    r = r.push(
                                        mouse_area(card)
                                            .interaction(mouse::Interaction::Pointer)
                                            .on_enter(Message::MemberHoverEnter(
                                                active_ch_id_str.clone(),
                                                m.user_id.clone(),
                                            ))
                                            .on_exit(Message::MemberHoverExit(
                                                active_ch_id_str.clone(),
                                                m.user_id.clone(),
                                            ))
                                            .on_right_press(Message::OpenMemberCtxMenu {
                                                channel_id: self.active_channel_id.clone(),
                                                user_id: m.user_id.clone(),
                                                display_name: m.display_name.clone(),
                                                server_muted: m.server_muted,
                                            }),
                                    );
                                }
                                for _ in chunk.len()..cols {
                                    r = r.push(container("").width(Length::Fill));
                                }
                                grid_col = grid_col.push(r);
                            }
                            stage_col = stage_col.push(grid_col);
                        }
                    }

                    body = body.push(
                        column![
                            container(stage_col)
                                .padding([12, 18])
                                .width(Length::Fill)
                                .style(th::panel(th::c().bg_main)),
                            container("")
                                .width(Length::Fill)
                                .height(1)
                                .style(th::panel(th::c().line_divider)),
                        ],
                    );
                }

                let msgs = self
                    .active_channel_id
                    .as_deref()
                    .and_then(|id| self.messages.get(id))
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);

                let mut msg_col = column![].spacing(4);
                if msgs.is_empty() {
                    msg_col = msg_col.push(
                        container(
                            column![
                                icon(Icon::Hash, 24.0, th::c().text_muted),
                                text(format!("欢迎来到 {ch_title}"))
                                    .size(15)
                                    .font(th::UI_FONT_SEMIBOLD)
                                    .color(th::c().text_primary),
                                text("还没有消息，发第一条消息打个招呼吧。")
                                    .size(12)
                                    .color(th::c().text_muted),
                            ]
                            .spacing(6)
                            .align_x(Alignment::Center),
                        )
                        .padding([40, 20])
                        .width(Length::Fill)
                        .align_x(Alignment::Center),
                    );
                } else {
                    let mut prev_msg: Option<&rushhush_core::api_client::ChatMessage> = None;
                    for m in msgs {
                        let date_key = message_date_key(&m.created_at);
                        let prev_date = prev_msg.map(|p| message_date_key(&p.created_at));
                        if prev_date != Some(date_key) && !date_key.is_empty() {
                            msg_col = msg_col.push(
                                container(
                                    row![
                                        container("")
                                            .width(Length::Fill)
                                            .height(1)
                                            .style(th::panel(th::c().line_divider)),
                                        text(date_key.to_string())
                                            .size(10)
                                            .font(th::NUMERIC_FONT)
                                            .color(th::c().text_muted),
                                        container("")
                                            .width(Length::Fill)
                                            .height(1)
                                            .style(th::panel(th::c().line_divider)),
                                    ]
                                    .spacing(10)
                                    .align_y(Alignment::Center),
                                )
                                .padding([8, 0]),
                            );
                        }

                        let grouped = prev_msg
                            .map(|p| should_group_messages(p, m))
                            .unwrap_or(false);
                        let short_time = format_short_time(&m.created_at);

                        let mut msg_body = column![].spacing(3);
                        if !grouped {
                            msg_body = msg_body.push(
                                row![
                                    text(&m.author_display_name)
                                        .size(13)
                                        .font(th::UI_FONT_SEMIBOLD)
                                        .color(th::c().text_primary),
                                    text(short_time.clone())
                                        .size(10)
                                        .font(th::NUMERIC_FONT)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(8)
                                .align_y(Alignment::Center),
                            );
                        }
                        if !m.content.is_empty() {
                            msg_body =
                                msg_body.push(text(&m.content).size(13).color(th::c().text_secondary));
                        }
                        if !m.attachments.is_empty() {
                            let mut att_col = column![].spacing(6);
                            for att in &m.attachments {
                                att_col = att_col.push(self.view_message_attachment(att));
                            }
                            msg_body = msg_body.push(att_col);
                        }

                        let row_content = if grouped {
                            row![
                                container(
                                    text(short_time)
                                        .size(9)
                                        .font(th::NUMERIC_FONT)
                                        .color(th::c().text_disabled),
                                )
                                .width(34)
                                .align_x(Alignment::Center),
                                msg_body,
                            ]
                            .spacing(10)
                            .align_y(Alignment::Start)
                        } else {
                            row![
                                deterministic_avatar(
                                    &m.author_id,
                                    &m.author_display_name,
                                    34.0,
                                    false,
                                    false,
                                ),
                                msg_body,
                            ]
                            .spacing(10)
                            .align_y(Alignment::Start)
                        };

                        msg_col = msg_col.push(
                            container(row_content)
                                .padding(Padding {
                                    top: if grouped { 1.0 } else { 8.0 },
                                    right: 4.0,
                                    bottom: 1.0,
                                    left: 4.0,
                                })
                                .width(Length::Fill),
                        );
                        prev_msg = Some(m);
                    }
                }

                body = body.push(
                    slim_scrollable(container(msg_col).padding([12, 18])).height(Length::Fill),
                );

                let mut composer_col = column![].spacing(8);
                if let Some(ch_id) = self.active_channel_id.as_deref() {
                    let pending_for_ch: Vec<&PendingAttachment> = self
                        .pending_attachments
                        .iter()
                        .filter(|p| p.channel_id == ch_id)
                        .collect();
                    if !pending_for_ch.is_empty() {
                        let mut strip_row = row![].spacing(8).align_y(Alignment::Center);
                        for item in pending_for_ch {
                            let status_txt = if item.uploading {
                                ("上传中...", th::c().status_relay)
                            } else if item.error.is_some() {
                                ("上传失败", th::c().status_danger)
                            } else {
                                ("已就绪", th::c().status_p2p)
                            };
                            let display_name = truncate_label(&item.filename, 26);
                            let size_label = api_client::format_file_size(item.size);
                            strip_row = strip_row.push(
                                container(
                                    row![
                                        column![
                                            text(display_name)
                                                .size(12)
                                                .color(th::c().text_primary),
                                            row![
                                                text(size_label)
                                                    .size(10)
                                                    .color(th::c().text_muted),
                                                text(status_txt.0)
                                                    .size(10)
                                                    .color(status_txt.1),
                                            ]
                                            .spacing(6),
                                        ]
                                        .spacing(2),
                                        button(text("×").size(13))
                                            .padding([2, 6])
                                            .style(th::btn_nav_tab(false, false))
                                            .on_press(Message::RemovePendingAttachment(
                                                item.local_id,
                                            )),
                                    ]
                                    .spacing(8)
                                    .align_y(Alignment::Center),
                                )
                                .padding([6, 10])
                                .style(th::box_style(th::c().bg_surface, th::c().border_subtle, 6.0)),
                            );
                        }
                        composer_col = composer_col.push(
                            scrollable(strip_row)
                                .direction(scrollable::Direction::Horizontal(th::thin_h_scrollbar()))
                                .style(th::dark_scrollable),
                        );
                    }
                }

                let pill_composer = container(
                    row![
                        with_tooltip(
                            button(
                                container(icon(Icon::Paperclip, 15.0, th::c().text_secondary))
                                    .center_x(Length::Fill)
                                    .center_y(Length::Fill),
                            )
                            .width(34)
                            .height(34)
                            .padding(0)
                            .style(th::btn_channel(false))
                            .on_press(Message::PickAttachments),
                            "添加附件",
                            tooltip::Position::Top,
                        ),
                        text_input(&format!("发送消息到 {ch_title} ..."), &self.chat_draft)
                            .id(self.chat_input_id.clone())
                            .on_input(Message::ChatDraftChanged)
                            .on_submit(Message::SendMessage)
                            .padding([8, 4])
                            .size(13)
                            .style(th::input_borderless_style),
                        with_tooltip(
                            button(
                                container(icon(Icon::Send, 14.0, iced::Color::WHITE))
                                    .center_x(Length::Fill)
                                    .center_y(Length::Fill),
                            )
                            .width(34)
                            .height(34)
                            .padding(0)
                            .style(th::btn_primary)
                            .on_press(Message::SendMessage),
                            "发送消息 (Enter)",
                            tooltip::Position::Top,
                        ),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([5, 6])
                .width(Length::Fill)
                .style(th::box_style(
                    th::c().bg_input,
                    th::c().border_strong,
                    th::c().radius_lg,
                ));

                composer_col = composer_col.push(pill_composer);

                body = body.push(
                    container(composer_col)
                        .padding([10, 18])
                        .width(Length::Fill)
                        .style(th::panel(th::c().bg_main)),
                );
            }

            CenterTab::Topo => {
                let dsp = AppRuntime::audio_dsp_status();
                let (tr_label, tr_fg, tr_bg) = self.transport_label();
                let my_id = self.user.as_ref().map(|u| u.id.as_str()).unwrap_or("");
                let my_name = self
                    .user
                    .as_ref()
                    .map(|u| u.display_name.as_str())
                    .unwrap_or("本机");
                let rtt_text = self
                    .active_rtt_ms
                    .map(|r| format!("{r} ms"))
                    .unwrap_or_else(|| "—".to_string());

                let local_ip = self
                    .easytier_status
                    .voice
                    .virtual_ipv4
                    .as_deref()
                    .unwrap_or("127.0.0.1")
                    .to_string();
                let peer_members: Vec<&VoiceMemberState> = active_members
                    .iter()
                    .filter(|m| m.user_id != my_id)
                    .collect();
                let topo_peers: Vec<TopoPeerNode> = peer_members
                    .iter()
                    .map(|m| TopoPeerNode {
                        name: m.display_name.clone(),
                        transport: if !m.active_transport.is_empty() {
                            m.active_transport.clone()
                        } else {
                            self.active_transport.clone()
                        },
                        rtt_ms: m.rtt_ms.or(self.active_rtt_ms),
                        muted: m.muted || m.server_muted,
                        bitrate_kbps: m.audio_bitrate_kbps,
                    })
                    .collect();

                let topo_card = container(
                    column![
                        row![
                            text("实时节点与链路拓扑")
                                .size(15)
                                .font(th::UI_FONT_SEMIBOLD)
                                .color(th::c().text_primary),
                            container("").width(Length::Fill),
                            pill_mono(format!("{tr_label} · RTT {rtt_text}"), tr_bg, tr_fg),
                        ]
                        .align_y(Alignment::Center),
                        canvas_widgets::view_topology_graph(
                            my_name.to_string(),
                            local_ip,
                            self.active_transport.clone(),
                            topo_peers,
                            self.topo_anim_phase,
                        ),
                        canvas_widgets::view_rtt_sparkline(
                            &self.rtt_history.iter().copied().collect::<Vec<_>>(),
                            tr_fg,
                        ),
                        text(format!(
                            "P2P 桥接: {} · Probe 就绪: {} · TX {} / RX {} / 丢包 {}",
                            if self.p2p_status.active {
                                &self.p2p_status.local_addr
                            } else {
                                "未启用（SFU 兜底）"
                            },
                            if self.p2p_status.peer_ready {
                                "是"
                            } else {
                                "否"
                            },
                            self.p2p_status.tx_packets,
                            self.p2p_status.rx_packets,
                            self.p2p_status.lost_packets,
                        ))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                    ]
                    .spacing(12),
                )
                .padding(18)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle));

                let has_easytier_cap = self.plugin_host.has_capability(CAP_MESH_EASYTIER);
                let backend_label = match self.easytier_status.backend.as_str() {
                    "external" => "external (独立插件进程)",
                    "builtin" => "builtin (内建兜底)",
                    _ => "unavailable (不可用)",
                };
                let (backend_bg, backend_fg) = match self.easytier_status.backend.as_str() {
                    "external" => (th::c().status_p2p_soft, th::c().status_p2p),
                    "builtin" => (th::c().status_relay_soft, th::c().status_relay),
                    _ => (th::c().status_danger_soft, th::c().status_danger),
                };

                let mut mesh_col = column![
                    row![
                        text("EasyTier 虚拟局域网 (Game LAN) 与语音 P2P 状态")
                            .size(15)
                            .color(th::c().text_primary),
                        container("").width(Length::Fill),
                        pill(backend_label, backend_bg, backend_fg),
                    ]
                    .align_y(Alignment::Center),
                    text(format!(
                        "easytier-core 路径：{}（{}）",
                        if self.easytier_status.easytier_path.is_empty() {
                            "—"
                        } else {
                            self.easytier_status.easytier_path.as_str()
                        },
                        if self.easytier_status.easytier_available {
                            "已就绪"
                        } else {
                            "未找到"
                        }
                    ))
                    .size(11)
                    .color(th::c().text_muted),
                ]
                .spacing(10);

                if !has_easytier_cap {
                    mesh_col = mesh_col.push(
                        container(
                            row![
                                text("EasyTier 插件当前未启用或不可用，语音已自动使用 SFU 中转。")
                                    .size(12)
                                    .color(th::c().status_relay),
                                container("").width(Length::Fill),
                                button(text("前往插件管理").size(11))
                                    .padding([5, 10])
                                    .style(th::btn_secondary(false))
                                    .on_press(Message::OpenPluginsSettings),
                            ]
                            .align_y(Alignment::Center)
                            .spacing(8),
                        )
                        .padding(10)
                        .width(Length::Fill)
                        .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 8.0)),
                    );
                }

                let p2p_attached = self.easytier_status.game_lan.running
                    && self.joined_voice_id.is_some()
                    && self.game_lan_channel_id.as_deref() == self.joined_voice_id.as_deref();
                let voice_box_col = column![
                    row![
                        text("语音 P2P 附加状态（复用 Game LAN）")
                            .size(13)
                            .color(th::c().text_primary),
                        container("").width(Length::Fill),
                        pill(
                            if self.active_transport.starts_with("p2p") {
                                "P2P 直连中"
                            } else if p2p_attached {
                                "已附加 · 等待全员入网"
                            } else {
                                "SFU 中转"
                            },
                            if self.active_transport.starts_with("p2p") {
                                th::c().status_p2p_soft
                            } else if p2p_attached {
                                th::c().status_relay_soft
                            } else {
                                th::c().bg_elevated
                            },
                            if self.active_transport.starts_with("p2p") {
                                th::c().status_p2p
                            } else if p2p_attached {
                                th::c().status_relay
                            } else {
                                th::c().text_muted
                            },
                        ),
                    ]
                    .align_y(Alignment::Center),
                    text(if self.active_transport.starts_with("p2p") {
                        format!(
                            "当前通过 Game LAN 虚拟 IP (UDP 19100) 点对点传输语音 · RTT: {}",
                            self.active_rtt_ms
                                .map(|r| format!("{r}ms"))
                                .unwrap_or_else(|| "—".to_string())
                        )
                    } else {
                        "仅启动单个 easytier-core 进程；房内全员加入同频道 Game LAN 后自动切为 P2P 语音，否则无缝走 SFU 中转。".to_string()
                    })
                    .size(11)
                    .color(th::c().text_secondary),
                ]
                .spacing(6);

                // Game LAN (TUN) session box
                let mut lan_box_col = column![
                    row![
                        text("游戏局域网会话 (TUN)")
                            .size(13)
                            .color(th::c().text_primary),
                        container("").width(Length::Fill),
                        pill(
                            if self.easytier_status.game_lan.running {
                                "运行中"
                            } else {
                                "空闲"
                            },
                            if self.easytier_status.game_lan.running {
                                th::c().status_p2p_soft
                            } else {
                                th::c().bg_elevated
                            },
                            if self.easytier_status.game_lan.running {
                                th::c().status_p2p
                            } else {
                                th::c().text_muted
                            },
                        ),
                    ]
                    .align_y(Alignment::Center),
                    text(format!(
                        "网络：{} · 虚拟 IP：{} · PID：{}",
                        self.easytier_status
                            .game_lan
                            .active_network
                            .as_deref()
                            .unwrap_or("—"),
                        self.easytier_status
                            .game_lan
                            .virtual_ipv4
                            .as_deref()
                            .unwrap_or("—"),
                        self.easytier_status
                            .game_lan
                            .pid
                            .map(|p| p.to_string())
                            .unwrap_or_else(|| "—".to_string())
                    ))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::c().text_secondary),
                    row![
                        button(text(if self.show_game_lan_logs { "隐藏日志" } else { "查看日志" }).size(11))
                            .padding([4, 10])
                            .style(th::btn_secondary(self.show_game_lan_logs))
                            .on_press(Message::ToggleGameLanLogs),
                        button(text(if self.game_lan_busy { "处理中..." } else { "启动游戏联机 TUN" }).size(11))
                            .padding([4, 10])
                            .style(th::btn_p2p)
                            .on_press_maybe(
                                if !self.game_lan_busy
                                    && self.plugin_host.has_capability(CAP_MESH_EASYTIER)
                                    && !self.easytier_status.game_lan.running
                                {
                                    Some(Message::StartGameLanTun)
                                } else {
                                    None
                                }
                            ),
                        button(text("停止游戏联机 TUN").size(11))
                            .padding([4, 10])
                            .style(th::btn_danger)
                            .on_press_maybe(
                                if !self.game_lan_busy && self.easytier_status.game_lan.running {
                                    Some(Message::StopGameLanTun)
                                } else {
                                    None
                                },
                            ),
                    ]
                    .spacing(8),
                ]
                .spacing(6);

                if self.show_game_lan_logs {
                    let logs_text = if self.easytier_status.game_lan.recent_logs.is_empty() {
                        "暂无日志输出".to_string()
                    } else {
                        self.easytier_status.game_lan.recent_logs.join("\n")
                    };
                    lan_box_col = lan_box_col.push(
                        container(
                            text(logs_text)
                                .size(10)
                                .font(th::MONO_FONT)
                                .color(th::c().text_muted),
                        )
                        .padding(8)
                        .width(Length::Fill)
                        .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0)),
                    );
                }

                mesh_col = mesh_col
                    .push(
                        container(voice_box_col)
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
                    )
                    .push(
                        container(lan_box_col)
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
                    )
                    .push(
                        row![
                            button(text("刷新联机状态").size(12))
                                .padding([7, 14])
                                .style(th::btn_secondary(false))
                                .on_press(Message::RefreshSidecar),
                        ]
                        .spacing(8),
                    );

                let mesh_card = container(mesh_col)
                    .padding(18)
                    .width(Length::Fill)
                    .style(th::card_style(th::c().border_subtle));

                let dsp_card = container(
                    column![
                        row![
                            text("原生 Rust 降噪引擎（cpal WASAPI）")
                                .size(15)
                                .color(th::c().text_primary),
                            container("").width(Length::Fill),
                            pill_mono(
                                format!(
                                    "{} · {}kHz",
                                    dsp.default_backend.to_uppercase(),
                                    dsp.sample_rate_hz / 1000
                                ),
                                th::c().status_p2p_soft,
                                th::c().status_p2p,
                            ),
                        ]
                        .align_y(Alignment::Center),
                        text(format!("可用后端：{}", dsp.backends.join(", ")))
                            .size(12)
                            .color(th::c().text_secondary),
                        text(format!(
                            "处理帧长：{} samples (10ms) · 零 WebView 沙箱 · Opus LowDelay/Audio",
                            dsp.frame_samples
                        ))
                        .size(12)
                        .color(th::c().text_secondary),
                        text(format!(
                            "实时状态：{} · VAD {}% · 噪声门：{}",
                            if self.native_metrics.active {
                                "采集中"
                            } else {
                                "空闲"
                            },
                            (self.native_metrics.vad_prob * 100.0).round() as u32,
                            if self.native_metrics.gate_open {
                                "开启"
                            } else {
                                "静音关闭"
                            }
                        ))
                        .size(12)
                        .font(th::MONO_FONT)
                        .color(th::c().accent_sfu),
                    ]
                    .spacing(8),
                )
                .padding(18)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle));

                body = body.push(
                    scrollable(
                        container(column![topo_card, mesh_card, dsp_card].spacing(14)).padding(20),
                    )
                    .direction(scrollable::Direction::Vertical(th::thin_scrollbar()))
                    .style(th::dark_scrollable)
                    .height(Length::Fill),
                );
            }

            CenterTab::PluginWorkspace => {
                let mut panels_col = column![].spacing(14);
                let mut panel_count = 0usize;
                for snap in &self.plugin_snapshots {
                    let Some(nodes) = snapshot_workspace_nodes(snap) else {
                        continue;
                    };
                    panel_count += 1;
                    let header_row = row![
                        icon(Icon::Puzzle, 14.0, th::c().accent_sfu),
                        text(&snap.name)
                            .size(14)
                            .font(th::UI_FONT_SEMIBOLD)
                            .color(th::c().text_primary),
                        pill_mono(snap.id.clone(), th::c().bg_rail, th::c().text_muted),
                        container("").width(Length::Fill),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center);
                    panels_col = panels_col.push(
                        container(
                            column![
                                header_row,
                                self.render_plugin_nodes(
                                    &snap.id,
                                    PluginSlot::WorkspaceCustomTab,
                                    nodes,
                                    false,
                                ),
                            ]
                            .spacing(12),
                        )
                        .padding(16)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle)),
                    );
                }
                if panel_count == 0 {
                    panels_col = panels_col.push(
                        container(
                            column![
                                text("当前没有已启用插件提供工作区面板。")
                                    .size(13)
                                    .color(th::c().text_muted),
                                button(text("← 返回频道").size(12))
                                    .padding([6, 12])
                                    .style(th::btn_secondary(false))
                                    .on_press(Message::CenterTabChanged(CenterTab::Voice)),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle)),
                    );
                }
                body = body.push(
                    slim_scrollable(container(panels_col).padding(20).width(Length::Fill))
                        .height(Length::Fill),
                );
            }

            CenterTab::GameLan => {
                let sub_bar = row![
                    button(text("联机控制台").size(12))
                        .padding([7, 14])
                        .style(th::btn_secondary(self.game_lan_tab == GameLanSubTab::Console))
                        .on_press(Message::GameLanSubTabChanged(GameLanSubTab::Console)),
                    button(text("EasyTier 配置").size(12))
                        .padding([7, 14])
                        .style(th::btn_secondary(self.game_lan_tab == GameLanSubTab::Config))
                        .on_press(Message::GameLanSubTabChanged(GameLanSubTab::Config)),
                    container("").width(Length::Fill),
                    pill("房间隔离网与当前频道一致", th::c().accent_sfu_soft, th::c().accent_sfu),
                ]
                .spacing(8)
                .align_y(Alignment::Center);

                if self.game_lan_tab == GameLanSubTab::Config {
                    body = body.push(
                        scrollable(
                            container(column![sub_bar, self.view_easytier_config_tab()].spacing(14))
                                .padding(20),
                        )
                        .direction(scrollable::Direction::Vertical(th::thin_scrollbar()))
                        .style(th::dark_scrollable)
                        .height(Length::Fill),
                    );
                } else {
                    let has_easytier_cap = self.plugin_host.has_capability(CAP_MESH_EASYTIER);
                    let backend_label = match self.easytier_status.backend.as_str() {
                        "external" => "external",
                        "builtin" => "builtin",
                        _ => "unavailable",
                    };
                    let (b_bg, b_fg) = match self.easytier_status.backend.as_str() {
                        "external" => (th::c().status_p2p_soft, th::c().status_p2p),
                        "builtin" => (th::c().status_relay_soft, th::c().status_relay),
                        _ => (th::c().status_danger_soft, th::c().status_danger),
                    };

                    let mut gl_col = column![
                        row![
                            column![
                                row![
                                    text("游戏局域网联机（EasyTier TUN）")
                                        .size(15)
                                        .color(th::c().text_primary),
                                    pill(format!("backend: {backend_label}"), b_bg, b_fg),
                                ]
                                .spacing(8)
                                .align_y(Alignment::Center),
                                text("全局仅运行单个 EasyTier 进程；加入同频道 Game LAN 后，房内全员在网时语音自动附加为 P2P 直连。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                            ]
                            .spacing(3),
                            container("").width(Length::Fill),
                            button(text("获取当前频道联机票据").size(12))
                                .padding([8, 14])
                                .style(th::btn_p2p)
                                .on_press_maybe(if has_easytier_cap {
                                    Some(Message::JoinGameLan)
                                } else {
                                    None
                                }),
                        ]
                        .align_y(Alignment::Center),
                    ]
                    .spacing(12);

                    if !has_easytier_cap {
                        gl_col = gl_col.push(
                            container(
                                row![
                                    column![
                                        text("EasyTier 插件当前未启用或不可用")
                                            .size(13)
                                            .color(th::c().status_relay),
                                        text("游戏局域网联机功能需要 rushhush.easytier 插件提供 mesh.easytier 能力。语音通话已自动回落至 SFU 中转。")
                                            .size(11)
                                            .color(th::c().text_secondary),
                                    ]
                                    .spacing(3),
                                    container("").width(Length::Fill),
                                    button(text("前往插件管理").size(12))
                                        .padding([7, 14])
                                        .style(th::btn_primary)
                                        .on_press(Message::OpenPluginsSettings),
                                ]
                                .spacing(10)
                                .align_y(Alignment::Center),
                            )
                            .padding(14)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 8.0)),
                        );
                    }

                    // Unified Game LAN + attached voice P2P status summary
                    let voice_p2p_label = if self.active_transport.starts_with("p2p") {
                        "语音 P2P: 直连中"
                    } else if self.easytier_status.game_lan.running
                        && self.joined_voice_id.is_some()
                        && self.game_lan_channel_id.as_deref() == self.joined_voice_id.as_deref()
                    {
                        "语音 P2P: 已附加(等待全员)"
                    } else {
                        "语音 P2P: SFU 中转"
                    };
                    let mut status_row_col = column![
                        row![
                            pill(
                                if self.easytier_status.game_lan.running {
                                    "游戏 TUN: 运行中"
                                } else {
                                    "游戏 TUN: 空闲"
                                },
                                if self.easytier_status.game_lan.running {
                                    th::c().status_p2p_soft
                                } else {
                                    th::c().bg_elevated
                                },
                                if self.easytier_status.game_lan.running {
                                    th::c().status_p2p
                                } else {
                                    th::c().text_muted
                                },
                            ),
                            text(format!(
                                "频道: {} · PID: {} · IP: {}",
                                self.game_lan_channel_id.as_deref().unwrap_or("—"),
                                self.easytier_status
                                    .game_lan
                                    .pid
                                    .map(|p| p.to_string())
                                    .unwrap_or_else(|| "—".to_string()),
                                self.easytier_status
                                    .game_lan
                                    .virtual_ipv4
                                    .as_deref()
                                    .unwrap_or("—")
                            ))
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                            container("").width(Length::Fill),
                            pill(
                                voice_p2p_label,
                                if self.active_transport.starts_with("p2p") {
                                    th::c().status_p2p_soft
                                } else {
                                    th::c().bg_elevated
                                },
                                if self.active_transport.starts_with("p2p") {
                                    th::c().status_p2p
                                } else {
                                    th::c().text_muted
                                },
                            ),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        row![
                            button(text("刷新状态").size(11))
                                .padding([4, 10])
                                .style(th::btn_secondary(false))
                                .on_press(Message::RefreshSidecar),
                            button(
                                text(if self.show_game_lan_logs {
                                    "隐藏 TUN 日志"
                                } else {
                                    "查看 TUN 日志"
                                })
                                .size(11),
                            )
                            .padding([4, 10])
                            .style(th::btn_secondary(self.show_game_lan_logs))
                            .on_press(Message::ToggleGameLanLogs),
                            button(text(if self.game_lan_busy { "处理中..." } else { "启动游戏联机 TUN" }).size(11))
                                .padding([4, 10])
                                .style(th::btn_p2p)
                                .on_press_maybe(
                                    if !self.game_lan_busy
                                        && has_easytier_cap
                                        && !self.easytier_status.game_lan.running
                                    {
                                        Some(Message::StartGameLanTun)
                                    } else {
                                        None
                                    },
                                ),
                            button(text("停止游戏联机 TUN").size(11))
                                .padding([4, 10])
                                .style(th::btn_danger)
                                .on_press_maybe(
                                    if !self.game_lan_busy && self.easytier_status.game_lan.running {
                                        Some(Message::StopGameLanTun)
                                    } else {
                                        None
                                    },
                                ),
                        ]
                        .spacing(8),
                    ]
                    .spacing(8);

                    if self.show_game_lan_logs {
                        let logs_text = if self.easytier_status.game_lan.recent_logs.is_empty() {
                            "暂无 TUN 日志输出".to_string()
                        } else {
                            self.easytier_status.game_lan.recent_logs.join("\n")
                        };
                        status_row_col = status_row_col.push(
                            container(
                                text(logs_text)
                                    .size(10)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_muted),
                            )
                            .padding(8)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0)),
                        );
                    }

                    gl_col = gl_col.push(
                        container(status_row_col)
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
                    );

                    if !self.game_msg.is_empty() {
                        gl_col = gl_col.push(
                            container(text(&self.game_msg).size(12).color(th::c().accent_sfu))
                                .padding(10)
                                .width(Length::Fill)
                                .style(th::box_style(th::c().accent_sfu_soft, th::c().accent_sfu, 8.0)),
                        );
                    }

                    if let Some(t) = &self.game_ticket {
                        gl_col = gl_col.push(
                            container(
                                column![
                                    text(format!("networkName: {}", t.network_name))
                                        .size(12)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_secondary),
                                    text(format!("virtualIpv4: {}", t.virtual_ipv4))
                                        .size(12)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_secondary),
                                    text(format!("kcpProxy: {} | mtu: {}", t.kcp_proxy, t.mtu))
                                        .size(12)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_secondary),
                                    row![
                                        button(text(if self.game_lan_busy { "处理中..." } else { "启动联机 TUN" }).size(12))
                                            .padding([7, 14])
                                            .style(th::btn_p2p)
                                            .on_press_maybe(
                                                if !self.game_lan_busy
                                                    && has_easytier_cap
                                                    && !self.easytier_status.game_lan.running
                                                {
                                                    Some(Message::StartGameLanTun)
                                                } else {
                                                    None
                                                }
                                            ),
                                        button(text("停止联机 TUN").size(12))
                                            .padding([7, 14])
                                            .style(th::btn_danger)
                                            .on_press_maybe(
                                                if !self.game_lan_busy
                                                    && self.easytier_status.game_lan.running
                                                {
                                                    Some(Message::StopGameLanTun)
                                                } else {
                                                    None
                                                },
                                            ),
                                        button(text("预览 easytier.toml").size(12))
                                            .padding([7, 14])
                                            .style(th::btn_secondary(false))
                                            .on_press_maybe(if has_easytier_cap {
                                                Some(Message::ExportGameLanToml)
                                            } else {
                                                None
                                            }),
                                    ]
                                    .spacing(8),
                                ]
                                .spacing(6),
                            )
                            .padding(14)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 8.0)),
                        );
                    }

                    if !self.game_toml.is_empty() {
                        gl_col = gl_col.push(
                            container(
                                text(&self.game_toml)
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_primary),
                            )
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 8.0)),
                        );
                    }

                    body = body.push(
                        scrollable(
                            container(
                                column![
                                    sub_bar,
                                    container(gl_col)
                                        .padding(18)
                                        .style(th::card_style(th::c().border_subtle)),
                                ]
                                .spacing(14),
                            )
                            .padding(20),
                        )
                        .direction(scrollable::Direction::Vertical(th::thin_scrollbar()))
                        .style(th::dark_scrollable)
                        .height(Length::Fill),
                    );
                }
            }

            CenterTab::Settings => {
                let sub_tabs = row![
                    button(
                        row![
                            icon(Icon::Palette, 13.0, if self.settings_tab == SettingsTab::Appearance { th::c().text_primary } else { th::c().text_muted }),
                            text("外观与皮肤").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(
                        self.settings_tab == SettingsTab::Appearance,
                        false
                    ))
                    .on_press(Message::SettingsTabChanged(SettingsTab::Appearance)),
                    button(
                        row![
                            icon(Icon::Mic, 13.0, if self.settings_tab == SettingsTab::Audio { th::c().text_primary } else { th::c().text_muted }),
                            text("语音与音频").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(self.settings_tab == SettingsTab::Audio, false))
                    .on_press(Message::SettingsTabChanged(SettingsTab::Audio)),
                    button(
                        row![
                            icon(Icon::Keyboard, 13.0, if self.settings_tab == SettingsTab::PttWindow { th::c().text_primary } else { th::c().text_muted }),
                            text("按键与窗口").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(
                        self.settings_tab == SettingsTab::PttWindow,
                        false
                    ))
                    .on_press(Message::SettingsTabChanged(SettingsTab::PttWindow)),
                    button(
                        row![
                            icon(Icon::Layers, 13.0, if self.settings_tab == SettingsTab::Overlay { th::c().text_primary } else { th::c().text_muted }),
                            text("悬浮窗").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(
                        self.settings_tab == SettingsTab::Overlay,
                        false
                    ))
                    .on_press(Message::SettingsTabChanged(SettingsTab::Overlay)),
                    button(
                        row![
                            icon(Icon::Puzzle, 13.0, if self.settings_tab == SettingsTab::Plugins { th::c().text_primary } else { th::c().text_muted }),
                            text("插件管理").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(
                        self.settings_tab == SettingsTab::Plugins,
                        false
                    ))
                    .on_press(Message::SettingsTabChanged(SettingsTab::Plugins)),
                    button(
                        row![
                            icon(Icon::Server, 13.0, if self.settings_tab == SettingsTab::Servers { th::c().text_primary } else { th::c().text_muted }),
                            text("服务器").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(
                        self.settings_tab == SettingsTab::Servers,
                        false
                    ))
                    .on_press(Message::SettingsTabChanged(SettingsTab::Servers)),
                    button(
                        row![
                            icon(Icon::Info, 13.0, if self.settings_tab == SettingsTab::About { th::c().text_primary } else { th::c().text_muted }),
                            text("关于").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([7, 11])
                    .style(th::btn_nav_tab(self.settings_tab == SettingsTab::About, false))
                    .on_press(Message::SettingsTabChanged(SettingsTab::About)),
                    container("").width(Length::Fill),
                    button(
                        row![
                            icon(Icon::LogOut, 13.0, th::c().status_danger),
                            text("退出登录").size(12),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .padding([6, 12])
                    .style(th::btn_danger)
                    .on_press(Message::Logout),
                ]
                .spacing(5)
                .align_y(Alignment::Center);

                let tab_content: Element<'_, Message> = match self.settings_tab {
                    SettingsTab::Appearance => self.view_settings_appearance(),
                    SettingsTab::Audio => {
                        let meter = canvas_widgets::view_audio_meter(
                            &self.rms_history.iter().copied().collect::<Vec<_>>(),
                            self.native_metrics.rms_level,
                            self.native_metrics.vad_prob,
                            self.gate_enabled,
                            self.vad_threshold,
                            self.native_metrics.gate_open,
                            self.native_metrics.active,
                            false,
                        );

                        let devices_card = container(
                            column![
                                row![
                                    text("原生音频设备（WASAPI）")
                                        .size(15)
                                        .color(th::c().text_primary),
                                    container("").width(Length::Fill),
                                    button(text("刷新设备").size(11))
                                        .padding([4, 10])
                                        .style(th::btn_secondary(false))
                                        .on_press(Message::RefreshAudioDevices),
                                ]
                                .align_y(Alignment::Center),
                                row![
                                    column![
                                        text("输入设备（麦克风）").size(11).color(th::c().text_muted),
                                        pick_list(
                                            self.input_devices.as_slice(),
                                            Some(&self.selected_input),
                                            Message::InputDeviceSelected,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill)
                                        .style(th::pick_list_style)
                                        .menu_style(th::menu_style),
                                    ]
                                    .width(Length::Fill)
                                    .spacing(4),
                                    column![
                                        text("输出设备（扬声器）").size(11).color(th::c().text_muted),
                                        pick_list(
                                            self.output_devices.as_slice(),
                                            Some(&self.selected_output),
                                            Message::OutputDeviceSelected,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill)
                                        .style(th::pick_list_style)
                                        .menu_style(th::menu_style),
                                    ]
                                    .width(Length::Fill)
                                    .spacing(4),
                                ]
                                .spacing(14),
                                row![
                                    text("原生降噪回环试听").size(12).color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    button(
                                        text(if self.native_test_on {
                                            "停止测试"
                                        } else {
                                            "开始测试"
                                        })
                                        .size(11),
                                    )
                                    .padding([5, 12])
                                    .style(if self.native_test_on {
                                        th::btn_danger
                                            as fn(&iced::Theme, button::Status) -> button::Style
                                    } else {
                                        th::btn_p2p
                                    })
                                    .on_press(Message::ToggleNativeLoopback),
                                ]
                                .align_y(Alignment::Center),
                                meter,
                                text(format!(
                                    "VAD 概率: {}%  ·  门限: {}",
                                    (self.native_metrics.vad_prob * 100.0).round() as u32,
                                    if self.native_metrics.active {
                                        if self.native_metrics.gate_open {
                                            "开启"
                                        } else {
                                            "静音"
                                        }
                                    } else {
                                        "未启动"
                                    }
                                ))
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::c().text_muted),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        let mut dsp_col = column![
                            text("AI 降噪与音频处理").size(15).color(th::c().text_primary),
                            column![
                                text("降噪模式（实时热切）").size(11).color(th::c().text_muted),
                                pick_list(
                                    UiNoiseOption::ALL.as_slice(),
                                    Some(self.noise_mode),
                                    Message::NoiseModeChanged,
                                )
                                .text_size(12)
                                .width(Length::Fill)
                                .style(th::pick_list_style)
                                .menu_style(th::menu_style),
                            ]
                            .spacing(4),
                            checkbox(self.high_pass_on)
                                .label("80Hz 低切高通（抗喷麦）")
                                .on_toggle(Message::HighPassToggled)
                                .text_size(12)
                                .style(th::checkbox_style),
                            checkbox(self.gate_enabled)
                                .label("VAD 噪声门（防键盘漏麦）")
                                .on_toggle(Message::GateToggled)
                                .text_size(12)
                                .style(th::checkbox_style),
                        ]
                        .spacing(10);

                        if self.gate_enabled {
                            dsp_col = dsp_col.push(
                                column![
                                    row![
                                        text("VAD 门限阈值").size(11).color(th::c().text_muted),
                                        container("").width(Length::Fill),
                                        text(format!(
                                            "{}%",
                                            (self.vad_threshold * 100.0).round() as u32
                                        ))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::c().accent_sfu),
                                    ],
                                    slider(
                                        0.05..=0.85,
                                        self.vad_threshold,
                                        Message::VadThresholdChanged
                                    )
                                    .step(0.05_f32)
                                    .style(th::slider_style),
                                ]
                                .spacing(4),
                            );
                        }

                        let dsp_card = container(dsp_col)
                            .padding(18)
                            .width(Length::Fill)
                            .style(th::card_style(th::c().border_subtle));

                        let mut plugin_audio_col = column![
                            text("插件音效注入（Soundboard）")
                                .size(15)
                                .font(th::UI_FONT_SEMIBOLD)
                                .color(th::c().text_primary),
                            checkbox(self.allow_plugin_audio_inject)
                                .label("允许已授权插件向语音频道注入短音效（voice.playClip）")
                                .on_toggle(Message::AllowPluginAudioInjectToggled)
                                .text_size(12)
                                .style(th::checkbox_style),
                            text("默认关闭；在降噪 / VAD 门限之后独立混入上行音频，不开启 WebView 麦克风权限。")
                                .size(11)
                                .color(th::c().text_muted),
                        ]
                        .spacing(10);

                        if self.allow_plugin_audio_inject {
                            plugin_audio_col = plugin_audio_col.push(
                                column![
                                    row![
                                        text("插件音频增益").size(11).color(th::c().text_muted),
                                        container("").width(Length::Fill),
                                        text(format!(
                                            "{}%",
                                            (self.plugin_audio_gain * 100.0).round() as u32
                                        ))
                                        .size(11)
                                        .font(th::NUMERIC_FONT)
                                        .color(th::c().accent_sfu),
                                    ],
                                    slider(
                                        0.0..=1.0,
                                        self.plugin_audio_gain,
                                        Message::PluginAudioGainChanged,
                                    )
                                    .step(0.05_f32)
                                    .style(th::slider_style),
                                ]
                                .spacing(4),
                            );
                        }

                        let plugin_audio_card = container(plugin_audio_col)
                            .padding(18)
                            .width(Length::Fill)
                            .style(th::card_style(th::c().border_subtle));

                        let bitrate_card = container(
                            column![
                                text("发送音质与自适应码率")
                                    .size(15)
                                    .color(th::c().text_primary),
                                pick_list(
                                    UserBitratePref::ALL.as_slice(),
                                    Some(self.send_bitrate_pref),
                                    Message::SendBitratePrefChanged,
                                )
                                .text_size(12)
                                .width(Length::Fill)
                                .style(th::pick_list_style)
                                .menu_style(th::menu_style),
                                text({
                                    let eff = self.effective_audio_tier();
                                    let cap = self.channel_audio_cap();
                                    format!(
                                        "生效 {}k/{}ms · 频道上限 {}k{}",
                                        eff.bitrate_kbps(),
                                        eff.frame_ms(),
                                        cap.bitrate_kbps(),
                                        if self.adaptive_bitrate
                                            && self.adaptive_tier_cap.is_some()
                                        {
                                            "（弱网降档）"
                                        } else {
                                            ""
                                        }
                                    )
                                })
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(if self.adaptive_bitrate && self.adaptive_tier_cap.is_some()
                                {
                                    th::c().status_relay
                                } else {
                                    th::c().text_muted
                                }),
                                checkbox(self.adaptive_bitrate)
                                    .label("弱网自动降码率（高 RTT / 丢包）")
                                    .on_toggle(Message::AdaptiveBitrateToggled)
                                    .text_size(12)
                                    .style(th::checkbox_style),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        column![devices_card, dsp_card, plugin_audio_card, bitrate_card]
                            .spacing(14)
                            .into()
                    }
                    SettingsTab::PttWindow => {
                        let ptt_card = container(
                            column![
                                row![
                                    text("全局按键说话（Global PTT）")
                                        .size(15)
                                        .color(th::c().text_primary),
                                    container("").width(Length::Fill),
                                    pill(
                                        if self.ptt_enabled {
                                            if self.ptt_held {
                                                "按住开麦中"
                                            } else {
                                                "待命"
                                            }
                                        } else {
                                            "已关闭"
                                        },
                                        if self.ptt_held {
                                            th::c().status_p2p_soft
                                        } else {
                                            th::c().bg_elevated
                                        },
                                        if self.ptt_held {
                                            th::c().status_p2p
                                        } else {
                                            th::c().text_muted
                                        },
                                    ),
                                ]
                                .align_y(Alignment::Center),
                                checkbox(self.ptt_enabled)
                                    .label("启用按键说话（Windows GetAsyncKeyState，全屏游戏无焦点可用）")
                                    .on_toggle(Message::PttToggled)
                                    .text_size(12),
                                row![
                                    text("热键").size(12).color(th::c().text_secondary),
                                    pick_list(
                                        self.ptt_keys.as_slice(),
                                        Some(&self.ptt_key),
                                        Message::PttKeySelected,
                                    )
                                    .text_size(12)
                                    .width(160),
                                ]
                                .spacing(10)
                                .align_y(Alignment::Center),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        let ux_card = container(
                            column![
                                text("提示音、悬浮窗与窗口行为")
                                    .size(15)
                                    .color(th::c().text_primary),
                                checkbox(self.cues_enabled)
                                    .label("启用事件提示音（加入/离开/静音/解除静音/关闭扬声器）")
                                    .on_toggle(Message::CuesToggled)
                                    .text_size(12),
                                checkbox(self.close_to_tray)
                                    .label("通话中关闭窗口时最小化保持通话（未通话时点 × 直接退出）")
                                    .on_toggle(Message::CloseToTrayToggled)
                                    .text_size(12),
                                row![
                                    button(text(if self.overlay_enabled {
                                        "关闭游戏悬浮窗"
                                    } else {
                                        "开启游戏悬浮窗"
                                    }).size(12))
                                        .padding([7, 14])
                                        .style(th::btn_p2p)
                                        .on_press(Message::OverlayEnabledToggled(!self.overlay_enabled)),
                                    button(text("游戏悬浮窗设置").size(12))
                                        .padding([7, 14])
                                        .style(th::btn_secondary(false))
                                        .on_press(Message::SettingsTabChanged(SettingsTab::Overlay)),
                                    button(text("彻底退出客户端").size(12))
                                        .padding([7, 14])
                                        .style(th::btn_danger)
                                        .on_press(Message::QuitApp),
                                ]
                                .spacing(8),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        column![ptt_card, ux_card].spacing(14).into()
                    }
                    SettingsTab::Overlay => {
                        let status_label = if self.overlay_window_id.is_some() {
                            if self.overlay_locked {
                                "运行中（已锁定 · 鼠标穿透）"
                            } else {
                                "运行中（已解锁 · 可拖动）"
                            }
                        } else if self.overlay_enabled && self.overlay_auto_voice_only {
                            "已启用（加入语音频道后自动显示）"
                        } else {
                            "未开启"
                        };
                        let status_color = if self.overlay_window_id.is_some() {
                            if self.overlay_locked {
                                th::c().status_p2p
                            } else {
                                th::c().status_relay
                            }
                        } else if self.overlay_enabled {
                            th::c().accent_sfu
                        } else {
                            th::c().text_muted
                        };

                        let control_card = container(
                            column![
                                row![
                                    text("游戏内透明悬浮窗（Overlay）")
                                        .size(15)
                                        .color(th::c().text_primary),
                                    container("").width(Length::Fill),
                                    container(text(status_label).size(11).color(status_color))
                                        .padding([3, 8])
                                        .style(th::box_style(
                                            th::c().bg_input,
                                            status_color,
                                            999.0,
                                        )),
                                ]
                                .align_y(Alignment::Center),
                                text("独立无边框全透明置顶窗口，不占任务栏与 Alt+Tab，支持鼠标穿透防误触与游戏内全局快捷键。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                                checkbox(self.overlay_enabled)
                                    .label("启用游戏内悬浮窗")
                                    .on_toggle(Message::OverlayEnabledToggled)
                                    .text_size(12),
                                checkbox(self.overlay_auto_voice_only)
                                    .label("仅在加入语音频道时自动显示（解锁调整位置时始终可见）")
                                    .on_toggle(Message::OverlayAutoVoiceOnlyToggled)
                                    .text_size(12),
                                row![
                                    if self.overlay_locked {
                                        button(text("解锁并拖动位置").size(12))
                                            .padding([7, 14])
                                            .style(th::btn_secondary(false))
                                            .on_press(Message::OverlayLockedToggled(false))
                                    } else {
                                        button(text("锁定位置（启用穿透）").size(12))
                                            .padding([7, 14])
                                            .style(th::btn_p2p)
                                            .on_press(Message::OverlayLockedToggled(true))
                                    },
                                    button(text(if self.overlay_enabled {
                                        "立即隐藏"
                                    } else {
                                        "立即开启"
                                    }).size(12))
                                        .padding([7, 14])
                                        .style(th::btn_secondary(self.overlay_enabled))
                                        .on_press(Message::OverlayEnabledToggled(!self.overlay_enabled)),
                                ]
                                .spacing(8),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        let mut anchor_row = row![].spacing(6);
                        for &anchor in OverlayAnchor::PRESETS {
                            anchor_row = anchor_row.push(
                                button(text(anchor.label()).size(12))
                                    .padding([6, 12])
                                    .style(th::btn_secondary(self.overlay_anchor == anchor))
                                    .on_press(Message::OverlayAnchorSelected(anchor)),
                            );
                        }

                        let mut max_row = row![].spacing(6);
                        for n in [4u8, 8u8, 12u8] {
                            max_row = max_row.push(
                                button(text(format!("{n} 人")).size(12))
                                    .padding([6, 12])
                                    .style(th::btn_secondary(self.overlay_max_members == n))
                                    .on_press(Message::OverlayMaxMembersChanged(n)),
                            );
                        }

                        let appearance_card = container(
                            column![
                                text("位置与显示外观").size(15).color(th::c().text_primary),
                                row![
                                    text("屏幕停靠角落").size(12).color(th::c().text_secondary),
                                    container("").width(Length::Fill),
                                    text(format!(
                                        "当前：{} ({:.0}, {:.0})",
                                        self.overlay_anchor.label(),
                                        self.overlay_x,
                                        self.overlay_y
                                    ))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_muted),
                                ]
                                .align_y(Alignment::Center),
                                anchor_row,
                                checkbox(self.overlay_speaking_only)
                                    .label("仅显示正在说话的成员")
                                    .on_toggle(Message::OverlaySpeakingOnlyToggled)
                                    .text_size(12),
                                checkbox(self.overlay_show_header)
                                    .label("显示顶部频道名与网络延迟微栏")
                                    .on_toggle(Message::OverlayShowHeaderToggled)
                                    .text_size(12),
                                column![
                                    row![
                                        text("最大显示成员数").size(12).color(th::c().text_secondary),
                                        container("").width(Length::Fill),
                                    ],
                                    max_row,
                                ]
                                .spacing(6),
                                column![
                                    row![
                                        text("胶囊不透明度").size(12).color(th::c().text_secondary),
                                        container("").width(Length::Fill),
                                        text(format!(
                                            "{}%",
                                            (self.overlay_opacity * 100.0).round() as u32
                                        ))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::c().accent_sfu),
                                    ],
                                    slider(
                                        0.40..=1.0,
                                        self.overlay_opacity,
                                        Message::OverlayOpacityChanged,
                                    )
                                    .step(0.05_f32),
                                ]
                                .spacing(4),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        let toggle_keys: Vec<String> = overlay::SUPPORTED_TOGGLE_HOTKEYS
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect();
                        let lock_keys: Vec<String> = overlay::SUPPORTED_LOCK_HOTKEYS
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect();

                        let hotkey_card = container(
                            column![
                                text("全局快捷键与兼容性说明")
                                    .size(15)
                                    .color(th::c().text_primary),
                                row![
                                    column![
                                        text("显示 / 隐藏悬浮窗")
                                            .size(11)
                                            .color(th::c().text_muted),
                                        pick_list(
                                            toggle_keys,
                                            Some(self.overlay_toggle_hotkey.clone()),
                                            Message::OverlayToggleHotkeyChanged,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill),
                                    ]
                                    .spacing(4)
                                    .width(Length::Fill),
                                    column![
                                        text("锁定 / 解锁拖动")
                                            .size(11)
                                            .color(th::c().text_muted),
                                        pick_list(
                                            lock_keys,
                                            Some(self.overlay_lock_hotkey.clone()),
                                            Message::OverlayLockHotkeyChanged,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill),
                                    ]
                                    .spacing(4)
                                    .width(Length::Fill),
                                ]
                                .spacing(12),
                                container(
                                    text("提示：原生透明置顶窗口完美支持无边框全屏（Borderless Fullscreen）与窗口化游戏，且不注入任何游戏进程、无反作弊封号风险。独占全屏（Exclusive Fullscreen）下请将游戏切换为无边框窗口模式。")
                                        .size(11)
                                        .color(th::c().text_muted),
                                )
                                .padding([8, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 6.0)),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        column![control_card, appearance_card, hotkey_card]
                            .spacing(14)
                            .into()
                    }
                    SettingsTab::Plugins => self.view_settings_plugins(),
                    SettingsTab::Servers => {
                        let mut srv_list = column![].spacing(6);
                        for s in &self.config.servers {
                            let active = SavedServer::normalized_url(&s.url)
                                == SavedServer::normalized_url(&self.server_url);
                            srv_list = srv_list.push(
                                container(
                                    row![
                                        column![
                                            text(&s.name).size(13).color(th::c().text_primary),
                                            text(&s.url)
                                                .size(11)
                                                .font(th::MONO_FONT)
                                                .color(th::c().text_muted),
                                        ]
                                        .spacing(2),
                                        container("").width(Length::Fill),
                                        button(text(if active { "当前" } else { "切换" }).size(11))
                                            .padding([5, 10])
                                            .style(th::btn_secondary(active))
                                            .on_press(Message::SwitchSavedServer(s.url.clone())),
                                        button(text("移除").size(11))
                                            .padding([5, 10])
                                            .style(th::btn_danger)
                                            .on_press(Message::RemoveSavedServer(s.url.clone())),
                                    ]
                                    .spacing(8)
                                    .align_y(Alignment::Center),
                                )
                                .padding([8, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 6.0)),
                            );
                        }

                        container(
                            column![
                                text("多服务器实例管理").size(15).color(th::c().text_primary),
                                text(format!(
                                    "配置文件路径：{}",
                                    config_store::config_path().display()
                                ))
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::c().text_muted),
                                srv_list,
                                row![
                                    text_input("实例名称（可选）", &self.new_server_name)
                                        .on_input(Message::NewServerNameChanged)
                                        .padding(8)
                                        .size(12)
                                        .width(150)
                                        .style(th::input_style),
                                    text_input("http://your-server:8080", &self.new_server_url)
                                        .on_input(Message::NewServerUrlChanged)
                                        .on_submit(Message::AddSavedServer)
                                        .padding(8)
                                        .size(12)
                                        .style(th::input_style),
                                    button(text("保存实例").size(12))
                                        .padding([8, 14])
                                        .style(th::btn_primary)
                                        .on_press(Message::AddSavedServer),
                                ]
                                .spacing(8),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle))
                        .into()
                    }
                    SettingsTab::About => {
                        let about_card = container(
                            column![
                                row![
                                    image(self.logo_handle.clone()).width(42).height(42),
                                    column![
                                        text("RushHush Desktop").size(18).color(th::c().text_primary),
                                        text("版本 v0.1.0 · 纯 Rust 原生客户端 (iced 0.14 GPU UI)")
                                            .size(12)
                                            .color(th::c().text_muted),
                                    ]
                                    .spacing(2),
                                ]
                                .spacing(12)
                                .align_y(Alignment::Center),
                                text("零 WebView / 零 Electron / 零浏览器权限弹窗，内嵌原生 WASAPI 采集、DeepFilterNet3、RNNoise、纯 Rust WebRTC SFU 与双模 EasyTier P2P 语音传输。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                            ]
                            .spacing(12),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().border_subtle));

                        let lgpl_card = container(
                            column![
                                row![
                                    text("EasyTier 独立 Sidecar 与 LGPL-3.0 合规声明")
                                        .size(15)
                                        .color(th::c().text_primary),
                                    container("").width(Length::Fill),
                                    pill("LGPL-3.0 隔离进程", th::c().status_relay_soft, th::c().status_relay),
                                ]
                                .align_y(Alignment::Center),
                                text("1. RushHush Desktop 通过独立外部插件进程 rushhush-plugin-easytier（通过本机 IPC 管道通信）拉起 easytier-core / easytier-core.exe，不对其进行静态链接或代码合并。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                                text("2. 插件仅通过版本化二进制帧协议与主程序交互，语音 (--no-tun) 与游戏联机 (TUN) 双会话独立隔离，满足 LGPL-3.0 对可替换独立组件的隔离要求。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                                text("3. 用户可在 plugins/rushhush.easytier/ 目录自行替换或停用该插件；停用后主程序自动回落至 SFU 中转且不影响基础语音通话。")
                                    .size(12)
                                    .color(th::c().text_secondary),
                            ]
                            .spacing(8),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::c().status_relay));

                        let licenses = [
                            ("iced 0.14", "MIT", "原生跨平台 GPU GUI 框架"),
                            ("cpal 0.18", "Apache-2.0", "原生 WASAPI/ALSA/CoreAudio 音频流"),
                            ("nnnoiseless 0.5", "BSD-3-Clause", "纯 Rust RNNoise 实时语音降噪"),
                            (
                                "deep-filter-rt 0.2",
                                "MIT / Apache-2.0",
                                "纯 Rust DeepFilterNet3 神经降噪",
                            ),
                            ("libopus (opus2 0.4)", "BSD-3-Clause", "官方 Xiph libopus 静态编解码（LowDelay/Audio）"),
                            ("webrtc 0.17", "MIT / Apache-2.0", "纯 Rust WebRTC SFU 协议栈"),
                            ("EasyTier Core", "LGPL-3.0 (Plugin)", "rushhush-plugin-easytier 独立进程 P2P Mesh / 游戏局域网"),
                        ];
                        let mut lic_col =
                            column![text("第三方开源组件与许可证").size(15).color(th::c().text_primary)]
                                .spacing(6);
                        for (name, lic, desc) in licenses {
                            lic_col = lic_col.push(
                                container(
                                    row![
                                        text(name).size(12).color(th::c().text_primary).width(150),
                                        pill(lic, th::c().accent_sfu_soft, th::c().accent_sfu),
                                        container("").width(Length::Fill),
                                        text(desc).size(11).color(th::c().text_muted),
                                    ]
                                    .spacing(10)
                                    .align_y(Alignment::Center),
                                )
                                .padding([7, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 6.0)),
                            );
                        }

                        let lic_card = container(lic_col)
                            .padding(18)
                            .width(Length::Fill)
                            .style(th::card_style(th::c().border_subtle));

                        column![about_card, lgpl_card, lic_card]
                            .spacing(14)
                            .into()
                    }
                };

                body = body.push(
                    container(sub_tabs)
                        .padding([10, 20])
                        .width(Length::Fill)
                        .style(th::box_style(th::c().bg_sidebar, th::c().line_divider, 0.0)),
                );
                body = body.push(
                    slim_scrollable(container(tab_content).padding(20)).height(Length::Fill),
                );
            }
        }

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(th::panel(th::c().bg_main))
            .into()
    }

    fn view_settings_appearance(&self) -> Element<'_, Message> {
        let skins = self.skin_registry.list();
        let mut grid = column![].spacing(12);
        for pair in skins.chunks(2) {
            let mut r = row![].spacing(12);
            for skin in pair {
                let active = skin.id() == self.active_skin_id;
                let sw = skin.preview_swatches();
                let preview = container(
                    row![
                        container("").width(16).height(46).style(th::panel(sw[0])),
                        container("").width(34).height(46).style(th::panel(sw[1])),
                        container(
                            container("")
                                .width(10)
                                .height(10)
                                .style(th::circle_fill(sw[3])),
                        )
                        .width(Length::Fill)
                        .height(46)
                        .align_x(Alignment::End)
                        .align_y(Alignment::End)
                        .padding(6)
                        .style(th::panel(sw[2])),
                    ],
                )
                .width(Length::Fill)
                .clip(true)
                .style(th::box_style(
                    sw[0],
                    th::c().border_subtle,
                    th::c().radius_sm,
                ));

                let badge_txt = skin.category().label();
                let (badge_bg, badge_fg) = match skin.category() {
                    th::SkinStyleKind::Gaming => (th::c().status_p2p_soft, th::c().status_p2p),
                    th::SkinStyleKind::Minimal => (th::c().accent_sfu_soft, th::c().accent_sfu),
                    th::SkinStyleKind::Classic => (th::c().bg_elevated, th::c().text_secondary),
                    th::SkinStyleKind::Custom => (th::c().status_relay_soft, th::c().status_relay),
                };

                let mut title_row = row![
                    text(skin.name())
                        .size(13)
                        .font(th::UI_FONT_SEMIBOLD)
                        .color(th::c().text_primary),
                    pill(badge_txt, badge_bg, badge_fg),
                    container("").width(Length::Fill),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if active {
                    title_row = title_row.push(icon(Icon::Check, 15.0, th::c().status_p2p));
                }

                let card_body = column![
                    preview,
                    title_row,
                    text(skin.description())
                        .size(11)
                        .color(th::c().text_muted),
                ]
                .spacing(8);

                r = r.push(
                    button(card_body)
                        .padding(14)
                        .width(Length::Fill)
                        .style(th::btn_card_select(
                            active,
                            th::c().status_p2p,
                            th::c().status_p2p_soft,
                        ))
                        .on_press(Message::SelectSkin(skin.id().to_string())),
                );
            }
            if pair.len() == 1 {
                r = r.push(container("").width(Length::Fill));
            }
            grid = grid.push(r);
        }

        let skins_card = container(
            column![
                row![
                    column![
                        text("界面皮肤与风格")
                            .size(15)
                            .font(th::UI_FONT_SEMIBOLD)
                            .color(th::c().text_primary),
                        text("在极简暗黑、电竞语聊、纯黑 OLED、午夜蓝、经典石墨灰及自定义皮肤间即时切换。")
                            .size(12)
                            .color(th::c().text_muted),
                    ]
                    .spacing(3),
                    container("").width(Length::Fill),
                    pill_mono(
                        format!("{} 套皮肤", skins.len()),
                        th::c().accent_sfu_soft,
                        th::c().accent_sfu,
                    ),
                ]
                .align_y(Alignment::Center),
                grid,
            ]
            .spacing(14),
        )
        .padding(18)
        .width(Length::Fill)
        .style(th::card_style(th::c().border_subtle));

        let layout_card = container(
            column![
                text("布局与密度")
                    .size(15)
                    .font(th::UI_FONT_SEMIBOLD)
                    .color(th::c().text_primary),
                row![
                    column![
                        text("紧凑间距模式").size(13).color(th::c().text_primary),
                        text("略微收紧内边距与留白，适合小屏或高信息密度场景。")
                            .size(11)
                            .color(th::c().text_muted),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    toggle_switch(
                        self.ui_density_compact,
                        Message::UiDensityChanged(!self.ui_density_compact),
                    ),
                ]
                .align_y(Alignment::Center),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
                row![
                    column![
                        text("默认展开右侧栏").size(13).color(th::c().text_primary),
                        text("显示成员独立音量、隐私模式与在线列表（亦可在顶栏随时开关）。")
                            .size(11)
                            .color(th::c().text_muted),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    toggle_switch(self.inspector_open, Message::ToggleInspector),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(12),
        )
        .padding(18)
        .width(Length::Fill)
        .style(th::card_style(th::c().border_subtle));

        let skins_path = config_store::skins_dir();
        let mut ext_col = column![
            row![
                text("自定义 JSON 皮肤扩展接口")
                    .size(15)
                    .font(th::UI_FONT_SEMIBOLD)
                    .color(th::c().text_primary),
                container("").width(Length::Fill),
                pill(
                    format!("自定义 {} 套", self.skin_registry.custom_count()),
                    th::c().status_relay_soft,
                    th::c().status_relay,
                ),
            ]
            .align_y(Alignment::Center),
            text(format!("皮肤目录：{}", skins_path.display()))
                .size(11)
                .font(th::MONO_FONT)
                .color(th::c().text_muted),
            text("将任意 *.json 皮肤文件放入上述目录（支持通过 base 字段继承内置皮肤，仅覆盖需要修改的颜色或圆角/阴影参数）。")
                .size(11)
                .color(th::c().text_secondary),
            row![
                button(
                    row![
                        icon(Icon::Download, 13.0, iced::Color::WHITE),
                        text("导出当前皮肤 JSON 模板").size(12),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([7, 14])
                .style(th::btn_primary)
                .on_press(Message::ExportSkinTemplate),
                button(
                    row![
                        icon(Icon::FolderOpen, 13.0, th::c().text_secondary),
                        text("打开皮肤目录").size(12),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([7, 12])
                .style(th::btn_secondary(false))
                .on_press(Message::OpenSkinsFolder),
                button(
                    row![
                        icon(Icon::Refresh, 13.0, th::c().text_secondary),
                        text("重新扫描皮肤").size(12),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([7, 12])
                .style(th::btn_secondary(false))
                .on_press(Message::ReloadSkins),
            ]
            .spacing(8),
        ]
        .spacing(10);

        if let Some(msg) = &self.skin_notice {
            ext_col = ext_col.push(
                container(text(msg).size(11).color(th::c().status_p2p))
                    .padding([7, 10])
                    .width(Length::Fill)
                    .style(th::box_style(
                        th::c().status_p2p_soft,
                        th::c().status_p2p,
                        th::c().radius_sm,
                    )),
            );
        }

        let ext_card = container(ext_col)
            .padding(18)
            .width(Length::Fill)
            .style(th::card_style(th::c().border_subtle));

        column![skins_card, layout_card, ext_card]
            .spacing(14)
            .into()
    }

    fn view_online_members_section(&self, compact_hint: bool) -> Element<'_, Message> {
        let mut mcol = column![
            row![
                text("在线成员").size(13).color(th::c().text_primary),
                container("").width(Length::Fill),
                text(format!("{}", self.online_users.len()))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::c().status_p2p),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(6);

        if compact_hint {
            mcol = mcol.push(
                text("右键成员可 @TA、改名、角色管理或封禁")
                    .size(10)
                    .color(th::c().text_muted),
            );
        }

        if self.online_users.is_empty() {
            mcol = mcol.push(
                container(text("暂无在线成员").size(12).color(th::c().text_muted)).padding([8, 0]),
            );
        } else {
            for u in &self.online_users {
                let key = ("__online__".to_string(), u.id.clone());
                let is_hovered = self.hovered_member_key.as_ref() == Some(&key)
                    || self
                        .member_ctx_menu
                        .as_ref()
                        .map(|st| st.channel_id.is_none() && st.user_id == u.id)
                        .unwrap_or(false);
                let speaking = self.is_member_speaking(&u.id);
                let voice_ch_info = self.voice_states.iter().find_map(|(cid, list)| {
                    list.iter()
                        .find(|m| m.user_id == u.id)
                        .map(|m| (cid.clone(), m.server_muted))
                });
                let (voice_ch_id, srv_muted) = voice_ch_info
                    .map(|(cid, sm)| (Some(cid), sm))
                    .unwrap_or((None, false));
                let ring_color = if srv_muted {
                    th::c().status_danger
                } else if speaking {
                    th::c().status_p2p
                } else {
                    iced::Color::TRANSPARENT
                };
                let role_tag = match u.role.as_str() {
                    "owner" => Some(("房主", th::c().status_relay, th::c().status_relay_soft)),
                    "admin" => Some(("管理", th::c().accent_sfu, th::c().accent_sfu_soft)),
                    "moderator" => Some(("版主", th::c().status_p2p, th::c().status_p2p_soft)),
                    _ => None,
                };
                let mut name_row = row![
                    dual_ring_avatar(
                        &u.display_name,
                        ring_color,
                        th::c().bg_sidebar,
                        if is_hovered {
                            th::c().bg_elevated
                        } else {
                            th::c().bg_surface
                        },
                    ),
                    column![
                        text(&u.display_name).size(12).color(if is_hovered {
                            th::c().text_primary
                        } else {
                            th::c().text_secondary
                        }),
                        text(format!("@{}", u.username))
                            .size(10)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                    ]
                    .spacing(1),
                    container("").width(Length::Fill),
                ]
                .spacing(8)
                .align_y(Alignment::Center);

                if let Some((lbl, fg, bg)) = role_tag {
                    name_row = name_row.push(pill(lbl, bg, fg));
                }

                mcol = mcol.push(
                    mouse_area(
                        container(name_row)
                            .width(Length::Fill)
                            .padding([5, 8])
                            .style(th::box_style(
                                if is_hovered {
                                    th::c().opacity_active
                                } else {
                                    iced::Color::TRANSPARENT
                                },
                                iced::Color::TRANSPARENT,
                                6.0,
                            )),
                    )
                    .interaction(mouse::Interaction::Pointer)
                    .on_enter(Message::MemberHoverEnter(key.0.clone(), key.1.clone()))
                    .on_exit(Message::MemberHoverExit(key.0, key.1))
                    .on_right_press(Message::OpenMemberCtxMenu {
                        channel_id: voice_ch_id,
                        user_id: u.id.clone(),
                        display_name: u.display_name.clone(),
                        server_muted: srv_muted,
                    }),
                );
            }
        }

        mcol.into()
    }

    fn view_trust_key_modal(&self) -> Element<'_, Message> {
        let Some(prompt) = &self.trust_key_prompt else {
            return container("").into();
        };

        let mut col = column![
            row![
                text("确认信任服务器自定义插件公钥")
                    .size(16)
                    .color(th::c().status_relay),
                container("").width(Length::Fill),
                button(text("×").size(15))
                    .padding([2, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::DenyTrustServerKey),
            ]
            .align_y(Alignment::Center),
            text(
                "当前连接的服务器下发了一个非官方 Ed25519 签名公钥。确认后，仅对该服务器生效并持久化到本地信任列表；若不信任该服务器管理员，请点击拒绝。",
            )
            .size(12)
            .color(th::c().text_secondary),
            container(
                column![
                    text(format!("服务器：{} ({})", prompt.server_name, prompt.server_url))
                        .size(11)
                        .color(th::c().text_primary),
                    text(format!("插件库：{}", prompt.registry_url))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                    text(format!("密钥指纹 (keyId)：\n{}", prompt.key_id))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().status_relay),
                    text(format!("Ed25519 公钥 (Base64)：\n{}", prompt.public_key))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::c().text_secondary),
                ]
                .spacing(6),
            )
            .padding(12)
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
        ]
        .spacing(12);

        if let Some(entry) = &prompt.pending_install {
            col = col.push(
                text(format!(
                    "确认后将继续安装：{} ({}) v{}",
                    entry.name, entry.id, entry.version
                ))
                .size(12)
                .color(th::c().accent_sfu),
            );
        }
        if let Some((_, rp)) = &prompt.pending_room_plugin {
            col = col.push(
                text(format!(
                    "确认后将继续验证房间插件：{} v{}",
                    rp.id, rp.version
                ))
                .size(12)
                .color(th::c().accent_sfu),
            );
        }

        col = col.push(
            row![
                container("").width(Length::Fill),
                button(text("拒绝").size(12))
                    .padding([7, 14])
                    .style(th::btn_danger)
                    .on_press(Message::DenyTrustServerKey),
                button(text("确认信任此公钥").size(12))
                    .padding([7, 16])
                    .style(th::btn_primary)
                    .on_press(Message::ConfirmTrustServerKey),
            ]
            .spacing(8),
        );

        let card = mouse_area(
            container(col)
                .width(520)
                .padding(22)
                .style(th::box_style(th::c().bg_sidebar, th::c().status_relay, 10.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.72))),
        )
        .on_press(Message::DenyTrustServerKey)
        .into()
    }

    fn view_sidebar_room_plugin_row<'a>(
        &'a self,
        channel_id: &'a str,
        rp: &'a RoomPlugin,
    ) -> Element<'a, Message> {
        let busy = self.room_plugin_busy_ids.contains(&rp.id);
        let active_meta = self.open_web_ext_meta.get(&rp.id).filter(|m| {
            m.launch_source == LaunchSource::RoomPlugin
                && m.channel_id.as_deref() == Some(channel_id)
        });
        let is_open_here = active_meta.is_some();
        let has_update = active_meta
            .and_then(|m| m.opened_decl.as_ref())
            .is_some_and(|opened| room_plugin_decl_changed(opened, rp));
        let is_trusted = self
            .current_server_origin_opt()
            .and_then(|orig| self.room_plugin_trust_store.get(&orig, &rp.id))
            .is_some();

        let status_badge: Element<'a, Message> = if busy {
            pill("验证中...", th::c().accent_sfu_soft, th::c().accent_sfu)
        } else if has_update {
            pill("有新版本", th::c().status_relay_soft, th::c().status_relay)
        } else if is_open_here {
            pill("运行中", th::c().status_p2p_soft, th::c().status_p2p)
        } else if is_trusted {
            pill_mono(format!("v{}", rp.version), th::c().status_p2p_soft, th::c().status_p2p)
        } else {
            pill_mono(
                format!("v{}", rp.version),
                th::c().bg_input,
                th::c().text_muted,
            )
        };

        let open_btn = button(
            row![
                text("🧩").size(11).color(th::c().accent_sfu),
                text(truncate_label(&rp.id, 16))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(if is_open_here {
                        th::c().text_primary
                    } else {
                        th::c().text_secondary
                    }),
                container("").width(Length::Fill),
                status_badge,
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding([4, 8])
        .width(Length::Fill)
        .style(th::btn_channel(is_open_here))
        .on_press_maybe(if busy {
            None
        } else {
            Some(Message::ClickRoomPlugin {
                channel_id: channel_id.to_string(),
                plugin: rp.clone(),
            })
        });

        let mut line = row![open_btn].spacing(3).align_y(Alignment::Center);
        if is_open_here && !busy {
            line = line.push(
                button(text("×").size(11))
                    .padding([3, 6])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseWebExtPlugin(rp.id.clone())),
            );
        }

        container(line)
            .width(Length::Fill)
            .padding(Padding {
                top: 1.0,
                right: 6.0,
                bottom: 1.0,
                left: 16.0,
            })
            .into()
    }

    fn view_dock_room_plugins_strip(&self) -> Element<'_, Message> {
        let target_ch_id = self
            .joined_voice_id
            .as_deref()
            .or(self.active_channel_id.as_deref());
        let Some(ch) = target_ch_id.and_then(|id| self.channels.iter().find(|c| c.id == id))
        else {
            return container("").height(0).into();
        };
        let rps = effective_room_plugins(ch);
        if rps.is_empty() {
            return container("").height(0).into();
        }

        let mut col = column![
            row![
                text("房间插件").size(10).color(th::c().text_muted),
                container("").width(Length::Fill),
                text(format!("{} 项", rps.len()))
                    .size(10)
                    .font(th::MONO_FONT)
                    .color(th::c().accent_sfu),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(4);

        for rp in rps {
            let busy = self.room_plugin_busy_ids.contains(&rp.id);
            let active_meta = self.open_web_ext_meta.get(&rp.id).filter(|m| {
                m.launch_source == LaunchSource::RoomPlugin
                    && m.channel_id.as_deref() == Some(ch.id.as_str())
            });
            let is_open_here = active_meta.is_some();
            let has_update = active_meta
                .and_then(|m| m.opened_decl.as_ref())
                .is_some_and(|opened| room_plugin_decl_changed(opened, rp));
            let label = if busy {
                format!("{} (验证中...)", truncate_label(&rp.id, 14))
            } else if has_update {
                format!("{} · 有新版本", truncate_label(&rp.id, 13))
            } else if is_open_here {
                format!("● {} v{}", truncate_label(&rp.id, 12), rp.version)
            } else {
                format!("🧩 {} v{}", truncate_label(&rp.id, 12), rp.version)
            };

            let mut item_row = row![
                button(
                    text(label)
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(if is_open_here {
                            th::c().status_p2p
                        } else {
                            th::c().text_secondary
                        }),
                )
                .padding([4, 7])
                .width(Length::Fill)
                .style(th::btn_secondary(is_open_here))
                .on_press_maybe(if busy {
                    None
                } else {
                    Some(Message::ClickRoomPlugin {
                        channel_id: ch.id.clone(),
                        plugin: rp.clone(),
                    })
                }),
            ]
            .spacing(4)
            .align_y(Alignment::Center);

            if is_open_here && !busy {
                item_row = item_row.push(
                    button(text("关闭").size(10))
                        .padding([4, 6])
                        .style(th::btn_danger)
                        .on_press(Message::CloseWebExtPlugin(rp.id.clone())),
                );
            }
            col = col.push(item_row);
        }

        container(col)
            .padding(6)
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 6.0))
            .into()
    }

    fn view_channel_room_plugins_bar<'a>(
        &'a self,
        ch: &'a Channel,
        rps: &'a [RoomPlugin],
    ) -> Element<'a, Message> {
        let mut bar_col = column![
            row![
                text("频道推荐房间插件（点击后按需下载并校验，绝不自动运行）")
                    .size(11)
                    .color(th::c().text_muted),
                container("").width(Length::Fill),
                pill_mono(
                    format!("web-extension · {} 项", rps.len()),
                    th::c().accent_sfu_soft,
                    th::c().accent_sfu,
                ),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(6);

        let mut chips = row![].spacing(8).align_y(Alignment::Center);
        for rp in rps {
            let busy = self.room_plugin_busy_ids.contains(&rp.id);
            let active_meta = self.open_web_ext_meta.get(&rp.id).filter(|m| {
                m.launch_source == LaunchSource::RoomPlugin
                    && m.channel_id.as_deref() == Some(ch.id.as_str())
            });
            let is_open_here = active_meta.is_some();
            let has_update = active_meta
                .and_then(|m| m.opened_decl.as_ref())
                .is_some_and(|opened| room_plugin_decl_changed(opened, rp));

            let mut chip_col = column![
                row![
                    text(format!("🧩 {}", rp.id))
                        .size(12)
                        .font(th::MONO_FONT)
                        .color(th::c().text_primary),
                    pill_mono(
                        format!("v{}", rp.version),
                        th::c().bg_input,
                        th::c().text_secondary,
                    ),
                    if has_update {
                        pill("有新版本", th::c().status_relay_soft, th::c().status_relay)
                    } else if is_open_here {
                        pill("已打开", th::c().status_p2p_soft, th::c().status_p2p)
                    } else if let Some(perms) = &rp.permissions {
                        pill(
                            format!("{} 项权限", perms.len()),
                            th::c().bg_input,
                            th::c().text_muted,
                        )
                    } else {
                        pill("沙箱插件", th::c().accent_sfu_soft, th::c().accent_sfu)
                    },
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            ]
            .spacing(3);

            if let Some(note) = &rp.note {
                if !note.trim().is_empty() {
                    chip_col = chip_col.push(
                        text(format!("管理员备注（未验证）：{}", truncate_label(note, 48)))
                            .size(10)
                            .color(th::c().text_muted),
                    );
                }
            }

            let mut chip_row = row![
                chip_col,
                button(
                    text(if busy {
                        "验证中..."
                    } else if has_update {
                        "打开新版"
                    } else if is_open_here {
                        "运行中"
                    } else {
                        "打开"
                    })
                    .size(11),
                )
                .padding([5, 10])
                .style(move |t, s| {
                    if is_open_here && !has_update {
                        th::btn_secondary(true)(t, s)
                    } else {
                        th::btn_primary(t, s)
                    }
                })
                .on_press_maybe(if busy {
                    None
                } else {
                    Some(Message::ClickRoomPlugin {
                        channel_id: ch.id.clone(),
                        plugin: rp.clone(),
                    })
                }),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if is_open_here && !busy {
                chip_row = chip_row.push(
                    button(text("关闭").size(11))
                        .padding([5, 8])
                        .style(th::btn_danger)
                        .on_press(Message::CloseWebExtPlugin(rp.id.clone())),
                );
            }

            chips = chips.push(
                container(chip_row)
                    .padding([6, 10])
                    .style(th::box_style(th::c().bg_sidebar, th::c().border_subtle, 8.0)),
            );
        }

        bar_col = bar_col.push(
            scrollable(chips)
                .direction(scrollable::Direction::Horizontal(th::thin_h_scrollbar()))
                .style(th::dark_scrollable),
        );

        container(
            container(bar_col)
                .padding([8, 12])
                .width(Length::Fill)
                .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0)),
        )
        .padding(Padding {
            top: 8.0,
            right: 18.0,
            bottom: 0.0,
            left: 18.0,
        })
        .width(Length::Fill)
        .into()
    }

    fn view_plugin_trust_modal(&self) -> Element<'_, Message> {
        let Some(modal) = &self.plugin_trust_modal else {
            return container("").into();
        };

        let is_reprompt = modal.previous_record.is_some();
        let added_perms: HashSet<&str> = modal
            .reasons
            .iter()
            .filter_map(|r| match r {
                RepromptReason::PermissionUpgrade { added_permissions } => Some(added_permissions),
                _ => None,
            })
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();

        let title_str = if is_reprompt {
            "插件权限或签名已变更 — 请重新确认授权"
        } else if modal.channel_id.is_some() {
            "首次打开房间插件 — 信任与权限确认"
        } else {
            "首次打开自定义界面插件 — 信任与权限确认"
        };

        let header = row![
            text(title_str).size(16).color(if is_reprompt {
                th::c().status_relay
            } else {
                th::c().text_primary
            }),
            container("").width(Length::Fill),
            button(text("×").size(15))
                .padding([2, 8])
                .style(th::btn_secondary(false))
                .on_press(Message::DenyPluginTrust),
        ]
        .align_y(Alignment::Center);

        let mut content = column![].spacing(10);

        // Re-prompt diff banner (spec §9.1 & §9.4)
        if is_reprompt {
            let mut diff_col = column![
                text("⚠ 检测到与上次批准记录存在安全差异，必须重新确认：")
                    .size(12)
                    .color(th::c().status_relay),
            ]
            .spacing(4);
            for reason in &modal.reasons {
                match reason {
                    RepromptReason::FirstOpen => {}
                    RepromptReason::PermissionUpgrade { added_permissions } => {
                        diff_col = diff_col.push(
                            text(format!(
                                "• 权限升级（新增）：{}",
                                added_permissions.join(", ")
                            ))
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().status_danger),
                        );
                    }
                    RepromptReason::SignerKeyChanged {
                        previous_key_id,
                        current_key_id,
                    } => {
                        diff_col = diff_col.push(
                            text(format!(
                                "• 签名公钥变更：{} → {}",
                                previous_key_id.as_deref().unwrap_or("无"),
                                current_key_id.as_deref().unwrap_or("无")
                            ))
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().status_danger),
                        );
                    }
                    RepromptReason::SignatureDowngraded { previous, current } => {
                        diff_col = diff_col.push(
                            text(format!(
                                "• 签名校验等级降级：{} → {}",
                                previous.as_str(),
                                current.as_str()
                            ))
                            .size(11)
                            .color(th::c().status_danger),
                        );
                    }
                    RepromptReason::PackageSourceChanged { previous, current } => {
                        diff_col = diff_col.push(
                            text(format!("• 插件分发来源变化：\n  旧：{previous}\n  新：{current}"))
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::c().status_relay),
                        );
                    }
                }
            }
            content = content.push(
                container(diff_col)
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 8.0)),
            );
        }

        // Source block (spec §9.1: server name + full monospace host, channel name/id, package source)
        let host_mono = display_server_host(&modal.server_origin);
        let mut src_col = column![
            row![
                text("来源服务器：").size(11).color(th::c().text_muted),
                text(&modal.server_name).size(12).color(th::c().text_primary),
                pill_mono(&host_mono, th::c().bg_surface, th::c().accent_sfu),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(5);

        if modal.server_origin != LOCAL_SERVER_ORIGIN {
            src_col = src_col.push(
                text(format!("服务端源：{}", modal.server_origin))
                    .size(10)
                    .font(th::MONO_FONT)
                    .color(th::c().text_muted),
            );
        }
        if let (Some(ch_name), Some(ch_id)) = (&modal.channel_name, &modal.channel_id) {
            src_col = src_col.push(
                row![
                    text("声明频道：").size(11).color(th::c().text_muted),
                    text(ch_name).size(12).color(th::c().text_primary),
                    text(format!("({ch_id})"))
                        .size(10)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        }
        src_col = src_col.push(
            row![
                text("包来源：").size(11).color(th::c().text_muted),
                pill(
                    modal.package_source.display_label(),
                    th::c().accent_sfu_soft,
                    th::c().accent_sfu,
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        );
        src_col = src_col.push(
            text(modal.package_source.display_detail())
                .size(10)
                .font(th::MONO_FONT)
                .color(th::c().text_muted),
        );

        content = content.push(
            container(src_col)
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
        );

        // Signed manifest metadata block (spec §9.1: always from signed manifest.json!)
        let mut meta_col = column![
            row![
                text(&modal.manifest.name)
                    .size(14)
                    .color(th::c().text_primary),
                pill_mono(
                    format!("v{}", modal.manifest.version),
                    th::c().bg_surface,
                    th::c().text_secondary,
                ),
                pill(
                    "自定义界面插件（沙箱 WebView）",
                    th::c().accent_sfu_soft,
                    th::c().accent_sfu,
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            text(format!("插件 ID（已签名清单）：{}", modal.manifest.id))
                .size(11)
                .font(th::MONO_FONT)
                .color(th::c().text_secondary),
        ]
        .spacing(4);

        if let Some(author) = &modal.manifest.author {
            let author_line = match &author.url {
                Some(u) => format!("作者：{} ({u})", author.name),
                None => format!("作者：{}", author.name),
            };
            meta_col = meta_col.push(text(author_line).size(11).color(th::c().text_muted));
        }
        if let Some(hp) = &modal.manifest.homepage {
            meta_col = meta_col.push(
                text(format!("主页：{hp}"))
                    .size(10)
                    .font(th::MONO_FONT)
                    .color(th::c().text_muted),
            );
        }
        if !modal.manifest.description.trim().is_empty() {
            meta_col = meta_col.push(
                text(&modal.manifest.description)
                    .size(11)
                    .color(th::c().text_secondary),
            );
        }

        content = content.push(
            container(meta_col)
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0)),
        );

        // Signature status & signer block (spec §9.1)
        let (sig_badge, sig_warn, sig_border) = match modal.signature_status {
            SignatureStatus::Verified => (
                pill("✓ 已验证签名", th::c().status_p2p_soft, th::c().status_p2p),
                None,
                th::c().border_subtle,
            ),
            SignatureStatus::Untrusted => (
                pill("⚠ 未验证签名", th::c().status_danger_soft, th::c().status_danger),
                Some("未验证 / 未签名，可能被篡改（仅开发者模式可达）"),
                th::c().status_danger,
            ),
            SignatureStatus::Unsigned => (
                pill("⚠ 未签名插件", th::c().status_danger_soft, th::c().status_danger),
                Some("未验证 / 未签名，可能被篡改（仅开发者模式可达）"),
                th::c().status_danger,
            ),
        };
        let (signer_short, signer_label) =
            format_signer_display(modal.key_id.as_deref(), modal.signature_status);
        let mut sig_col = column![
            row![
                text("签名校验状态：").size(11).color(th::c().text_muted),
                sig_badge,
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            row![
                text("签名者：").size(11).color(th::c().text_muted),
                text(signer_short)
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::c().text_primary),
                pill(signer_label, th::c().bg_surface, th::c().text_secondary),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(5);

        if let Some(full_kid) = &modal.key_id {
            sig_col = sig_col.push(
                text(format!("完整指纹：{full_kid}"))
                    .size(10)
                    .font(th::MONO_FONT)
                    .color(th::c().text_muted),
            );
        }
        if let Some(warn) = sig_warn {
            sig_col = sig_col.push(text(warn).size(11).color(th::c().status_danger));
        }

        content = content.push(
            container(sig_col)
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().bg_input, sig_border, 8.0)),
        );

        // Requested permissions block (spec §9.1 risk-labelled table)
        let mut perm_col = column![
            text(format!(
                "请求的权限列表（共 {} 项，授权后按全有或全无生效）：",
                modal.manifest.permissions.len()
            ))
            .size(12)
            .color(th::c().text_primary),
        ]
        .spacing(6);

        if modal.manifest.permissions.is_empty() {
            perm_col = perm_col.push(text("不请求任何权限").size(12).color(th::c().status_p2p));
        } else {
            for perm in &modal.manifest.permissions {
                let info = permission_info(perm);
                let (r_bg, r_fg) = match info.risk {
                    PermissionRisk::High => (th::c().status_danger_soft, th::c().status_danger),
                    PermissionRisk::Medium => (th::c().status_relay_soft, th::c().status_relay),
                    PermissionRisk::Low => (th::c().accent_sfu_soft, th::c().accent_sfu),
                };
                let is_added = added_perms.contains(perm.as_str());
                let mut p_header = row![
                    pill_mono(perm, th::c().bg_surface, th::c().text_primary),
                    pill(info.risk.label_zh(), r_bg, r_fg),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if is_added {
                    p_header = p_header.push(pill(
                        "新增权限",
                        th::c().status_danger_soft,
                        th::c().status_danger,
                    ));
                }
                perm_col = perm_col.push(
                    container(
                        column![
                            p_header,
                            text(info.description_zh)
                                .size(11)
                                .color(th::c().text_secondary),
                        ]
                        .spacing(3),
                    )
                    .padding([6, 8])
                    .width(Length::Fill)
                    .style(th::box_style(
                        th::c().bg_recessed,
                        if is_added {
                            th::c().status_danger
                        } else {
                            th::c().border_subtle
                        },
                        6.0,
                    )),
                );
            }
        }

        content = content.push(
            container(perm_col)
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0)),
        );

        // Untrusted admin note block (spec §9.1)
        if let Some(note) = &modal.admin_note {
            content = content.push(
                container(
                    column![
                        text("管理员备注（来自服务器管理员，未经验证）")
                            .size(11)
                            .color(th::c().status_relay),
                        text(note).size(12).color(th::c().text_secondary),
                    ]
                    .spacing(4),
                )
                .padding(10)
                .width(Length::Fill)
                .style(th::box_style(th::c().status_relay_soft, th::c().border_subtle, 8.0)),
            );
        }

        // Scrollable body + fixed action footer with default focus clearly on Deny (spec §9.2)
        let deny_btn = container(
            button(text("拒绝（默认 / Esc）").size(12))
                .padding([8, 16])
                .style(th::btn_danger)
                .on_press(Message::DenyPluginTrust),
        )
        .padding(2)
        .style(th::box_style(
            iced::Color::TRANSPARENT,
            th::c().status_danger,
            7.0,
        ));

        let allow_btn = button(
            text(if modal.finalizing {
                "正在安全解包..."
            } else {
                "允许并打开"
            })
            .size(12),
        )
        .padding([9, 18])
        .style(th::btn_primary)
        .on_press_maybe(if modal.finalizing {
            None
        } else {
            Some(Message::ApprovePluginTrust)
        });

        let footer = column![
            text("提示：按 Esc 或 Enter 将直接拒绝，拒绝后不会安装或执行任何插件代码。")
                .size(10)
                .color(th::c().text_muted),
            row![container("").width(Length::Fill), deny_btn, allow_btn]
                .spacing(10)
                .align_y(Alignment::Center),
        ]
        .spacing(8);

        let outer = column![
            header,
            container("")
                .width(Length::Fill)
                .height(1)
                .style(th::panel(th::c().line_divider)),
            scrollable(content)
                .direction(scrollable::Direction::Vertical(th::thin_scrollbar()))
                .style(th::dark_scrollable)
                .width(Length::Fill)
                .height(Length::Fill),
            container("")
                .width(Length::Fill)
                .height(1)
                .style(th::panel(th::c().line_divider)),
            footer,
        ]
        .spacing(12);

        let card_border = if modal.signature_status.is_dev_warning() {
            th::c().status_danger
        } else if is_reprompt {
            th::c().status_relay
        } else {
            th::c().border_strong
        };

        let card = mouse_area(
            container(outer)
                .width(580)
                .max_height(680)
                .padding(20)
                .style(th::box_style(th::c().bg_sidebar, card_border, 12.0)),
        )
        .on_press(Message::Noop);

        mouse_area(
            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(24)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(th::panel(iced::Color::from_rgba(0.0, 0.0, 0.0, 0.74))),
        )
        .on_press(Message::DenyPluginTrust)
        .into()
    }

    fn view_settings_plugins(&self) -> Element<'_, Message> {
        let caps = self.plugin_host.active_capabilities();
        let mut cap_pills = row![text("当前激活能力：").size(11).color(th::c().text_muted)].spacing(6);
        if caps.is_empty() {
            cap_pills = cap_pills.push(text("无").size(11).color(th::c().text_muted));
        } else {
            for c in caps {
                cap_pills = cap_pills.push(pill_mono(c, th::c().status_p2p_soft, th::c().status_p2p));
            }
        }

        // Source badge: `官方插件库` vs `服务器自定义插件库 (<host>)`
        let (source_pill, registry_url_line) = match &self.plugin_registry_resolved {
            Ok(resolved) => {
                let (bg, fg) = match resolved.kind {
                    RegistrySourceKind::Official => (th::c().status_p2p_soft, th::c().status_p2p),
                    RegistrySourceKind::Custom { .. } => (th::c().status_relay_soft, th::c().status_relay),
                };
                (
                    pill(resolved.source_badge(), bg, fg),
                    resolved.url.clone(),
                )
            }
            Err(err) => (
                pill("插件库 URL 无效", th::c().status_danger_soft, th::c().status_danger),
                err.to_string(),
            ),
        };

        let mut source_row = row![
            text("插件库来源：").size(11).color(th::c().text_muted),
            source_pill,
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if self.plugin_registry_loading {
            source_row = source_row.push(pill("正在拉取索引...", th::c().accent_sfu_soft, th::c().accent_sfu));
        } else if self.plugin_registry_stale {
            source_row = source_row.push(pill(
                "离线缓存 · 可能过期",
                th::c().status_relay_soft,
                th::c().status_relay,
            ));
        }

        let dev_toggle_row = row![
            checkbox(self.plugin_developer_mode)
                .label("开发者模式（允许未签名 / 未受信签名插件）")
                .text_size(12)
                .on_toggle(Message::TogglePluginDeveloperMode),
            container("").width(Length::Fill),
            if self.plugin_developer_mode {
                pill("⚠ 开发者模式已开启", th::c().status_danger_soft, th::c().status_danger)
            } else {
                pill("严格验签模式", th::c().status_p2p_soft, th::c().status_p2p)
            },
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut header_col = column![
            row![
                column![
                    text("插件管理（Plugin V2 + V1 兼容宿主）")
                        .size(15)
                        .color(th::c().text_primary),
                    text("支持官方/服务器自定义插件库拉取、.rhplugin 安全解包与 Ed25519 严格验签。")
                        .size(12)
                        .color(th::c().text_muted),
                ]
                .spacing(3),
                container("").width(Length::Fill),
                button(
                    text(if self.plugin_local_installing {
                        "安装中..."
                    } else {
                        "安装本地 .rhplugin"
                    })
                    .size(12),
                )
                .padding([6, 12])
                .style(th::btn_secondary(false))
                .on_press_maybe(if self.plugin_local_installing {
                    None
                } else {
                    Some(Message::PickLocalRhplugin)
                }),
                button(text("刷新插件库").size(12))
                    .padding([6, 12])
                    .style(th::btn_primary)
                    .on_press(Message::RefreshPluginRegistry),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            source_row,
            text(format!("索引地址：{registry_url_line}"))
                .size(11)
                .font(th::MONO_FONT)
                .color(th::c().text_muted),
            dev_toggle_row,
            cap_pills,
        ]
        .spacing(8);

        if self.plugin_developer_mode {
            header_col = header_col.push(
                container(
                    text("⚠ 开发者模式已启用：可安装并加载未签名或未受信公钥签名的本地插件；但篡改文件、无效签名、路径穿越及已吊销公钥仍会被强制拒绝。")
                        .size(11)
                        .color(th::c().status_relay),
                )
                .padding(8)
                .width(Length::Fill)
                .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 6.0)),
            );
        }

        if let Some((is_err, msg)) = &self.plugin_v2_notice {
            let (bg, fg) = if *is_err {
                (th::c().status_danger_soft, th::c().status_danger)
            } else {
                (th::c().status_p2p_soft, th::c().status_p2p)
            };
            header_col = header_col.push(
                container(text(msg.as_str()).size(11).color(fg))
                    .padding(8)
                    .width(Length::Fill)
                    .style(th::box_style(bg, fg, 6.0)),
            );
        }

        let header_card = container(header_col)
            .padding(16)
            .width(Length::Fill)
            .style(th::card_style(th::c().border_subtle));

        let mut list_col = column![header_card].spacing(12);

        // Server-advertised non-official keys pending first-use confirmation
        let index_revoked = self
            .plugin_registry_index
            .as_ref()
            .map(|i| i.revoked_key_ids())
            .unwrap_or_default();
        let current_srv_url = SavedServer::normalized_url(&self.server_url);
        let server_keys = self
            .server_info
            .as_ref()
            .map(|s| s.plugin_trusted_keys.as_slice())
            .unwrap_or(&[]);
        let pending_keys = if self.server_info.is_some() && !current_srv_url.is_empty() {
            self.plugin_trust_store
                .pending_server_keys(&current_srv_url, server_keys, &index_revoked)
        } else {
            Vec::new()
        };

        if !pending_keys.is_empty() {
            let mut pk_col = column![
                text(format!(
                    "当前服务器下发了 {} 个待确认的自定义签名公钥（首次使用前需手动确认）：",
                    pending_keys.len()
                ))
                .size(12)
                .color(th::c().status_relay),
            ]
            .spacing(8);
            for pk in pending_keys {
                let short_id = if pk.key_id.len() > 30 {
                    format!("{}…{}", &pk.key_id[..19], &pk.key_id[pk.key_id.len() - 8..])
                } else {
                    pk.key_id.clone()
                };
                pk_col = pk_col.push(
                    row![
                        text(short_id)
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_primary),
                        container("").width(Length::Fill),
                        button(text("查看并确认信任").size(11))
                            .padding([4, 10])
                            .style(th::btn_primary)
                            .on_press(Message::OpenTrustServerKeyPrompt(pk)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
            }
            list_col = list_col.push(
                container(pk_col)
                    .padding(14)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 8.0)),
            );
        }

        // Confirmed custom server keys for the current server
        let confirmed_for_srv: Vec<_> = self
            .plugin_trust_store
            .confirmed_server_keys
            .iter()
            .filter(|k| SavedServer::normalized_url(&k.server_url) == current_srv_url)
            .collect();
        if !confirmed_for_srv.is_empty() {
            let mut ck_col = column![
                text("当前服务器已信任的自定义签名公钥")
                    .size(12)
                    .color(th::c().text_secondary),
            ]
            .spacing(6);
            for ck in confirmed_for_srv {
                let short_id = if ck.key_id.len() > 30 {
                    format!("{}…{}", &ck.key_id[..19], &ck.key_id[ck.key_id.len() - 8..])
                } else {
                    ck.key_id.clone()
                };
                ck_col = ck_col.push(
                    row![
                        text(short_id)
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_primary),
                        text(format!("确认于 {}", ck.confirmed_at))
                            .size(10)
                            .color(th::c().text_muted),
                        container("").width(Length::Fill),
                        button(text("取消信任").size(11))
                            .padding([3, 8])
                            .style(th::btn_secondary(false))
                            .on_press(Message::UnconfirmServerKey(
                                ck.server_url.clone(),
                                ck.key_id.clone(),
                            )),
                        button(text("吊销").size(11))
                            .padding([3, 8])
                            .style(th::btn_danger)
                            .on_press(Message::RevokePluginKey(ck.key_id.clone())),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                );
            }
            list_col = list_col.push(
                container(ck_col)
                    .padding(12)
                    .width(Length::Fill)
                    .style(th::card_style(th::c().border_subtle)),
            );
        }

        // Section 0: Authorized roomPlugins & WebExtension trust records (desktop#8, spec §9.3)
        {
            let mut auth_header = row![
                text("已授权房间插件（WebExtension 信任记录）")
                    .size(13)
                    .color(th::c().text_primary),
                container("").width(Length::Fill),
                text(format!("{} 条", self.room_plugin_trust_store.records.len()))
                    .size(11)
                    .color(th::c().text_muted),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if let Some(cur_origin) = self.current_server_origin_opt() {
                let cur_count = self
                    .room_plugin_trust_store
                    .records_for_server(&cur_origin)
                    .len();
                if cur_count > 0 {
                    auth_header = auth_header.push(
                        button(text(format!("撤销当前服务器全部 ({cur_count})")).size(11))
                            .padding([4, 10])
                            .style(th::btn_danger)
                            .on_press(Message::RevokeAllRoomPluginsForServer(cur_origin)),
                    );
                }
            }

            let mut auth_section = column![auth_header].spacing(10);
            if self.room_plugin_trust_store.records.is_empty() {
                auth_section = auth_section.push(
                    text("尚未授权任何房间插件或沙箱 WebExtension。首次点击频道内房间插件时将弹出权限确认框。")
                        .size(12)
                        .color(th::c().text_muted),
                );
            } else {
                for rec in &self.room_plugin_trust_store.records {
                    let is_open = self
                        .open_web_ext_meta
                        .get(&rec.plugin_id)
                        .is_some_and(|m| m.server_origin == rec.server_origin);
                    let (sig_lbl, sig_bg, sig_fg) = match rec.signature_status {
                        SignatureStatus::Verified => {
                            ("已验签", th::c().status_p2p_soft, th::c().status_p2p)
                        }
                        SignatureStatus::Untrusted => (
                            "⚠ 未受信签名",
                            th::c().status_danger_soft,
                            th::c().status_danger,
                        ),
                        SignatureStatus::Unsigned => (
                            "⚠ 未签名",
                            th::c().status_danger_soft,
                            th::c().status_danger,
                        ),
                    };
                    let origin_label = if rec.server_origin == LOCAL_SERVER_ORIGIN {
                        "本地已安装 (local)".to_string()
                    } else {
                        rec.server_origin.clone()
                    };
                    let display_name = if rec.plugin_name.is_empty() {
                        rec.plugin_id.as_str()
                    } else {
                        rec.plugin_name.as_str()
                    };

                    let mut badges = row![
                        pill(sig_lbl, sig_bg, sig_fg),
                        pill(
                            if rec.package_source_label.is_empty() {
                                rec.package_source.as_str()
                            } else {
                                rec.package_source_label.as_str()
                            },
                            th::c().accent_sfu_soft,
                            th::c().accent_sfu,
                        ),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center);
                    if is_open {
                        badges = badges.push(pill("运行中", th::c().status_p2p_soft, th::c().status_p2p));
                    }
                    if let Some(kid) = &rec.key_id {
                        let (short_kid, _) =
                            format_signer_display(Some(kid.as_str()), rec.signature_status);
                        badges = badges.push(pill_mono(short_kid, th::c().bg_input, th::c().text_muted));
                    }

                    let mut rec_col = column![
                        row![
                            column![
                                row![
                                    text(display_name).size(13).color(th::c().text_primary),
                                    text(format!("v{}", rec.version))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(6)
                                .align_y(Alignment::Center),
                                text(format!("{}  ·  {}", rec.plugin_id, origin_label))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_muted),
                            ]
                            .spacing(2),
                            container("").width(Length::Fill),
                            button(text("撤销授权").size(11))
                                .padding([5, 10])
                                .style(th::btn_danger)
                                .on_press(Message::RevokeRoomPluginTrust {
                                    server_origin: rec.server_origin.clone(),
                                    plugin_id: rec.plugin_id.clone(),
                                }),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        badges,
                    ]
                    .spacing(6);

                    if rec.granted_permissions.is_empty() {
                        rec_col = rec_col.push(
                            text("已授权限：无权限")
                                .size(11)
                                .color(th::c().text_muted),
                        );
                    } else {
                        let mut p_row =
                            row![text("已授权限：").size(11).color(th::c().text_muted)].spacing(5);
                        for p in &rec.granted_permissions {
                            p_row = p_row.push(pill_mono(p, th::c().bg_input, th::c().text_secondary));
                        }
                        rec_col = rec_col.push(p_row);
                    }
                    let ch_summary = if rec.channel_ids_seen.is_empty() {
                        String::new()
                    } else {
                        format!("  ·  已用于 {} 个频道", rec.channel_ids_seen.len())
                    };
                    rec_col = rec_col.push(
                        text(format!("批准时间：{}{}  ·  来源：{}", rec.approved_at, ch_summary, rec.package_source))
                            .size(10)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                    );

                    auth_section = auth_section.push(
                        container(rec_col)
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(
                                th::c().bg_recessed,
                                if rec.signature_status.is_dev_warning() {
                                    th::c().status_danger
                                } else {
                                    th::c().border_subtle
                                },
                                8.0,
                            )),
                    );
                }
            }

            list_col = list_col.push(
                container(auth_section)
                    .padding(16)
                    .width(Length::Fill)
                    .style(th::card_style(th::c().border_subtle)),
            );
        }

        // Compute compatible registry candidates (used for both Update buttons and Available list)
        let host_version = env!("CARGO_PKG_VERSION");
        let target_key = current_platform_key();
        let candidates: Vec<&RegistryPluginEntry> = self
            .plugin_registry_index
            .as_ref()
            .map(|idx| idx.best_candidates("desktop", host_version, target_key))
            .unwrap_or_default();

        // Section 1: Installed V2 `.rhplugin` packages
        let mut installed_section = column![
            row![
                text("已安装插件包（.rhplugin）")
                    .size(13)
                    .color(th::c().text_primary),
                container("").width(Length::Fill),
                text(format!("{} 个", self.installed_v2_plugins.len()))
                    .size(11)
                    .color(th::c().text_muted),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(10);

        if self.installed_v2_plugins.is_empty() {
            installed_section = installed_section.push(
                text("尚未安装任何 .rhplugin 插件包，可从下方插件库或本地文件安装。")
                    .size(12)
                    .color(th::c().text_muted),
            );
        } else {
            for rec in &self.installed_v2_plugins {
                let busy = self.plugin_busy_ids.contains(&rec.id);
                let kind_label = match rec.kind {
                    PluginKind::Wasm => "WASM",
                    PluginKind::WebExtension => "WebExtension",
                    PluginKind::Sidecar => "Sidecar",
                };
                let live_snap = if rec.kind == PluginKind::Wasm {
                    self.plugin_snapshots.iter().find(|s| s.id == rec.id)
                } else {
                    None
                };
                let effective_sig_status = live_snap
                    .and_then(|s| s.signature_status)
                    .unwrap_or(rec.signature_status);
                let (sig_label, sig_bg, sig_fg) = match effective_sig_status {
                    SignatureStatus::Verified => ("已验签", th::c().status_p2p_soft, th::c().status_p2p),
                    SignatureStatus::Untrusted if self.plugin_developer_mode => (
                        "⚠ 未受信签名 · 开发者模式",
                        th::c().status_relay_soft,
                        th::c().status_relay,
                    ),
                    SignatureStatus::Untrusted => (
                        "⛔ 未受信签名 · 已拦截（需开发者模式）",
                        th::c().status_danger_soft,
                        th::c().status_danger,
                    ),
                    SignatureStatus::Unsigned if self.plugin_developer_mode => (
                        "⚠ 未签名插件 · 开发者模式风险",
                        th::c().status_danger_soft,
                        th::c().status_danger,
                    ),
                    SignatureStatus::Unsigned => (
                        "⛔ 未签名 · 已拦截（需开发者模式）",
                        th::c().status_danger_soft,
                        th::c().status_danger,
                    ),
                };

                let update_candidate = candidates.iter().copied().find(|c| {
                    c.id == rec.id
                        && matches!(
                            (SemVer::parse(&c.version), SemVer::parse(&rec.version)),
                            (Some(cv), Some(iv)) if cv > iv
                        )
                });

                let is_enabled = live_snap
                    .map(|s| s.enabled)
                    .unwrap_or_else(|| !self.disabled_plugins.contains(&rec.id));

                let mut actions = row![].spacing(6).align_y(Alignment::Center);
                if rec.kind == PluginKind::Wasm
                    && rec.platforms.contains(&PluginPlatform::Desktop)
                {
                    actions = actions.push(
                        button(text(if is_enabled { "停用" } else { "启用" }).size(11))
                            .padding([5, 10])
                            .style(if is_enabled {
                                th::btn_danger
                            } else {
                                th::btn_primary
                            })
                            .on_press_maybe(if busy {
                                None
                            } else {
                                Some(Message::TogglePluginEnabled(rec.id.clone(), !is_enabled))
                            }),
                    );
                    actions = actions.push(
                        button(text("重载").size(11))
                            .padding([5, 10])
                            .style(th::btn_secondary(false))
                            .on_press_maybe(if busy || !is_enabled {
                                None
                            } else {
                                Some(Message::ReloadPlugin(rec.id.clone()))
                            }),
                    );
                }
                if rec.kind == PluginKind::WebExtension {
                    let is_win_open = self.open_web_ext_ids.contains(&rec.id);
                    actions = actions.push(
                        button(
                            text(if busy {
                                "校验中..."
                            } else if is_win_open {
                                "关闭窗口"
                            } else {
                                "打开窗口"
                            })
                            .size(11),
                        )
                        .padding([5, 10])
                        .style(move |t, s| {
                            if is_win_open {
                                th::btn_secondary(true)(t, s)
                            } else {
                                th::btn_primary(t, s)
                            }
                        })
                        .on_press_maybe(if busy {
                            None
                        } else if is_win_open {
                            Some(Message::CloseWebExtPlugin(rec.id.clone()))
                        } else {
                            Some(Message::OpenWebExtPlugin(rec.id.clone()))
                        }),
                    );
                }
                if let Some(upd) = update_candidate {
                    actions = actions.push(
                        button(
                            text(if busy {
                                "处理中...".to_string()
                            } else {
                                format!("更新至 v{}", upd.version)
                            })
                            .size(11),
                        )
                        .padding([5, 10])
                        .style(th::btn_primary)
                        .on_press_maybe(if busy {
                            None
                        } else {
                            Some(Message::InstallRegistryPlugin(upd.clone()))
                        }),
                    );
                }
                actions = actions.push(
                    button(text("复验").size(11))
                        .padding([5, 10])
                        .style(th::btn_secondary(false))
                        .on_press_maybe(if busy {
                            None
                        } else {
                            Some(Message::VerifyInstalledV2Plugin(rec.id.clone()))
                        }),
                );
                actions = actions.push(
                    button(text("卸载").size(11))
                        .padding([5, 10])
                        .style(th::btn_danger)
                        .on_press_maybe(if busy {
                            None
                        } else {
                            Some(Message::UninstallV2Plugin(rec.id.clone()))
                        }),
                );

                let mut badges = row![
                    pill(kind_label, th::c().accent_sfu_soft, th::c().accent_sfu),
                    pill(sig_label, sig_bg, sig_fg),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if let Some(snap) = live_snap {
                    let (st_label, st_bg, st_fg) = match &snap.state {
                        PluginRuntimeState::Running => {
                            ("运行中", th::c().status_p2p_soft, th::c().status_p2p)
                        }
                        PluginRuntimeState::Starting => {
                            ("启动中", th::c().accent_sfu_soft, th::c().accent_sfu)
                        }
                        PluginRuntimeState::Stopped => {
                            ("已停止", th::c().bg_elevated, th::c().text_muted)
                        }
                        PluginRuntimeState::Disabled => {
                            ("已停用", th::c().bg_elevated, th::c().text_muted)
                        }
                        PluginRuntimeState::Crashed(_) => {
                            ("已崩溃", th::c().status_danger_soft, th::c().status_danger)
                        }
                        PluginRuntimeState::BuiltinActive => {
                            ("内置兜底", th::c().status_relay_soft, th::c().status_relay)
                        }
                    };
                    badges = badges.push(pill(st_label, st_bg, st_fg));
                }
                if let Some(kid) = &rec.key_id {
                    let short = if kid.len() > 22 {
                        format!("{}…", &kid[..22])
                    } else {
                        kid.clone()
                    };
                    badges = badges.push(pill_mono(short, th::c().bg_input, th::c().text_muted));
                }

                let mut card_col = column![
                    row![
                        column![
                            row![
                                text(&rec.name).size(13).color(th::c().text_primary),
                                text(format!("v{}", rec.version))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_muted),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                            text(&rec.id)
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::c().text_muted),
                        ]
                        .spacing(2),
                        container("").width(Length::Fill),
                        actions,
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    badges,
                ]
                .spacing(6);

                if !rec.description.is_empty() {
                    card_col = card_col.push(
                        text(&rec.description)
                            .size(11)
                            .color(th::c().text_secondary),
                    );
                }
                if !rec.permissions.is_empty() {
                    let mut p_row = row![text("权限：").size(11).color(th::c().text_muted)].spacing(5);
                    for p in &rec.permissions {
                        p_row = p_row.push(pill_mono(p, th::c().bg_input, th::c().text_secondary));
                    }
                    card_col = card_col.push(p_row);
                }
                card_col = card_col.push(
                    text(format!("目录：{}", rec.package_dir.display()))
                        .size(10)
                        .font(th::MONO_FONT)
                        .color(th::c().text_muted),
                );

                if let Some(snap) = live_snap {
                    if let Some(err) = &snap.error {
                        card_col = card_col.push(
                            container(text(format!("运行错误：{err}")).size(11).color(th::c().status_danger))
                                .padding(8)
                                .width(Length::Fill)
                                .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
                        );
                    } else if let PluginRuntimeState::Crashed(err) = &snap.state {
                        card_col = card_col.push(
                            container(text(format!("崩溃原因：{err}")).size(11).color(th::c().status_danger))
                                .padding(8)
                                .width(Length::Fill)
                                .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
                        );
                    }
                    if snap.state == PluginRuntimeState::Running {
                        if let Some(nodes) = snap.ui_specs.get(&PluginSlot::SettingsPluginPanel) {
                            if !nodes.is_empty() {
                                card_col = card_col.push(self.render_plugin_nodes(
                                    &snap.id,
                                    PluginSlot::SettingsPluginPanel,
                                    nodes,
                                    false,
                                ));
                            }
                        }
                    }
                }

                let border = if effective_sig_status.is_dev_warning() {
                    th::c().status_danger
                } else {
                    th::c().border_subtle
                };
                installed_section = installed_section.push(
                    container(card_col)
                        .padding(12)
                        .width(Length::Fill)
                        .style(th::box_style(th::c().bg_recessed, border, 8.0)),
                );
            }
        }

        list_col = list_col.push(
            container(installed_section)
                .padding(16)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Section 2: Available Registry Plugins
        let mut reg_section = column![
            row![
                text(
                    self.plugin_registry_index
                        .as_ref()
                        .map(|i| format!("插件库可用插件 · {}", i.registry_name))
                        .unwrap_or_else(|| "插件库可用插件".to_string())
                )
                .size(13)
                .color(th::c().text_primary),
                container("").width(Length::Fill),
                text(
                    self.plugin_registry_index
                        .as_ref()
                        .map(|i| format!("更新于 {}", i.updated_at))
                        .unwrap_or_default()
                )
                .size(11)
                .font(th::MONO_FONT)
                .color(th::c().text_muted),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(10);

        if let Some(err) = &self.plugin_registry_error {
            reg_section = reg_section.push(
                container(text(format!("拉取插件库失败：{err}")).size(11).color(th::c().status_danger))
                    .padding(8)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
            );
        } else if let Some(reason) = &self.plugin_registry_stale_reason {
            if self.plugin_registry_stale {
                reg_section = reg_section.push(
                    container(
                        text(format!("无法连接远端插件库（{reason}），当前展示本地隔离缓存。"))
                            .size(11)
                            .color(th::c().status_relay),
                    )
                    .padding(8)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().status_relay_soft, th::c().status_relay, 6.0)),
                );
            }
        }

        if let Some(idx) = &self.plugin_registry_index {
            let total_entries = idx.plugins.len();
            if candidates.is_empty() {
                let msg = if total_entries == 0 {
                    "当前插件库暂无已发布插件。".to_string()
                } else {
                    format!(
                        "当前插件库共 {total_entries} 条发布记录，但均与当前客户端版本 (v{host_version}) 或平台 ({target_key}) 不兼容或已撤回。"
                    )
                };
                reg_section = reg_section.push(text(msg).size(12).color(th::c().text_muted));
            } else {
                let effective_ks = self.plugin_trust_store.effective_keyset_for_server(
                    if self.server_info.is_some() {
                        Some(current_srv_url.as_str())
                    } else {
                        None
                    },
                    server_keys,
                    &index_revoked,
                );
                let pending_ids: HashSet<String> = if self.server_info.is_some() {
                    self.plugin_trust_store
                        .pending_server_keys(&current_srv_url, server_keys, &index_revoked)
                        .into_iter()
                        .map(|k| k.key_id)
                        .collect()
                } else {
                    HashSet::new()
                };

                for entry in &candidates {
                    let busy = self.plugin_busy_ids.contains(&entry.id);
                    let installed = self.installed_v2_plugins.iter().find(|r| r.id == entry.id);
                    let kind_label = match entry.kind {
                        PluginKind::Wasm => "WASM",
                        PluginKind::WebExtension => "WebExtension",
                        PluginKind::Sidecar => "Sidecar",
                    };

                    let (key_label, key_bg, key_fg, is_revoked) =
                        if effective_ks.revoked_keys.contains(&entry.key_id) {
                            ("密钥已吊销", th::c().status_danger_soft, th::c().status_danger, true)
                        } else if effective_ks.trusted_keys.contains_key(&entry.key_id) {
                            ("签名密钥已受信", th::c().status_p2p_soft, th::c().status_p2p, false)
                        } else if pending_ids.contains(&entry.key_id) {
                            (
                                "需确认服务器公钥",
                                th::c().status_relay_soft,
                                th::c().status_relay,
                                false,
                            )
                        } else if self.plugin_developer_mode {
                            (
                                "未受信公钥（开发者模式可装）",
                                th::c().status_relay_soft,
                                th::c().status_relay,
                                false,
                            )
                        } else {
                            ("公钥未受信", th::c().status_danger_soft, th::c().status_danger, false)
                        };

                    let action_btn = if is_revoked {
                        button(text("已吊销").size(11))
                            .padding([5, 10])
                            .style(th::btn_secondary(false))
                    } else if busy {
                        button(text("安装中...").size(11))
                            .padding([5, 10])
                            .style(th::btn_secondary(false))
                    } else if let Some(inst) = installed {
                        let newer = matches!(
                            (SemVer::parse(&entry.version), SemVer::parse(&inst.version)),
                            (Some(ev), Some(iv)) if ev > iv
                        );
                        if newer {
                            button(text(format!("更新至 v{}", entry.version)).size(11))
                                .padding([5, 10])
                                .style(th::btn_primary)
                                .on_press(Message::InstallRegistryPlugin((*entry).clone()))
                        } else {
                            button(text(format!("已安装 v{}", inst.version)).size(11))
                                .padding([5, 10])
                                .style(th::btn_secondary(false))
                        }
                    } else {
                        button(text("安装").size(11))
                            .padding([5, 10])
                            .style(th::btn_primary)
                            .on_press(Message::InstallRegistryPlugin((*entry).clone()))
                    };

                    let mut card_col = column![
                        row![
                            column![
                                row![
                                    text(&entry.name).size(13).color(th::c().text_primary),
                                    text(format!("v{}", entry.version))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_muted),
                                    text(api_client::format_file_size(entry.size))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::c().text_muted),
                                ]
                                .spacing(6)
                                .align_y(Alignment::Center),
                                text(&entry.id)
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().text_muted),
                            ]
                            .spacing(2),
                            container("").width(Length::Fill),
                            action_btn,
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        row![
                            pill(kind_label, th::c().accent_sfu_soft, th::c().accent_sfu),
                            pill(key_label, key_bg, key_fg),
                        ]
                        .spacing(6),
                    ]
                    .spacing(6);

                    if let Some(desc) = entry.summary.as_deref().or(entry.description.as_deref()) {
                        card_col = card_col.push(text(desc).size(11).color(th::c().text_secondary));
                    }
                    if let Some(perms) = &entry.permissions {
                        if !perms.is_empty() {
                            let mut p_row =
                                row![text("权限：").size(11).color(th::c().text_muted)].spacing(5);
                            for p in perms {
                                p_row = p_row.push(pill_mono(p, th::c().bg_input, th::c().text_secondary));
                            }
                            card_col = card_col.push(p_row);
                        }
                    }

                    reg_section = reg_section.push(
                        container(card_col)
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0)),
                    );
                }

                let skipped = total_entries.saturating_sub(candidates.len());
                if skipped > 0 {
                    reg_section = reg_section.push(
                        text(format!(
                            "另有 {skipped} 条发布记录因旧版本、已撤回或平台/最低版本不匹配而隐藏。"
                        ))
                        .size(11)
                        .color(th::c().text_muted),
                    );
                }
            }
        } else if !self.plugin_registry_loading && self.plugin_registry_error.is_none() {
            reg_section = reg_section.push(
                text("点击「刷新插件库」拉取可用插件列表。")
                    .size(12)
                    .color(th::c().text_muted),
            );
        }

        list_col = list_col.push(
            container(reg_section)
                .padding(16)
                .width(Length::Fill)
                .style(th::card_style(th::c().border_subtle)),
        );

        // Section 3: Legacy V1 Out-of-Process Host plugins (`rushhush.easytier` etc.)
        list_col = list_col.push(
            row![
                text("内置与 V1 外部进程插件（Out-of-Process Host）")
                    .size(13)
                    .color(th::c().text_primary),
                container("").width(Length::Fill),
                button(text("刷新进程状态").size(11))
                    .padding([4, 10])
                    .style(th::btn_secondary(false))
                    .on_press(Message::RefreshSidecar),
            ]
            .align_y(Alignment::Center),
        );

        let v1_snapshots: Vec<&PluginStatusSnapshot> = self
            .plugin_snapshots
            .iter()
            .filter(|s| s.api_version == 1 || s.kind != PluginKind::Wasm)
            .collect();

        if v1_snapshots.is_empty() {
            list_col = list_col.push(
                container(text("未发现任何 V1 外部进程插件。").size(12).color(th::c().text_muted))
                    .padding(16)
                    .width(Length::Fill)
                    .style(th::card_style(th::c().border_subtle)),
            );
            return list_col.into();
        }

        for snap in v1_snapshots {
            let source_label = match snap.source {
                PluginSource::UserDir => "用户目录",
                PluginSource::BundledDir => "随包内置",
                PluginSource::BuiltinFallback => "内建兜底",
            };
            let (state_label, state_bg, state_fg) = match &snap.state {
                PluginRuntimeState::Running => ("运行中", th::c().status_p2p_soft, th::c().status_p2p),
                PluginRuntimeState::BuiltinActive => {
                    ("内置兜底", th::c().status_relay_soft, th::c().status_relay)
                }
                PluginRuntimeState::Starting => ("启动中", th::c().accent_sfu_soft, th::c().accent_sfu),
                PluginRuntimeState::Stopped => ("已停止", th::c().bg_elevated, th::c().text_muted),
                PluginRuntimeState::Disabled => ("已停用", th::c().bg_elevated, th::c().text_muted),
                PluginRuntimeState::Crashed(_) => {
                    ("已崩溃", th::c().status_danger_soft, th::c().status_danger)
                }
            };

            let mut badges = row![
                pill(source_label, th::c().accent_sfu_soft, th::c().accent_sfu),
                pill(state_label, state_bg, state_fg),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            if snap.sha256_verified {
                badges = badges.push(pill("SHA-256 已校验", th::c().status_p2p_soft, th::c().status_p2p));
            }

            let mut cap_row = row![text("能力：").size(11).color(th::c().text_muted)].spacing(6);
            if snap.capabilities.is_empty() {
                cap_row = cap_row.push(text("无").size(11).color(th::c().text_muted));
            } else {
                for c in &snap.capabilities {
                    cap_row = cap_row.push(pill_mono(c, th::c().bg_input, th::c().text_secondary));
                }
            }

            let mut card_col = column![
                row![
                    column![
                        row![
                            text(&snap.name).size(14).color(th::c().text_primary),
                            text(format!("v{}", snap.version))
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::c().text_muted),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        text(&snap.id)
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    button(text(if snap.enabled { "停用" } else { "启用" }).size(12))
                        .padding([6, 12])
                        .style(if snap.enabled {
                            th::btn_danger
                        } else {
                            th::btn_primary
                        })
                        .on_press(Message::TogglePluginEnabled(snap.id.clone(), !snap.enabled)),
                    button(text("重载").size(12))
                        .padding([6, 12])
                        .style(th::btn_secondary(false))
                        .on_press_maybe(if snap.enabled {
                            Some(Message::ReloadPlugin(snap.id.clone()))
                        } else {
                            None
                        }),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                badges,
                cap_row,
                text(format!("路径：{}", snap.plugin_dir.display()))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::c().text_muted),
            ]
            .spacing(8);

            if let Some(err) = &snap.error {
                card_col = card_col.push(
                    container(text(format!("错误：{err}")).size(11).color(th::c().status_danger))
                        .padding(8)
                        .width(Length::Fill)
                        .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
                );
            } else if let PluginRuntimeState::Crashed(err) = &snap.state {
                card_col = card_col.push(
                    container(text(format!("崩溃原因：{err}")).size(11).color(th::c().status_danger))
                        .padding(8)
                        .width(Length::Fill)
                        .style(th::box_style(th::c().status_danger_soft, th::c().status_danger, 6.0)),
                );
            }

            if matches!(
                snap.state,
                PluginRuntimeState::Running | PluginRuntimeState::BuiltinActive
            ) {
                if let Some(nodes) = snap.ui_specs.get(&PluginSlot::SettingsPluginPanel) {
                    if !nodes.is_empty() {
                        card_col = card_col.push(self.render_plugin_nodes(
                            &snap.id,
                            PluginSlot::SettingsPluginPanel,
                            nodes,
                            false,
                        ));
                    }
                }
            }

            list_col = list_col.push(
                container(card_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(th::card_style(th::c().border_subtle)),
            );
        }

        list_col.into()
    }

    fn render_plugin_nodes<'a>(
        &'a self,
        plugin_id: &'a str,
        slot: PluginSlot,
        nodes: &'a [UiNode],
        compact: bool,
    ) -> Element<'a, Message> {
        let gap = if compact { 4.0 } else { 8.0 };
        if compact {
            let mut r = row![].spacing(gap).align_y(Alignment::Center);
            for node in nodes {
                r = r.push(self.render_plugin_node(plugin_id, slot, node, true));
            }
            r.into()
        } else {
            let mut c = column![].spacing(gap);
            for node in nodes {
                c = c.push(self.render_plugin_node(plugin_id, slot, node, false));
            }
            c.into()
        }
    }

    fn render_plugin_node<'a>(
        &'a self,
        plugin_id: &'a str,
        slot: PluginSlot,
        node: &'a UiNode,
        compact: bool,
    ) -> Element<'a, Message> {
        match node {
            UiNode::Column { gap, children } => {
                let mut col = column![].spacing(*gap as f32);
                for ch in children {
                    col = col.push(self.render_plugin_node(plugin_id, slot, ch, compact));
                }
                col.into()
            }
            UiNode::Row { gap, children } => {
                let mut r = row![].spacing(*gap as f32).align_y(Alignment::Center);
                for ch in children {
                    r = r.push(self.render_plugin_node(plugin_id, slot, ch, compact));
                }
                r.into()
            }
            UiNode::Card { title, children } => {
                let mut col = column![].spacing(8);
                if let Some(t) = title {
                    col = col.push(text(t.as_str()).size(13).color(th::c().text_primary));
                }
                for ch in children {
                    col = col.push(self.render_plugin_node(plugin_id, slot, ch, compact));
                }
                container(col)
                    .padding(12)
                    .width(Length::Fill)
                    .style(th::box_style(th::c().bg_input, th::c().border_subtle, 8.0))
                    .into()
            }
            UiNode::Divider => container("")
                .width(Length::Fill)
                .height(1)
                .style(th::panel(th::c().line_divider))
                .into(),
            UiNode::Text { text: txt, tone } => {
                let (fg, _) = ui_tone_colors(*tone);
                text(txt.as_str())
                    .size(if compact { 10 } else { 12 })
                    .color(fg)
                    .into()
            }
            UiNode::Badge { text: txt, tone } => {
                let (fg, bg) = ui_tone_colors(*tone);
                container(
                    text(txt.as_str())
                        .size(if compact { 9 } else { 10 })
                        .color(fg),
                )
                .padding(if compact { [1, 5] } else { [2, 8] })
                .style(th::pill_style(bg, fg))
                .into()
            }
            UiNode::ProgressBar { value, label, tone } => {
                let pct = if value.is_finite() {
                    value.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (fg, _) = ui_tone_colors(*tone);
                let filled = (pct * 1000.0).round() as u16;
                let empty = 1000u16.saturating_sub(filled);
                let track: Element<'a, Message> = if filled == 0 {
                    container("")
                        .width(Length::Fill)
                        .height(8)
                        .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 4.0))
                        .into()
                } else if empty == 0 {
                    container("")
                        .width(Length::Fill)
                        .height(8)
                        .style(th::box_style(fg, iced::Color::TRANSPARENT, 4.0))
                        .into()
                } else {
                    container(row![
                        container("")
                            .width(Length::FillPortion(filled))
                            .height(8)
                            .style(th::box_style(fg, iced::Color::TRANSPARENT, 4.0)),
                        container("").width(Length::FillPortion(empty)).height(8),
                    ])
                    .width(Length::Fill)
                    .height(8)
                    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 4.0))
                    .into()
                };
                if let Some(lbl) = label {
                    column![text(lbl.as_str()).size(11).color(th::c().text_secondary), track]
                        .spacing(4)
                        .width(Length::Fill)
                        .into()
                } else {
                    track
                }
            }
            UiNode::Button {
                id,
                label,
                style,
                disabled,
            } => {
                let msg = if *disabled {
                    None
                } else {
                    Some(Message::PluginUiButton {
                        plugin_id: plugin_id.to_string(),
                        slot,
                        control_id: id.clone(),
                    })
                };
                let pad = if compact { [3, 8] } else { [6, 12] };
                let btn_text = text(label.as_str()).size(if compact { 10 } else { 12 });
                match style {
                    UiButtonStyle::Primary => button(btn_text)
                        .padding(pad)
                        .style(th::btn_primary)
                        .on_press_maybe(msg)
                        .into(),
                    UiButtonStyle::Danger => button(btn_text)
                        .padding(pad)
                        .style(th::btn_danger)
                        .on_press_maybe(msg)
                        .into(),
                    UiButtonStyle::Secondary => button(btn_text)
                        .padding(pad)
                        .style(th::btn_secondary(false))
                        .on_press_maybe(msg)
                        .into(),
                }
            }
            UiNode::Toggle {
                id,
                label,
                value,
                disabled,
            } => {
                let cur = self
                    .plugin_ui_drafts
                    .get_toggle(plugin_id, slot, id)
                    .unwrap_or(*value);
                let msg = if *disabled {
                    None
                } else {
                    Some(Message::PluginUiToggle {
                        plugin_id: plugin_id.to_string(),
                        slot,
                        control_id: id.clone(),
                        value: !cur,
                    })
                };
                row![
                    text(label.as_str()).size(12).color(th::c().text_secondary),
                    container("").width(Length::Fill),
                    button(text(if cur { "开" } else { "关" }).size(10))
                        .padding([3, 10])
                        .style(th::btn_switch(cur))
                        .on_press_maybe(msg),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
            }
            UiNode::Slider {
                id,
                label,
                min,
                max,
                step,
                value,
                disabled,
            } => {
                let raw_cur = self
                    .plugin_ui_drafts
                    .get_slider(plugin_id, slot, id)
                    .unwrap_or(*value);
                let lo = min.min(*max);
                let hi = max.max(lo + 0.0001);
                let cur = raw_cur.clamp(lo, hi);
                let st = if *step > 0.0 && step.is_finite() {
                    *step
                } else {
                    (hi - lo) / 100.0
                };
                let pid = plugin_id.to_string();
                let cid = id.clone();
                let mut sl = slider(lo..=hi, cur, move |v| Message::PluginUiSlider {
                    plugin_id: pid.clone(),
                    slot,
                    control_id: cid.clone(),
                    value: v,
                })
                .step(st);
                if *disabled {
                    sl = sl.style(th::slider_disabled);
                }
                column![
                    row![
                        text(label.as_str()).size(12).color(th::c().text_secondary),
                        container("").width(Length::Fill),
                        text(format!("{cur:.2}"))
                            .size(11)
                            .font(th::MONO_FONT)
                            .color(th::c().text_muted),
                    ],
                    sl,
                ]
                .spacing(4)
                .width(Length::Fill)
                .into()
            }
            UiNode::Select {
                id,
                label,
                options,
                selected,
                disabled,
            } => {
                let cur = self
                    .plugin_ui_drafts
                    .get_select(plugin_id, slot, id)
                    .unwrap_or(selected.as_str())
                    .to_string();
                let pid = plugin_id.to_string();
                let cid = id.clone();
                let picker: Element<'a, Message> = if *disabled {
                    container(text(cur).size(12).color(th::c().text_muted))
                        .padding([6, 10])
                        .width(Length::Fill)
                        .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0))
                        .into()
                } else {
                    pick_list(
                        options.clone(),
                        if cur.is_empty() { None } else { Some(cur) },
                        move |v| Message::PluginUiSelect {
                            plugin_id: pid.clone(),
                            slot,
                            control_id: cid.clone(),
                            value: v,
                        },
                    )
                    .width(Length::Fill)
                    .into()
                };
                column![
                    text(label.as_str()).size(12).color(th::c().text_secondary),
                    picker,
                ]
                .spacing(4)
                .width(Length::Fill)
                .into()
            }
            UiNode::TextInput {
                id,
                label,
                placeholder,
                value,
                disabled,
            } => {
                let cur = self
                    .plugin_ui_drafts
                    .get_text(plugin_id, slot, id)
                    .unwrap_or(value.as_str());
                let pid = plugin_id.to_string();
                let cid = id.clone();
                let input = text_input(placeholder.as_str(), cur)
                    .padding([6, 10])
                    .size(12)
                    .style(th::input_style);
                let input = if *disabled {
                    input
                } else {
                    input.on_input(move |v| Message::PluginUiText {
                        plugin_id: pid.clone(),
                        slot,
                        control_id: cid.clone(),
                        value: v,
                    })
                };
                column![
                    text(label.as_str()).size(12).color(th::c().text_secondary),
                    input,
                ]
                .spacing(4)
                .width(Length::Fill)
                .into()
            }
            UiNode::Canvas {
                width,
                height,
                background,
                commands,
                ..
            } => container(plugin_canvas::view_vector_canvas(
                *width,
                *height,
                *background,
                commands,
                compact,
            ))
            .padding(2)
            .width(if compact { Length::Shrink } else { Length::Fill })
            .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0))
            .into(),
            UiNode::TextureCanvas { id, width, height } => {
                let key = (plugin_id.to_string(), id.clone());
                let max_h = if compact { 64.0 } else { 240.0 };
                let display_h = (*height as f32).clamp(48.0, max_h);
                if let Some((_, _, handle)) = self.plugin_textures.get(&key) {
                    container(
                        image::Image::new(handle.clone())
                            .width(Length::Fill)
                            .height(Length::Fixed(display_h)),
                    )
                    .padding(2)
                    .width(if compact {
                        Length::Fixed(((*width as f32) * (display_h / (*height).max(1) as f32)).min(160.0))
                    } else {
                        Length::Fill
                    })
                    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0))
                    .into()
                } else {
                    container(
                        text(format!("等待画面帧 ({width}x{height})..."))
                            .size(if compact { 10 } else { 11 })
                            .color(th::c().text_muted),
                    )
                    .padding(12)
                    .width(if compact { Length::Shrink } else { Length::Fill })
                    .height(Length::Fixed(if compact { 32.0 } else { 120.0 }))
                    .align_x(Alignment::Center)
                    .align_y(Alignment::Center)
                    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 6.0))
                    .into()
                }
            }
        }
    }

    fn view_inspector(&self) -> Element<'_, Message> {
        let is_text_channel = self
            .active_channel()
            .map(|c| c.kind == "text")
            .unwrap_or(false)
            && matches!(self.center_tab, CenterTab::Voice);

        let body_el: Element<'_, Message> = if is_text_channel {
            self.view_online_members_section(true)
        } else {
            let active_members = self
                .active_channel_id
                .as_deref()
                .and_then(|id| self.voice_states.get(id))
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let my_id = self.user.as_ref().map(|u| u.id.as_str()).unwrap_or("");

            let mut peer_vol_col = column![text("成员独立音量（本地 0–150%）")
                .size(11)
                .color(th::c().text_muted)]
            .spacing(8);

            let others: Vec<&VoiceMemberState> = active_members
                .iter()
                .filter(|m| m.user_id != my_id)
                .collect();
            if others.is_empty() {
                peer_vol_col = peer_vol_col.push(
                    text("加入有其他成员的语音频道后可单独调节音量。")
                        .size(11)
                        .color(th::c().text_muted),
                );
            } else {
                for m in others {
                    let uid = m.user_id.clone();
                    let val = (*self.peer_gains.get(&uid).unwrap_or(&100.0)).clamp(0.0, 150.0);
                    peer_vol_col = peer_vol_col.push(
                        column![
                            row![
                                text(&m.display_name).size(12).color(th::c().text_primary),
                                container("").width(Length::Fill),
                                text(format!("{}%", val.round() as u32))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::c().accent_sfu),
                            ],
                            slider(0.0..=150.0, val, move |v| {
                                Message::PeerGainChanged(uid.clone(), v)
                            })
                            .style(th::slider_style),
                        ]
                        .spacing(4),
                    );
                }
            }

            let privacy_card = container(
                column![
                    text("隐私模式").size(12).color(th::c().text_primary),
                    checkbox(self.privacy_relay_only)
                        .label("隐私模式（隐藏公网 IP）")
                        .on_toggle(Message::PrivacyToggled)
                        .text_size(12)
                        .style(th::checkbox_style),
                    text("启用后强制走 Server SFU 转发，不对其他成员暴露本机公网 IP。")
                        .size(10)
                        .color(th::c().text_muted),
                ]
                .spacing(6),
            )
            .padding(12)
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0));

            let tun_card = container(
                column![
                    text("可选 TUN 扩展").size(12).color(th::c().text_primary),
                    text("虚拟局域网联机 (TUN)，按当前语音频道隔离虚拟网段，仅桌面 / 移动端可用。")
                        .size(10)
                        .color(th::c().text_muted),
                    button(
                        container(text("配置游戏联机").size(12))
                            .width(Length::Fill)
                            .align_x(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(th::btn_secondary(self.center_tab == CenterTab::GameLan))
                    .on_press(Message::CenterTabChanged(CenterTab::GameLan)),
                ]
                .spacing(8),
            )
            .padding(12)
            .width(Length::Fill)
            .style(th::box_style(th::c().bg_recessed, th::c().border_subtle, 8.0));

            column![
                text("成员音量与隐私").size(14).color(th::c().text_primary),
                peer_vol_col,
                privacy_card,
                tun_card,
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::c().line_divider)),
                self.view_online_members_section(false),
            ]
            .spacing(12)
            .into()
        };

        container(
            slim_scrollable(container(body_el).padding(14)).height(Length::Fill),
        )
        .width(276)
        .height(Length::Fill)
        .style(th::panel(th::c().bg_sidebar))
        .into()
    }
}

fn ui_tone_colors(tone: UiTone) -> (iced::Color, iced::Color) {
    match tone {
        UiTone::Primary => (th::c().text_primary, th::c().bg_elevated),
        UiTone::Secondary => (th::c().text_secondary, th::c().bg_surface),
        UiTone::Muted => (th::c().text_muted, th::c().bg_input),
        UiTone::Success => (th::c().status_p2p, th::c().status_p2p_soft),
        UiTone::Warning => (th::c().status_relay, th::c().status_relay_soft),
        UiTone::Danger => (th::c().status_danger, th::c().status_danger_soft),
    }
}

fn pill<'a>(
    label: impl Into<String>,
    bg: iced::Color,
    fg: iced::Color,
) -> Element<'a, Message> {
    container(text(label.into()).size(11).color(fg))
        .padding([3, 9])
        .style(th::pill_style(bg, fg))
        .into()
}

fn pill_mono<'a>(
    label: impl Into<String>,
    bg: iced::Color,
    fg: iced::Color,
) -> Element<'a, Message> {
    container(text(label.into()).size(11).font(th::MONO_FONT).color(fg))
        .padding([3, 9])
        .style(th::pill_style(bg, fg))
        .into()
}

fn dual_ring_avatar<'a>(
    name: &str,
    ring_color: iced::Color,
    gap_bg: iced::Color,
    inner_bg: iced::Color,
) -> Element<'a, Message> {
    let ch: String = name.chars().take(1).collect();
    let inner = container(text(ch.to_uppercase()).size(10).color(th::c().text_primary))
        .width(18)
        .height(18)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .style(th::circle_fill(inner_bg));
    container(inner)
        .width(24)
        .height(24)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .style(th::circle_border(gap_bg, ring_color, 2.0))
        .into()
}

fn signal_meter<'a>(active: bool, transport: &str, rtt_ms: Option<u32>) -> Element<'a, Message> {
    let (lit_bars, lit_color) = if !active {
        (0, th::c().bg_elevated)
    } else {
        let color = if let Some(rtt) = rtt_ms {
            if rtt >= 150 {
                th::c().status_danger
            } else if rtt >= 60 {
                th::c().status_relay
            } else if transport == "sfu" {
                th::c().accent_sfu
            } else {
                th::c().status_p2p
            }
        } else {
            match transport {
                "p2p_direct" | "p2p" => th::c().status_p2p,
                "p2p_relayed" => th::c().status_relay,
                _ => th::c().accent_sfu,
            }
        };
        let bars = match rtt_ms {
            Some(r) if r >= 160 => 1,
            Some(r) if r >= 80 => 2,
            _ => 3,
        };
        (bars, color)
    };
    let bar = |h: f32, idx: usize| {
        let c = if idx < lit_bars {
            lit_color
        } else {
            th::c().bg_elevated
        };
        container("")
            .width(3.5)
            .height(h)
            .style(th::box_style(c, iced::Color::TRANSPARENT, 1.5))
    };
    row![bar(5.0, 0), bar(9.0, 1), bar(13.0, 2)]
        .spacing(2)
        .align_y(Alignment::End)
        .into()
}

    // Legacy glyph helpers removed in favor of `ui::icons::icon`.

fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn meta_box<'a>(title: &'a str, val: &'a str, color: iced::Color) -> Element<'a, Message> {
    container(
        column![
            text(title).size(10).color(th::c().text_muted),
            text(val).size(12).color(color),
        ]
        .spacing(3),
    )
    .padding([8, 10])
    .width(Length::Fill)
    .style(th::box_style(th::c().bg_rail, th::c().border_subtle, 8.0))
    .into()
}

fn load_device_choices(runtime: &AppRuntime) -> (Vec<DeviceChoice>, Vec<DeviceChoice>) {
    let devs = runtime.native_audio_devices();
    let map_list = |raw: Vec<NativeAudioDeviceInfo>, def_label: &str| {
        let mut out = vec![DeviceChoice {
            id: String::new(),
            label: def_label.to_string(),
        }];
        for d in raw {
            out.push(DeviceChoice {
                id: d.id,
                label: if d.is_default {
                    format!("{} (默认)", d.label)
                } else {
                    d.label
                },
            });
        }
        out
    };
    (
        map_list(devs.inputs, "系统默认麦克风"),
        map_list(devs.outputs, "系统默认扬声器"),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginSendMessageRequest {
    channel_id: String,
    content: String,
}

fn extract_plugin_message_send(
    value: &serde_json::Value,
    active_channel_id: Option<&str>,
    max_bytes: usize,
) -> Result<PluginSendMessageRequest, String> {
    let explicit_channel = value
        .get("channelId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let channel_id = explicit_channel
        .or_else(|| active_channel_id.map(str::trim).filter(|s| !s.is_empty()))
        .ok_or_else(|| "未指定目标频道且当前无活跃频道".to_string())?
        .to_string();

    let raw_content = value
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "缺少消息内容".to_string())?;
    let content = raw_content.trim();
    if content.is_empty() {
        return Err("消息内容不能为空".to_string());
    }
    if content.len() > max_bytes {
        return Err(format!(
            "消息内容超过长度上限（{} > {} 字节）",
            content.len(),
            max_bytes
        ));
    }

    Ok(PluginSendMessageRequest {
        channel_id,
        content: content.to_string(),
    })
}

fn snapshot_workspace_nodes(snap: &PluginStatusSnapshot) -> Option<&[UiNode]> {
    if !snap.enabled
        || !matches!(
            snap.state,
            PluginRuntimeState::Running | PluginRuntimeState::BuiltinActive
        )
    {
        return None;
    }
    snap.ui_specs
        .get(&PluginSlot::WorkspaceCustomTab)
        .map(|v| v.as_slice())
        .filter(|nodes| !nodes.is_empty())
}

fn has_workspace_custom_tab(snapshots: &[PluginStatusSnapshot]) -> bool {
    snapshots
        .iter()
        .any(|snap| snapshot_workspace_nodes(snap).is_some())
}

fn resolve_center_tab_fallback(current: CenterTab, has_workspace_tab: bool) -> CenterTab {
    if current == CenterTab::PluginWorkspace && !has_workspace_tab {
        CenterTab::Voice
    } else {
        current
    }
}

fn message_date_key(ts: &str) -> &str {
    ts.get(0..10)
        .filter(|s| s.len() == 10 && s.as_bytes().get(4) == Some(&b'-'))
        .unwrap_or("")
}

fn format_short_time(ts: &str) -> String {
    if let Some(pos) = ts.find('T').or_else(|| ts.find(' ')) {
        let rest = &ts[pos + 1..];
        if rest.len() >= 5 {
            return rest[..5].to_string();
        }
    }
    ts.chars().take(16).collect()
}

fn parse_hm_minutes(ts: &str) -> Option<i32> {
    let pos = ts.find('T').or_else(|| ts.find(' '))?;
    let rest = &ts[pos + 1..];
    if rest.len() < 5 {
        return None;
    }
    let h: i32 = rest[0..2].parse().ok()?;
    let m: i32 = rest[3..5].parse().ok()?;
    Some(h * 60 + m)
}

fn should_group_messages(prev: &ChatMessage, curr: &ChatMessage) -> bool {
    if prev.author_id != curr.author_id {
        return false;
    }
    let d1 = message_date_key(&prev.created_at);
    let d2 = message_date_key(&curr.created_at);
    if d1.is_empty() || d1 != d2 {
        return false;
    }
    match (parse_hm_minutes(&prev.created_at), parse_hm_minutes(&curr.created_at)) {
        (Some(m1), Some(m2)) => (m2 - m1).abs() <= 5,
        _ => false,
    }
}

pub fn main() -> iced::Result {
    // Self-reexec elevated sidecar helper mode (Windows UAC for TUN adapter).
    if let Some(code) = rushhush_core::sidecar::maybe_run_elevated_sidecar_helper() {
        std::process::exit(code);
    }
    // Self-reexec isolated WebView child window mode (exits cleanly without
    // initializing iced or any audio subsystem).
    if let Some(code) = web_ext_window::maybe_run_child_process() {
        std::process::exit(code);
    }
    iced::daemon(RushHushApp::boot, RushHushApp::update, RushHushApp::view)
        .title(RushHushApp::title)
        .theme(RushHushApp::theme)
        .style(RushHushApp::style)
        .subscription(RushHushApp::subscription)
        .font(NOTO_SANS_SC_REGULAR)
        .default_font(th::UI_FONT)
        .run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn make_snapshot(
        id: &str,
        enabled: bool,
        state: PluginRuntimeState,
        workspace_nodes: Vec<UiNode>,
    ) -> PluginStatusSnapshot {
        let mut ui_specs = BTreeMap::new();
        if !workspace_nodes.is_empty() {
            ui_specs.insert(PluginSlot::WorkspaceCustomTab, workspace_nodes);
        }
        PluginStatusSnapshot {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            source: PluginSource::UserDir,
            plugin_dir: PathBuf::from("."),
            binary_path: None,
            sha256_verified: true,
            enabled,
            state,
            capabilities: Vec::new(),
            ui_slots: vec!["WorkspaceCustomTab".to_string()],
            error: None,
            ui_specs,
            kind: PluginKind::Wasm,
            api_version: 2,
            ui_mode: rushhush_core::plugin_package::PluginUiMode::Declarative,
            permissions: Vec::new(),
            signature_status: None,
            key_id: None,
            recent_logs: Vec::new(),
        }
    }

    #[test]
    fn message_send_uses_explicit_channel_id() {
        let value = serde_json::json!({
            "channelId": "ch-explicit",
            "content": "  hello squad  ",
        });
        let req = extract_plugin_message_send(&value, Some("ch-active"), MAX_MESSAGE_BYTES)
            .expect("should parse explicit channelId");
        assert_eq!(req.channel_id, "ch-explicit");
        assert_eq!(req.content, "hello squad");
    }

    #[test]
    fn message_send_falls_back_to_active_channel() {
        let missing = serde_json::json!({ "content": "ping" });
        let req = extract_plugin_message_send(&missing, Some("ch-active"), MAX_MESSAGE_BYTES)
            .expect("should fall back when channelId missing");
        assert_eq!(req.channel_id, "ch-active");
        assert_eq!(req.content, "ping");

        let blank = serde_json::json!({ "channelId": "   ", "content": "pong" });
        let req = extract_plugin_message_send(&blank, Some(" ch-active "), MAX_MESSAGE_BYTES)
            .expect("should fall back when channelId blank");
        assert_eq!(req.channel_id, "ch-active");
        assert_eq!(req.content, "pong");
    }

    #[test]
    fn message_send_rejects_missing_channel() {
        let value = serde_json::json!({ "channelId": "", "content": "hello" });
        let err = extract_plugin_message_send(&value, None, MAX_MESSAGE_BYTES)
            .expect_err("should reject missing channel");
        assert!(err.contains("频道"));
    }

    #[test]
    fn message_send_rejects_empty_or_missing_content() {
        let empty = serde_json::json!({ "channelId": "ch-1", "content": "   " });
        assert!(extract_plugin_message_send(&empty, Some("ch-1"), MAX_MESSAGE_BYTES).is_err());

        let missing = serde_json::json!({ "channelId": "ch-1" });
        assert!(extract_plugin_message_send(&missing, Some("ch-1"), MAX_MESSAGE_BYTES).is_err());
    }

    #[test]
    fn message_send_rejects_over_4000_bytes() {
        let exact = "a".repeat(MAX_MESSAGE_BYTES);
        let ok = serde_json::json!({ "channelId": "ch-1", "content": exact });
        assert!(extract_plugin_message_send(&ok, None, MAX_MESSAGE_BYTES).is_ok());

        let over = "a".repeat(MAX_MESSAGE_BYTES + 1);
        let err = serde_json::json!({ "channelId": "ch-1", "content": over });
        assert!(extract_plugin_message_send(&err, None, MAX_MESSAGE_BYTES).is_err());

        // Multibyte UTF-8: 1334 * 3 = 4002 bytes > 4000 bytes
        let utf8_over = "中".repeat(1334);
        assert!(utf8_over.len() > MAX_MESSAGE_BYTES);
        let err = serde_json::json!({ "channelId": "ch-1", "content": utf8_over });
        assert!(extract_plugin_message_send(&err, None, MAX_MESSAGE_BYTES).is_err());
    }

    #[test]
    fn workspace_tab_detection_and_fallback() {
        let node = UiNode::Text {
            text: "hi".to_string(),
            tone: UiTone::Primary,
        };
        let disabled = make_snapshot("p1", false, PluginRuntimeState::Running, vec![node.clone()]);
        let stopped = make_snapshot("p2", true, PluginRuntimeState::Stopped, vec![node.clone()]);
        let empty = make_snapshot("p3", true, PluginRuntimeState::Running, Vec::new());
        assert!(!has_workspace_custom_tab(&[disabled, stopped, empty]));
        assert_eq!(
            resolve_center_tab_fallback(CenterTab::PluginWorkspace, false),
            CenterTab::Voice
        );
        assert_eq!(
            resolve_center_tab_fallback(CenterTab::Topo, false),
            CenterTab::Topo
        );

        let active = make_snapshot("p4", true, PluginRuntimeState::Running, vec![node]);
        assert!(has_workspace_custom_tab(&[active]));
        assert_eq!(
            resolve_center_tab_fallback(CenterTab::PluginWorkspace, true),
            CenterTab::PluginWorkspace
        );
    }

    fn mk_msg(author_id: &str, created_at: &str) -> ChatMessage {
        ChatMessage {
            id: "1".to_string(),
            channel_id: "c1".to_string(),
            author_id: author_id.to_string(),
            author_display_name: "Tester".to_string(),
            content: "hi".to_string(),
            attachments: Vec::new(),
            pinned: false,
            created_at: created_at.to_string(),
        }
    }

    #[test]
    fn groups_same_author_within_five_minutes() {
        let a = mk_msg("u1", "2026-12-24T04:00:10Z");
        let b = mk_msg("u1", "2026-12-24T04:04:55Z");
        let c = mk_msg("u1", "2026-12-24T04:06:00Z");
        let d = mk_msg("u2", "2026-12-24T04:01:00Z");
        let e = mk_msg("u1", "2026-12-25T04:01:00Z");

        assert!(should_group_messages(&a, &b));
        assert!(!should_group_messages(&a, &c));
        assert!(!should_group_messages(&a, &d));
        assert!(!should_group_messages(&a, &e));
        assert_eq!(message_date_key(&a.created_at), "2026-12-24");
        assert_eq!(format_short_time(&a.created_at), "04:00");
    }
}
