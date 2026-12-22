#![cfg_attr(not(test), windows_subsystem = "windows")]

mod ui_theme;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::border::Radius;
use iced::keyboard;
use iced::mouse;
use iced::widget::{
    button, checkbox, column, container, image, mouse_area, operation, pick_list, row, scrollable,
    slider, stack, text, text_input, Id,
};
use iced::window;
use iced::{Alignment, Element, Font, Length, Padding, Point, Size, Subscription, Task, Theme};
use tokio::sync::mpsc;

use rushhush_desktop_core::api_client::{
    self, AdminUpdateUserRequest, Attachment, AuthResponse, Channel, ChatMessage,
    CreateChannelRequest, IceServerConfig, JoinChannelResponse, ServerInfo, TokenPair,
    UpdateChannelRequest, User, VoiceMemberState, WsEvent, WsHandle,
};
use rushhush_desktop_core::audio_dsp::{NoiseMode, FRAME_SAMPLES};
use rushhush_desktop_core::audio_quality::{AudioTier, UserBitratePref};
use rushhush_desktop_core::commands::{
    resolve_sidecar_binary, AppRuntime, GameLanSettingsInput, MeshTicketInput, SidecarStatus,
};
use rushhush_desktop_core::config_store::{self, AppConfig, SavedServer};
use rushhush_desktop_core::native_audio::{
    AudioCue, NativeAudioConfig, NativeAudioDeviceInfo, NativeAudioMetrics,
};
use rushhush_desktop_core::overlay::{self, OverlayAnchor};
use rushhush_desktop_core::p2p_bridge::{P2PBridgeConfig, P2PBridgeHandle, P2PBridgeStatus};
use rushhush_desktop_core::ptt;
use rushhush_desktop_core::sfu_client::SfuClientHandle;
use ui_theme as th;

const APP_ICON_RGBA: &[u8] = include_bytes!("../icons/icon_64.rgba");
const APP_ICON_DIM: u32 = 64;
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
    Audio,
    PttWindow,
    Overlay,
    Servers,
    About,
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

    // Tabs & Game LAN
    center_tab: CenterTab,
    settings_tab: SettingsTab,
    sidecar_status: SidecarStatus,
    game_ticket: Option<MeshTicketInput>,
    game_toml: String,
    game_msg: String,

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
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    WindowOpened(Option<window::Id>),
    WindowCloseRequested(window::Id),
    QuitApp,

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
    JoinGameLan,
    GameLanJoined(Result<MeshTicketInput, String>),
    StartGameLanTun,
    ExportGameLanToml,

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
}

impl RushHushApp {
    fn boot() -> (Self, Task<Message>) {
        let cfg = config_store::load_config();
        let runtime = AppRuntime::new(resolve_sidecar_binary());
        runtime.native_audio_set_input_gain(cfg.input_volume.round() as u32);
        runtime.native_audio_set_output_volume(cfg.output_volume.round() as u32);
        runtime.native_audio_set_cues_enabled(cfg.cues_enabled);
        let _ = runtime.set_ptt_key(cfg.ptt_key.clone());
        let initial_overlay_enabled = cfg.overlay_enabled || cfg.overlay_compact;
        let _ = runtime.set_overlay_enabled(initial_overlay_enabled);

        let sidecar_status = runtime.status();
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
            position: window::Position::Centered,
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
            sidecar_status,
            game_ticket: None,
            game_toml: String::new(),
            game_msg: String::new(),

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
            config: cfg,
        };

        let mut tasks = vec![
            open_main_task.map(|id| Message::WindowOpened(Some(id))),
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
            iced::event::listen_with(|event, _status, id| match event {
                iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::EscapePressed),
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
        if let Some(u) = &self.user {
            self.config.last_username = u.username.clone();
            self.config.last_display_name = u.display_name.clone();
        }
        let _ = config_store::save_config(&self.config);
    }

    fn teardown_voice_media(&mut self) {
        if let Some(stop) = self.mic_fanout_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.route_to_p2p.store(false, Ordering::SeqCst);
        self.p2p = None;
        self.p2p_status = P2PBridgeStatus::default();
        self.sfu = None;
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
        self.sidecar_status = self.runtime.mesh_stop();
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
    ) {
        self.teardown_voice_media();
        self.native_test_on = false;
        self.joined_voice_id = Some(channel_id.clone());
        self.active_ice_servers = ice_servers.clone();
        self.active_mesh_ticket = mesh_ticket.clone();

        let ch_transport_mode = self
            .channels
            .iter()
            .find(|c| c.id == channel_id)
            .map(|c| c.transport_mode.clone())
            .unwrap_or_else(|| "auto".to_string());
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

                // Fan out mic frames between SFU (safe fallback) and P2P bridge seamlessly.
                let (sfu_tx, sfu_rx) = mpsc::unbounded_channel::<[f32; FRAME_SAMPLES]>();
                let (p2p_tx, p2p_rx) = mpsc::unbounded_channel::<[f32; FRAME_SAMPLES]>();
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
                            let _ = p2p_tx.send(frame);
                        } else {
                            let _ = sfu_tx.send(frame);
                        }
                    }
                });
                self.route_to_p2p = Arc::clone(&route_flag);
                self.mic_fanout_stop = Some(fanout_stop);

                if let Some(ws) = &self.ws {
                    let handle = SfuClientHandle::connect(
                        channel_id.clone(),
                        ice_servers,
                        ws.signal_sender(),
                        sfu_rx,
                        Arc::clone(&mixer),
                        initial_tier,
                    );
                    self.sfu = Some(handle);
                }

                // Launch EasyTier sidecar + P2P UDP bridge when ticket allows P2P/auto mode.
                if let Some(ticket) = mesh_ticket {
                    if let Ok(st) = self.runtime.mesh_start(ticket.clone(), false) {
                        self.sidecar_status = st;
                    }
                    let wants_p2p = !self.privacy_relay_only
                        && (ch_transport_mode == "p2p"
                            || ch_transport_mode == "auto"
                            || initial_transport.starts_with("p2p"));
                    if wants_p2p && ticket.audio_port > 0 {
                        let fwd_port = ticket.audio_port.saturating_add(10000);
                        let peer_targets: Vec<SocketAddr> = format!("127.0.0.1:{fwd_port}")
                            .parse()
                            .into_iter()
                            .collect();
                        let my_uid = self
                            .user
                            .as_ref()
                            .map(|u| u.id.clone())
                            .unwrap_or_else(|| "local".to_string());
                        let ws_tx = self.ws.as_ref().map(|w| w.signal_sender());
                        match P2PBridgeHandle::start(
                            P2PBridgeConfig {
                                channel_id,
                                user_id: my_uid,
                                local_bind_addr: "127.0.0.1:0".to_string(),
                                peer_targets,
                                key_revision: 1,
                                initial_tier,
                                relay_only: ticket.relay_only || self.privacy_relay_only,
                            },
                            p2p_rx,
                            mixer,
                            ws_tx,
                            route_flag,
                        ) {
                            Ok(bridge) => {
                                self.p2p = Some(bridge);
                            }
                            Err(e) => {
                                self.notice =
                                    Some(format!("P2P 桥接启动失败，已保留 SFU 兜底：{e}"));
                            }
                        }
                    }
                }
                self.send_voice_state_now();
            }
            Err(e) => {
                self.notice = Some(format!("原生麦克风/扬声器启动失败：{e}"));
            }
        }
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
            "p2p_direct" | "p2p" => ("P2P 直连", th::STATUS_P2P, th::STATUS_P2P_SOFT),
            "p2p_relayed" => ("EasyTier 中继", th::STATUS_RELAY, th::STATUS_RELAY_SOFT),
            _ => ("Server SFU", th::ACCENT_SFU, th::ACCENT_SFU_SOFT),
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
        overlay::compute_overlay_height(
            preview_rows,
            self.overlay_show_header,
            !self.overlay_locked,
            has_placeholder,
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
                    self.teardown_voice_media();
                    let _ = self.runtime.native_audio_stop();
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
                self.teardown_voice_media();
                let _ = self.runtime.native_audio_stop();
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

                if let Some(ws) = &self.ws {
                    let events = ws.drain_events();
                    let mut tick_tasks: Vec<Task<Message>> = Vec::new();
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
                                self.online_users = online_users;
                                self.voice_states = voice_states;
                                self.active_channel_id = first_id.clone();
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
                            }
                            WsEvent::MemberLeft {
                                channel_id,
                                user_id,
                            } => {
                                self.runtime.native_audio_remove_peer(&user_id);
                                if let Some(list) = self.voice_states.get_mut(&channel_id) {
                                    list.retain(|m| m.user_id != user_id);
                                }
                            }
                            WsEvent::StateUpdated { member } => {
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
                                        }
                                    }
                                }
                            }
                            WsEvent::MessageCreated { message } => {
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
                            WsEvent::TransportSwitch {
                                channel_id,
                                target_transport,
                                reason,
                                mesh_ticket,
                                ..
                            } => {
                                if self.joined_voice_id.as_deref() == Some(channel_id.as_str()) {
                                    if target_transport == "sfu" {
                                        self.force_sfu_by_server = true;
                                        self.route_to_p2p.store(false, Ordering::Relaxed);
                                        self.p2p = None;
                                        self.p2p_status = P2PBridgeStatus::default();
                                        self.active_transport = "sfu".to_string();
                                        self.active_rtt_ms = None;
                                        if let Some(ws) = &self.ws {
                                            ws.send_transport_status(&channel_id, "sfu", 0);
                                        }
                                    } else {
                                        self.force_sfu_by_server = false;
                                        if let Some(t) = mesh_ticket {
                                            self.active_mesh_ticket = Some(t.clone());
                                            if let Ok(st) = self.runtime.mesh_start(t, false) {
                                                self.sidecar_status = st;
                                            }
                                        }
                                        self.active_transport = target_transport.clone();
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
                                self.start_voice_media(
                                    to_channel_id,
                                    ice,
                                    initial_transport,
                                    mesh_ticket,
                                );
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
                                if let Some(slot) =
                                    self.channels.iter_mut().find(|c| c.id == ch_id)
                                {
                                    *slot = channel;
                                } else {
                                    self.channels.push(channel);
                                }
                                sort_channels(&mut self.channels);
                                if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                                    self.apply_effective_audio_tier();
                                }
                            }
                            WsEvent::ChannelDeleted { channel_id } => {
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
                                    self.teardown_voice_media();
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
                                self.teardown_voice_media();
                                self.joined_voice_id = None;
                                self.native_metrics = self.runtime.native_audio_stop();
                                self.notice = Some(format!("已被移出语音频道：{reason}"));
                            }
                        }
                    }
                    overlay_hotkey_tasks.push(self.sync_overlay_window());
                    tick_tasks.extend(overlay_hotkey_tasks);
                    if !tick_tasks.is_empty() {
                        return Task::batch(tick_tasks);
                    }
                } else if !overlay_hotkey_tasks.is_empty() {
                    return Task::batch(overlay_hotkey_tasks);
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
                    }
                    Err(e) => {
                        self.server_info = None;
                        self.auth_error = Some(e);
                    }
                }
                Task::none()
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
                self.teardown_voice_media();
                self.ws = None;
                self.ws_connected = false;
                self.user = None;
                self.access_token.clear();
                self.active_channel_id = None;
                self.channels.clear();
                self.online_users.clear();
                self.voice_states.clear();
                self.speaking_user_ids.clear();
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
                let mut tasks = vec![
                    self.sync_overlay_window(),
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
                self.teardown_voice_media();
                self.ws = None;
                self.ws_connected = false;
                self.user = None;
                self.access_token.clear();
                self.active_channel_id = None;
                self.channels.clear();
                self.online_users.clear();
                self.voice_states.clear();
                self.speaking_user_ids.clear();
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
                let mut tasks = vec![self.sync_overlay_window()];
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
                        self.start_voice_media(
                            joined.channel_id,
                            joined.rtc.ice_servers,
                            joined.initial_transport,
                            joined.mesh_ticket,
                        );
                        return self.sync_overlay_window();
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
                    self.teardown_voice_media();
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
                        return Task::batch([leave_task, stop_delay, self.sync_overlay_window()]);
                    }
                    if !self.native_test_on {
                        self.native_metrics = self.runtime.native_audio_stop();
                    }
                    return Task::batch([leave_task, self.sync_overlay_window()]);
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
                self.center_tab = t;
                self.sidecar_status = self.runtime.status();
                Task::none()
            }
            Message::SettingsTabChanged(t) => {
                self.settings_tab = t;
                Task::none()
            }
            Message::RefreshSidecar => {
                self.sidecar_status = self.runtime.status();
                Task::none()
            }
            Message::StopSidecar => {
                self.p2p = None;
                self.route_to_p2p.store(false, Ordering::Relaxed);
                self.active_transport = "sfu".to_string();
                self.sidecar_status = self.runtime.mesh_stop();
                Task::none()
            }
            Message::JoinGameLan => {
                let Some(ch_id) = self.active_channel_id.clone() else {
                    return Task::none();
                };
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
                match res {
                    Ok(t) => {
                        self.game_msg = format!(
                            "已获取隔离联机票据：{} ({})",
                            t.network_name, t.virtual_ipv4
                        );
                        self.game_ticket = Some(t);
                    }
                    Err(e) => {
                        self.game_msg = e;
                    }
                }
                Task::none()
            }
            Message::StartGameLanTun => {
                if let Some(t) = &self.game_ticket {
                    let settings = GameLanSettingsInput {
                        enabled: true,
                        mtu: t.mtu,
                        kcp_proxy: t.kcp_proxy,
                        latency_first: t.latency_first,
                        subnet_proxies: t.subnet_proxies.clone(),
                    };
                    let merged = AppRuntime::merge_game_lan_ticket(&settings, t);
                    match self.runtime.mesh_start(merged, true) {
                        Ok(st) => {
                            self.sidecar_status = st;
                            self.game_msg = "已启动 EasyTier TUN 游戏联机".to_string();
                        }
                        Err(e) => {
                            self.game_msg = e;
                        }
                    }
                }
                Task::none()
            }
            Message::ExportGameLanToml => {
                if let Some(t) = &self.game_ticket {
                    self.game_toml = self.runtime.export_game_lan_toml(t, true);
                    self.game_msg = "已生成 easytier.toml 预览".to_string();
                }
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
                if v {
                    self.route_to_p2p.store(false, Ordering::Relaxed);
                }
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
                if self.image_preview.is_some() {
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
                        if self.joined_voice_id.as_deref() == Some(ch_id.as_str()) {
                            self.teardown_voice_media();
                            self.joined_voice_id = None;
                            if !self.native_test_on {
                                self.native_metrics = self.runtime.native_audio_stop();
                            }
                        }
                        self.notice = Some("已删除频道。".to_string());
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
        if self.user.is_none() {
            self.view_login()
        } else {
            self.view_workspace()
        }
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
                                .color(th::TEXT_PRIMARY),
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
                    button(text("×").size(11).color(th::TEXT_SECONDARY))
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
                "p2p_direct" | "p2p" => ("P2P", th::STATUS_P2P),
                "p2p_relayed" => ("Relay", th::STATUS_RELAY),
                _ => ("SFU", th::ACCENT_SFU),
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
                        th::TEXT_MUTED
                    })),
                text(ch_name).size(11).color(th::TEXT_PRIMARY),
                container("").width(Length::Fill),
                text(meta).size(10).font(th::MONO_FONT).color(if self.joined_voice_id.is_some() {
                    tr_color
                } else {
                    th::TEXT_MUTED
                }),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            if self.deafened {
                header_row = header_row.push(text("耳麦关").size(10).color(th::STATUS_DANGER));
            } else if self.muted {
                header_row = header_row.push(text("闭麦").size(10).color(th::STATUS_DANGER));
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

        let members = self.overlay_visible_members();
        if members.is_empty() {
            if !self.overlay_locked && self.joined_voice_id.is_none() {
                // Show 2 lightweight preview capsules while positioning outside a voice channel.
                for (sample_name, sample_speaking) in [("说话中示例", true), ("待机成员示例", false)] {
                    let ring_color = if sample_speaking {
                        th::STATUS_P2P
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
                        th::STATUS_P2P
                    } else {
                        iced::Color::from_rgba(1.0, 1.0, 1.0, 0.05 * opacity)
                    };
                    let name_color = if sample_speaking {
                        th::TEXT_PRIMARY
                    } else {
                        iced::Color::from_rgba(0.824, 0.827, 0.843, 0.55)
                    };
                    let mut r = row![
                        dual_ring_avatar(
                            sample_name,
                            ring_color,
                            iced::Color::from_rgba(0.0, 0.0, 0.0, 0.65 * opacity),
                            if sample_speaking {
                                th::BG_ELEVATED
                            } else {
                                th::BG_RECESSED
                            },
                        ),
                        text(sample_name).size(12).color(name_color),
                        container("").width(Length::Fill),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center);
                    if sample_speaking {
                        r = r.push(text("说话中").size(10).color(th::STATUS_P2P));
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
                    container(text(placeholder).size(11).color(th::TEXT_MUTED))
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
                    th::STATUS_DANGER
                } else if speaking {
                    th::STATUS_P2P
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
                    th::STATUS_P2P
                } else if is_muted {
                    iced::Color::from_rgba(0.965, 0.306, 0.329, 0.55 * opacity)
                } else {
                    iced::Color::from_rgba(1.0, 1.0, 1.0, 0.05 * opacity)
                };
                let name_color = if speaking {
                    th::TEXT_PRIMARY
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
                            th::BG_ELEVATED
                        } else {
                            th::BG_RECESSED
                        },
                    ),
                    text(&m.display_name).size(12).color(name_color),
                    container("").width(Length::Fill),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if !state_text.is_empty() {
                    row_content = row_content.push(text(state_text).size(10).color(if is_muted {
                        th::STATUS_DANGER
                    } else {
                        th::STATUS_P2P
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
                        .color(th::TEXT_PRIMARY),
                        text(&self.server_url).size(12).color(th::TEXT_MUTED),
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
                            th::STATUS_P2P_SOFT
                        } else {
                            th::STATUS_RELAY_SOFT
                        },
                        if online {
                            th::STATUS_P2P
                        } else {
                            th::STATUS_RELAY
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
                        th::ACCENT_SFU,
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
                        th::STATUS_P2P,
                    ),
                    meta_box("降噪引擎", "DFNet3 / RNNoise", th::STATUS_P2P),
                ]
                .spacing(10),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::LINE_DIVIDER)),
                column![
                    text("服务器地址").size(11).color(th::TEXT_MUTED),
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
        .style(th::card_style(th::BORDER_SUBTLE));

        let left_col = container(
            column![
                row![
                    brand_mark,
                    column![
                        text("RushHush").size(22).color(th::TEXT_PRIMARY),
                        text("纯 Rust 原生桌面端 · iced GPU 渲染 · 零 WebView")
                            .size(12)
                            .color(th::TEXT_MUTED),
                    ]
                    .spacing(2),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                container("").height(Length::Fill),
                text("低延迟自托管语聊，\n开箱原生 AI 降噪。")
                    .size(34)
                    .color(th::TEXT_PRIMARY),
                text("摆脱浏览器权限弹窗与 WebView 内存占用，直连 Windows 原生 WASAPI 采集，内嵌 DeepFilterNet3 与 RNNoise。")
                    .size(13)
                    .color(th::TEXT_SECONDARY),
                left_card,
                column![
                    text("已保存的服务器实例").size(11).color(th::TEXT_MUTED),
                    scrollable(saved_row).direction(scrollable::Direction::Horizontal(
                        scrollable::Scrollbar::default(),
                    )),
                ]
                .spacing(6),
                container("").height(Length::Fill),
                text("Pure Rust iced 0.14 + cpal + DeepFilterNet3 + EasyTier Sidecar (LGPL-3.0)")
                    .size(11)
                    .color(th::TEXT_MUTED),
            ]
            .spacing(16),
        )
        .padding(44)
        .width(Length::FillPortion(11))
        .height(Length::Fill)
        .style(th::panel(th::BG_SIDEBAR));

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
                    .color(th::TEXT_PRIMARY),
                    text("选择登录方式即可连接，凭据自动安全保存在本地。")
                        .size(12)
                        .color(th::TEXT_SECONDARY),
                ]
                .spacing(4),
                container("").width(Length::Fill),
                if allow_guest {
                    pill("允许访客", th::STATUS_P2P_SOFT, th::STATUS_P2P)
                } else {
                    pill("仅成员", th::ACCENT_SFU_SOFT, th::ACCENT_SFU)
                }
            ]
            .align_y(Alignment::Center),
            tabs,
        ]
        .spacing(14);

        if self.auth_tab == AuthTab::Login || self.auth_tab == AuthTab::Register {
            form_fields = form_fields.push(
                column![
                    text("用户名").size(12).color(th::TEXT_SECONDARY),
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
                    .color(th::TEXT_SECONDARY),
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
                    text("密码").size(12).color(th::TEXT_SECONDARY),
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
                    .color(th::TEXT_SECONDARY),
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
                container(text(err).size(12).color(th::STATUS_DANGER))
                    .padding(10)
                    .width(Length::Fill)
                    .style(th::box_style(th::STATUS_DANGER_SOFT, th::STATUS_DANGER, 8.0)),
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
            .padding(26)
            .width(448)
            .style(th::card_style(th::BORDER_SUBTLE));

        let right_col = container(auth_card)
            .width(Length::FillPortion(10))
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(th::panel(th::BG_MAIN));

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
                .style(th::box_style(th::STATUS_P2P, th::STATUS_P2P, 2.0));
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
                            th::STATUS_P2P
                        } else {
                            th::STATUS_RELAY
                        },
                        th::BG_RAIL,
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
                    row![indicator, icon_widget]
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
                    .style(th::panel(th::LINE_DIVIDER)),
            )
            .push(
                button(
                    container(text("+").size(18))
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                )
                .width(42)
                .height(42)
                .padding(0)
                .style(th::btn_rail_server(false))
                .on_press(Message::CenterTabChanged(CenterTab::Settings)),
            );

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
            .style(th::panel(th::BG_RAIL));

        let is_admin = self.is_admin();

        // 2. Channel Sidebar (248px)
        let mut voice_cat = row![
            text("语音频道").size(11).color(th::TEXT_MUTED),
            container("").width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if is_admin {
            voice_cat = voice_cat.push(
                button(text("+").size(13))
                    .padding([1, 6])
                    .style(th::btn_channel(false))
                    .on_press(Message::OpenCreateChannel("voice".to_string())),
            );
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
            let lock_prefix = if ch.has_password { "🔒 " } else { "" };

            let row_inner = row![
                text(format!("🔊 {lock_prefix}{}", ch.name)).size(13),
                container("").width(Length::Fill),
                text(badge)
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(if ch.transport_mode == "p2p" {
                        th::STATUS_P2P
                    } else {
                        th::TEXT_MUTED
                    }),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            let main_btn = button(row_inner)
                .padding([8, 10])
                .width(Length::Fill)
                .style(th::btn_channel(active))
                .on_press(Message::VoiceChannelClicked(ch.id.clone()));

            let mut ch_row_box = row![main_btn].align_y(Alignment::Center).spacing(2);
            if is_admin && hovered {
                ch_row_box = ch_row_box.push(
                    button(text("⚙").size(12))
                        .padding([6, 6])
                        .style(th::btn_secondary(false))
                        .on_press(Message::OpenEditChannel(ch.id.clone())),
                );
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
                    let ring_color = if m.muted || m.server_muted {
                        th::STATUS_DANGER
                    } else if speaking {
                        th::STATUS_P2P
                    } else {
                        iced::Color::TRANSPARENT
                    };
                    ch_col = ch_col.push(
                        mouse_area(
                            container(
                                row![
                                    dual_ring_avatar(
                                        &m.display_name,
                                        ring_color,
                                        th::BG_SIDEBAR,
                                        if speaking {
                                            th::BG_ELEVATED
                                        } else {
                                            th::BG_SURFACE
                                        },
                                    ),
                                    text(&m.display_name)
                                        .size(12)
                                        .color(if speaking {
                                            th::STATUS_P2P
                                        } else if mem_hovered {
                                            th::TEXT_PRIMARY
                                        } else {
                                            th::TEXT_SECONDARY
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
                                        th::STATUS_DANGER
                                    } else if mem_hovered {
                                        th::TEXT_SECONDARY
                                    } else {
                                        th::TEXT_MUTED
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
                                    th::OPACITY_ACTIVE
                                } else if speaking {
                                    th::STATUS_P2P_SOFT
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
        }

        ch_col = ch_col.push(container("").height(8));
        let mut text_cat = row![
            text("文字频道").size(11).color(th::TEXT_MUTED),
            container("").width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if is_admin {
            text_cat = text_cat.push(
                button(text("+").size(13))
                    .padding([1, 6])
                    .style(th::btn_channel(false))
                    .on_press(Message::OpenCreateChannel("text".to_string())),
            );
        }
        ch_col = ch_col.push(text_cat);
        for ch in self.channels.iter().filter(|c| c.kind == "text") {
            let active = self.active_channel_id.as_deref() == Some(ch.id.as_str());
            let hovered = self.hovered_channel_id.as_deref() == Some(ch.id.as_str());
            let main_btn = button(text(format!("# {}", ch.name)).size(13))
                .padding([8, 10])
                .width(Length::Fill)
                .style(th::btn_channel(active))
                .on_press(Message::SelectChannel(ch.id.clone()));

            let mut ch_row_box = row![main_btn].align_y(Alignment::Center).spacing(2);
            if is_admin && hovered {
                ch_row_box = ch_row_box.push(
                    button(text("⚙").size(12))
                        .padding([6, 6])
                        .style(th::btn_secondary(false))
                        .on_press(Message::OpenEditChannel(ch.id.clone())),
                );
            }
            ch_col = ch_col.push(
                mouse_area(ch_row_box)
                    .on_enter(Message::ChannelHoverEnter(ch.id.clone()))
                    .on_exit(Message::ChannelHoverExit(ch.id.clone()))
                    .on_right_press(Message::OpenChannelCtxMenu(ch.id.clone())),
            );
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

        let my_initial: String = user_label.chars().take(1).collect();
        let my_avatar = stack![
            container(
                text(my_initial.to_uppercase())
                    .size(12)
                    .color(th::TEXT_PRIMARY),
            )
            .width(30)
            .height(30)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(th::circle_fill(th::BG_ELEVATED)),
            container(
                container("")
                    .width(10)
                    .height(10)
                    .style(th::circle_border(
                        if self.muted || self.deafened {
                            th::STATUS_DANGER
                        } else if self.ws_connected {
                            th::STATUS_P2P
                        } else {
                            th::STATUS_RELAY
                        },
                        th::BG_INPUT,
                        2.0,
                    )),
            )
            .width(30)
            .height(30)
            .align_x(Alignment::End)
            .align_y(Alignment::End),
        ];

        let dock = container(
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
                        .color(if joined_name.is_some() {
                            tr_color
                        } else {
                            th::TEXT_SECONDARY
                        }),
                        text(dock_status_sub)
                            .size(10)
                            .font(th::MONO_FONT)
                            .color(th::TEXT_MUTED),
                    ]
                    .spacing(2),
                    container("").width(Length::Fill),
                    button(
                        container(text("⧉").size(12).color(th::TEXT_SECONDARY))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                    )
                    .width(26)
                    .height(26)
                    .padding(0)
                    .style(th::btn_dock_icon(self.overlay_enabled, false, false))
                    .on_press(Message::OverlayEnabledToggled(!self.overlay_enabled)),
                    button(
                        container(text("×").size(14))
                            .center_x(Length::Fill)
                            .center_y(Length::Fill),
                    )
                    .width(26)
                    .height(26)
                    .padding(0)
                    .style(th::btn_hangup)
                    .on_press_maybe(self.joined_voice_id.as_ref().map(|_| Message::LeaveVoice)),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
                row![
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
                    button(
                        container(text("局域网联机").size(11))
                            .width(Length::Fill)
                            .align_x(Alignment::Center)
                    )
                    .padding([5, 4])
                    .width(Length::Fill)
                    .style(th::btn_secondary(self.center_tab == CenterTab::GameLan))
                    .on_press(Message::CenterTabChanged(CenterTab::GameLan)),
                ]
                .spacing(6),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::LINE_DIVIDER)),
                row![
                    button(
                        row![
                            my_avatar,
                            column![
                                text(user_label).size(12).color(th::TEXT_PRIMARY),
                                text(sub_state).size(10).color(if self.muted || self.deafened {
                                    th::STATUS_DANGER
                                } else {
                                    th::TEXT_MUTED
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
                    mouse_area(
                        button(denoise_wave_icon(noise_on))
                            .width(26)
                            .height(26)
                            .padding(0)
                            .style(th::btn_dock_icon(
                                noise_on,
                                false,
                                self.active_popover == Some(DockPopover::Denoise),
                            ))
                            .on_press(Message::ToggleDenoise),
                    )
                    .on_enter(Message::DockTriggerEnter(DockPopover::Denoise))
                    .on_exit(Message::DockTriggerExit(DockPopover::Denoise)),
                    mouse_area(
                        button(mic_glyph_icon(!self.muted, self.muted))
                            .width(26)
                            .height(26)
                            .padding(0)
                            .style(th::btn_dock_icon(
                                !self.muted,
                                self.muted,
                                self.active_popover == Some(DockPopover::Input),
                            ))
                            .on_press(Message::ToggleMute),
                    )
                    .on_enter(Message::DockTriggerEnter(DockPopover::Input))
                    .on_exit(Message::DockTriggerExit(DockPopover::Input)),
                    mouse_area(
                        button(speaker_glyph_icon(self.deafened))
                            .width(26)
                            .height(26)
                            .padding(0)
                            .style(th::btn_dock_icon(
                                false,
                                self.deafened,
                                self.active_popover == Some(DockPopover::Output),
                            ))
                            .on_press(Message::ToggleDeafen),
                    )
                    .on_enter(Message::DockTriggerEnter(DockPopover::Output))
                    .on_exit(Message::DockTriggerExit(DockPopover::Output)),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            ]
            .spacing(8),
        )
        .padding(10)
        .width(Length::Fill)
        .style(th::panel(th::BG_INPUT));

        let sidebar = container(
            column![
                container(
                    row![
                        column![
                            text(srv_name).size(14).color(th::TEXT_PRIMARY),
                            text(if self.ws_connected {
                                "信令已连接"
                            } else {
                                "连接中..."
                            })
                            .size(11)
                            .color(if self.ws_connected {
                                th::STATUS_P2P
                            } else {
                                th::STATUS_RELAY
                            }),
                        ]
                        .spacing(2),
                        container("").width(Length::Fill),
                        button(
                            container(text("⚙").size(13).color(th::TEXT_SECONDARY))
                                .center_x(Length::Fill)
                                .center_y(Length::Fill),
                        )
                        .width(26)
                        .height(26)
                        .padding(0)
                        .style(th::btn_channel(self.center_tab == CenterTab::Settings))
                        .on_press(Message::CenterTabChanged(CenterTab::Settings)),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([12, 14])
                .width(Length::Fill),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::LINE_DIVIDER)),
                scrollable(container(ch_col).padding(10)).height(Length::Fill),
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::LINE_DIVIDER)),
                dock,
            ]
            .height(Length::Fill),
        )
        .width(248)
        .height(Length::Fill)
        .style(th::panel_top_left_rounded(th::BG_SIDEBAR, 8.0));

        let center = self.view_center();
        let inspector = self.view_inspector();

        let base = row![rail, sidebar, center, inspector]
            .width(Length::Fill)
            .height(Length::Fill);

        let mut root: Element<'_, Message> = if let Some(pop_kind) = self.active_popover {
            let pop_card: Element<'_, Message> = match pop_kind {
                DockPopover::Denoise => {
                    let mut col = column![
                        row![
                            text("AI 降噪").size(13).color(th::TEXT_PRIMARY),
                            container("").width(Length::Fill),
                            checkbox(noise_on).on_toggle(|_| Message::ToggleDenoise),
                        ]
                        .align_y(Alignment::Center),
                        text("消除键盘与环境底噪，仅保留清晰人声")
                            .size(10)
                            .color(th::TEXT_MUTED),
                        container("")
                            .width(Length::Fill)
                            .height(1)
                            .style(th::panel(th::BORDER_SUBTLE)),
                        text("降噪引擎").size(11).color(th::TEXT_MUTED),
                    ]
                    .spacing(5);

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
                                        th::STATUS_P2P
                                    } else {
                                        th::TEXT_MUTED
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
                                .style(th::panel(th::BORDER_SUBTLE)),
                        )
                        .push(
                            row![
                                text("低切高通 (80Hz)").size(12).color(th::TEXT_SECONDARY),
                                container("").width(Length::Fill),
                                checkbox(self.high_pass_on).on_toggle(Message::HighPassToggled),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .push(
                            row![
                                text("噪声门 (防漏麦)").size(12).color(th::TEXT_SECONDARY),
                                container("").width(Length::Fill),
                                checkbox(self.gate_enabled).on_toggle(Message::GateToggled),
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
                                .color(th::STATUS_DANGER),
                        )
                        .padding([7, 11])
                        .style(th::box_style(th::BG_POPOVER, th::STATUS_DANGER, 6.0))
                        .into()
                    } else {
                        let mut col =
                            column![text("输入设备").size(11).color(th::TEXT_MUTED)].spacing(3);
                        for dev in self.input_devices.iter().take(5) {
                            let active = self.selected_input.id == dev.id;
                            let mark = if active { "●" } else { "○" };
                            col = col.push(
                                button(
                                    row![
                                        text(&dev.label).size(12),
                                        container("").width(Length::Fill),
                                        text(mark).size(11).color(if active {
                                            th::STATUS_P2P
                                        } else {
                                            th::TEXT_MUTED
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
                                    .style(th::panel(th::BORDER_SUBTLE)),
                            )
                            .push(
                                text("发送音质（多码率共存）")
                                    .size(11)
                                    .color(th::TEXT_MUTED),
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
                                            th::STATUS_P2P,
                                            th::STATUS_P2P_SOFT,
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
                                        .color(th::TEXT_SECONDARY),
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
                                        .color(th::TEXT_SECONDARY),
                                    container("").width(Length::Fill),
                                    checkbox(self.ptt_enabled).on_toggle(Message::PttToggled),
                                ]
                                .align_y(Alignment::Center),
                            )
                            .push(
                                row![
                                    text(format!("输入音量  {}%", self.input_volume.round() as u32))
                                        .size(12)
                                        .color(th::TEXT_SECONDARY),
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
                                    .color(th::TEXT_MUTED),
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
                                .color(th::STATUS_DANGER),
                        )
                        .padding([7, 11])
                        .style(th::box_style(th::BG_POPOVER, th::STATUS_DANGER, 6.0))
                        .into()
                    } else {
                        let mut col =
                            column![text("输出设备").size(11).color(th::TEXT_MUTED)].spacing(3);
                        for dev in self.output_devices.iter().take(5) {
                            let active = self.selected_output.id == dev.id;
                            let mark = if active { "●" } else { "○" };
                            col = col.push(
                                button(
                                    row![
                                        text(&dev.label).size(12),
                                        container("").width(Length::Fill),
                                        text(mark).size(11).color(if active {
                                            th::STATUS_P2P
                                        } else {
                                            th::TEXT_MUTED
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
                                    .style(th::panel(th::BORDER_SUBTLE)),
                            )
                            .push(
                                row![
                                    text(format!("输出音量  {}%", self.output_volume.round() as u32))
                                        .size(12)
                                        .color(th::TEXT_SECONDARY),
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
                                    .color(th::TEXT_MUTED),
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
                            .color(th::TEXT_MUTED),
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
                            .style(th::panel(th::LINE_DIVIDER)),
                        button(text("删除频道").size(12).color(th::STATUS_DANGER))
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

        root
    }

    fn view_member_context_menu<'a>(&'a self, st: &'a MemberCtxState) -> Element<'a, Message> {
        let is_self = self.user.as_ref().map(|u| u.id.as_str()) == Some(st.user_id.as_str());
        let in_voice = st.channel_id.is_some();
        let gain = *self.peer_gains.get(&st.user_id).unwrap_or(&100.0);
        let is_local_muted = gain <= 0.01;

        let mut col = column![
            row![
                text(&st.display_name).size(13).color(th::TEXT_PRIMARY),
                container("").width(Length::Fill),
                text(if st.role.is_empty() {
                    "USER".to_string()
                } else {
                    st.role.to_uppercase()
                })
                .size(9)
                .color(th::TEXT_MUTED),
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
                        .style(th::panel(th::LINE_DIVIDER)),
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
                        .style(th::panel(th::LINE_DIVIDER)),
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
                                        th::STATUS_DANGER
                                    } else {
                                        th::TEXT_PRIMARY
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
                                        th::STATUS_DANGER
                                    } else {
                                        th::STATUS_P2P
                                    }),
                            ]
                            .align_y(Alignment::Center),
                            slider(0.0..=150.0, gain, move |v| {
                                Message::PeerGainChanged(uid_for_slider.clone(), v)
                            }),
                            text("0–150%，点击文字快速静音/恢复")
                                .size(9)
                                .color(th::TEXT_MUTED),
                        ]
                        .spacing(5),
                    )
                    .padding([8, 10])
                    .style(th::panel(th::BG_RECESSED)),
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
                            .style(th::panel(th::LINE_DIVIDER)),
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
                                text("MOD+").size(9).color(th::TEXT_MUTED),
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
                            text("MOD+").size(9).color(th::TEXT_MUTED),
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
                        .style(th::panel(th::LINE_DIVIDER)),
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
                            text("ADMIN").size(9).color(th::ACCENT_SFU),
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
                            text("封禁并移出").size(12).color(th::STATUS_DANGER),
                            container("").width(Length::Fill),
                            text("ADMIN").size(9).color(th::STATUS_DANGER),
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
                                .color(th::STATUS_DANGER),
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
                    .style(th::box_style(th::STATUS_DANGER_SOFT, th::STATUS_DANGER, 6.0)),
                );
            }
        }

        let menu_card = container(col).width(236).padding(8).style(th::popover_style);

        let mut panel_row = row![menu_card].spacing(8).align_y(Alignment::Start);
        if st.submenu == MemberCtxSubmenu::Move {
            if let Some(ch_id) = &st.channel_id {
                let mut sub = column![text("选择目标语音频道").size(10).color(th::TEXT_MUTED)].spacing(3);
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
            let mut sub = column![text("切换成员权限").size(10).color(th::TEXT_MUTED)].spacing(3);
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
                                .color(if active { th::STATUS_P2P } else { th::TEXT_MUTED }),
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
                .style(th::box_style(th::BG_INPUT, th::BORDER_SUBTLE, 6.0));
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
                            .color(th::TEXT_PRIMARY),
                        text(format!("{size_label} · {hint}"))
                            .size(10)
                            .color(th::TEXT_MUTED),
                    ]
                    .spacing(3),
                )
                .padding([10, 12])
                .max_width(220.0)
                .style(th::box_style(th::BG_SURFACE, th::BORDER_SUBTLE, 6.0));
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
                            .color(th::TEXT_PRIMARY),
                        text(size_label).size(10).color(th::TEXT_MUTED),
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
            .style(th::box_style(th::BG_SURFACE, th::BORDER_SUBTLE, 6.0))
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
                    .color(th::TEXT_PRIMARY),
                text(api_client::format_file_size(preview.attachment.size))
                    .size(11)
                    .color(th::TEXT_MUTED),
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
                    .color(th::STATUS_DANGER),
            )
            .padding([36, 48])
            .into()
        } else {
            container(text("正在加载原图...").size(13).color(th::TEXT_MUTED))
                .padding([36, 48])
                .into()
        };

        let card = mouse_area(
            container(column![header, body].spacing(12).align_x(Alignment::Center))
                .padding(16)
                .max_width(max_w + 32.0)
                .style(th::box_style(th::BG_SIDEBAR, th::BORDER_STRONG, 10.0)),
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
                text("修改成员昵称").size(15).color(th::TEXT_PRIMARY),
                text(format!("@{target_username}"))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::TEXT_MUTED),
            ]
            .spacing(2),
            text_input("新显示名称（1–48 字符）", input_val)
                .on_input(Message::EditMemberNickChanged)
                .on_submit(Message::SubmitEditMemberNick)
                .padding(10)
                .style(th::input_style),
            text("保存后将通过 WebSocket 实时同步刷新。")
                .size(11)
                .color(th::TEXT_MUTED),
        ]
        .spacing(12);
        if let Some(err) = &self.edit_nick_error {
            col = col.push(text(err).size(12).color(th::STATUS_DANGER));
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
                .style(th::box_style(th::BG_SIDEBAR, th::BORDER_STRONG, 10.0)),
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
                        th::TEXT_PRIMARY
                    } else {
                        th::TEXT_SECONDARY
                    }),
                    text("支持 Server SFU 与 EasyTier P2P 双模")
                        .size(10)
                        .color(th::TEXT_MUTED),
                ]
                .spacing(2),
                container("").width(Length::Fill),
                text(if is_voice { "●" } else { "○" })
                    .size(12)
                    .color(if is_voice {
                        th::STATUS_P2P
                    } else {
                        th::TEXT_MUTED
                    }),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 12])
        .style(th::btn_card_select(
            is_voice,
            th::STATUS_P2P,
            th::STATUS_P2P_SOFT,
        ))
        .on_press(Message::CreateChKindChanged("voice".to_string()));

        let text_card = button(
            row![
                column![
                    text("# 文字频道").size(13).color(if !is_voice {
                        th::TEXT_PRIMARY
                    } else {
                        th::TEXT_SECONDARY
                    }),
                    text("Markdown 聊天、附件上传与精华置顶")
                        .size(10)
                        .color(th::TEXT_MUTED),
                ]
                .spacing(2),
                container("").width(Length::Fill),
                text(if !is_voice { "●" } else { "○" })
                    .size(12)
                    .color(if !is_voice {
                        th::STATUS_P2P
                    } else {
                        th::TEXT_MUTED
                    }),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([10, 12])
        .style(th::btn_card_select(
            !is_voice,
            th::STATUS_P2P,
            th::STATUS_P2P_SOFT,
        ))
        .on_press(Message::CreateChKindChanged("text".to_string()));

        let mut form = column![
            row![
                text("创建频道").size(16).color(th::TEXT_PRIMARY),
                container("").width(Length::Fill),
                button(text("×").size(16))
                    .padding([2, 8])
                    .style(th::btn_secondary(false))
                    .on_press(Message::CloseCreateChannel),
            ]
            .align_y(Alignment::Center),
            text("频道类型").size(11).color(th::TEXT_MUTED),
            voice_card,
            text_card,
            text("频道名称（1–64 字符）").size(11).color(th::TEXT_MUTED),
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
                                th::STATUS_P2P,
                                th::STATUS_P2P_SOFT
                            ))
                            .on_press(Message::CreateChModeChanged("auto".to_string())),
                        button(text("server SFU").size(11))
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_card_select(
                                self.create_ch_mode == "server",
                                th::ACCENT_SFU,
                                th::ACCENT_SFU_SOFT
                            ))
                            .on_press(Message::CreateChModeChanged("server".to_string())),
                        button(text("p2p 直连").size(11))
                            .width(Length::Fill)
                            .padding([6, 8])
                            .style(th::btn_card_select(
                                self.create_ch_mode == "p2p",
                                th::STATUS_P2P,
                                th::STATUS_P2P_SOFT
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
                                    th::STATUS_P2P,
                                    th::STATUS_P2P_SOFT
                                ))
                                .on_press(Message::CreateChAudioChanged("low".to_string())),
                            button(text("标准 64k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "voice",
                                    th::STATUS_P2P,
                                    th::STATUS_P2P_SOFT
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
                                    th::ACCENT_SFU,
                                    th::ACCENT_SFU_SOFT
                                ))
                                .on_press(Message::CreateChAudioChanged("high".to_string())),
                            button(text("音乐 128k").size(11))
                                .width(Length::Fill)
                                .padding([6, 8])
                                .style(th::btn_card_select(
                                    self.create_ch_audio == "music",
                                    th::ACCENT_SFU,
                                    th::ACCENT_SFU_SOFT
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
                        .color(th::TEXT_MUTED),
                        container("").width(Length::Fill),
                        text(if p2p_disabled {
                            format!("P2P 上限: {} 人 (已禁用)", self.create_ch_p2p_max)
                        } else {
                            format!("P2P 上限: {} 人", self.create_ch_p2p_max)
                        })
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(if p2p_disabled {
                            th::TEXT_DISABLED
                        } else {
                            th::ACCENT_SFU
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
            form = form.push(text(err).size(12).color(th::STATUS_DANGER));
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
                .style(th::box_style(th::BG_SIDEBAR, th::BORDER_SUBTLE, 12.0)),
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
                .color(th::TEXT_MUTED),
            text(&ch.name).size(15).color(th::TEXT_PRIMARY),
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
                .style(th::panel(th::LINE_DIVIDER)),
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
                            .color(th::STATUS_DANGER),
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
                .style(th::box_style(th::STATUS_DANGER_SOFT, th::STATUS_DANGER, 8.0)),
            );
        }

        nav = nav.push(container("").height(Length::Fill)).push(
            container(
                column![
                    text("实时同步提示").size(11).color(th::TEXT_SECONDARY),
                    text(if is_voice {
                        "切换传输模式将重新评估全房链路并下发 transport.switch；密码变更仅影响新加入成员。"
                    } else {
                        "频道名称与排序将实时同步至所有在线客户端。"
                    })
                    .size(10)
                    .color(th::TEXT_MUTED),
                ]
                .spacing(4),
            )
            .width(Length::Fill)
            .padding(10)
            .style(th::box_style(th::BG_RECESSED, th::BORDER_SUBTLE, 8.0)),
        );

        let right_head = row![
            column![
                text(if self.edit_ch_tab == ChannelSettingsTab::Overview {
                    "频道概况"
                } else {
                    "传输与音质"
                })
                .size(17)
                .color(th::TEXT_PRIMARY),
                text("仅管理员（owner / admin）可修改 · 实时同步至全端")
                    .size(11)
                    .color(th::TEXT_MUTED),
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
                            text("频道名称（1–64 字符）").size(12).color(th::TEXT_MUTED),
                            text_input("频道名称", &self.edit_ch_name)
                                .on_input(Message::EditChNameChanged)
                                .padding(10)
                                .style(th::input_style),
                        ]
                        .width(Length::Fill)
                        .spacing(6),
                        column![
                            text("排序权重").size(12).color(th::TEXT_MUTED),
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
                    .push(text("隐私").size(12).color(th::TEXT_MUTED))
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
                                    .color(th::TEXT_PRIMARY),
                                    text("开启后设置密码，仅影响新加入成员，不会踢出房内成员")
                                        .size(11)
                                        .color(th::TEXT_MUTED),
                                ]
                                .spacing(2),
                                container("").width(Length::Fill),
                                pwd_right,
                            ]
                            .align_y(Alignment::Center),
                        )
                        .width(Length::Fill)
                        .padding([14, 16])
                        .style(th::box_style(th::BG_RECESSED, th::BORDER_SUBTLE, 8.0)),
                    )
                    .push(
                        text("传输模式（transportMode）")
                            .size(12)
                            .color(th::TEXT_MUTED),
                    )
                    .push(
                        row![
                            button(
                                column![
                                    text("auto · 智能双模").size(12),
                                    text("原生端直连，大房回退 SFU")
                                        .size(10)
                                        .color(th::TEXT_MUTED),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "auto",
                                th::STATUS_P2P,
                                th::STATUS_P2P_SOFT,
                            ))
                            .on_press(Message::EditChModeChanged("auto".to_string())),
                            button(
                                column![
                                    text("server · 强制 SFU").size(12),
                                    text("服务器转发，隐藏公网 IP")
                                        .size(10)
                                        .color(th::TEXT_MUTED),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "server",
                                th::ACCENT_SFU,
                                th::ACCENT_SFU_SOFT,
                            ))
                            .on_press(Message::EditChModeChanged("server".to_string())),
                            button(
                                column![
                                    text("p2p · 优先直连").size(12),
                                    text("EasyTier P2P 最低延迟")
                                        .size(10)
                                        .color(th::TEXT_MUTED),
                                ]
                                .spacing(3),
                            )
                            .width(Length::Fill)
                            .padding([10, 12])
                            .style(th::btn_card_select(
                                self.edit_ch_mode == "p2p",
                                th::STATUS_P2P,
                                th::STATUS_P2P_SOFT,
                            ))
                            .on_press(Message::EditChModeChanged("p2p".to_string())),
                        ]
                        .spacing(10),
                    )
                    .push(
                        row![
                            column![
                                row![
                                    text("频道最大人数").size(12).color(th::TEXT_MUTED),
                                    container("").width(Length::Fill),
                                    text(if self.edit_ch_limit == 0 {
                                        "0 人（不限）".to_string()
                                    } else {
                                        format!("{} 人", self.edit_ch_limit)
                                    })
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::STATUS_P2P),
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
                                        th::TEXT_DISABLED
                                    } else {
                                        th::TEXT_MUTED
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
                                        th::TEXT_DISABLED
                                    } else {
                                        th::ACCENT_SFU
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
                            .color(th::TEXT_MUTED),
                    )
                    .push(
                        column![
                            row![
                                button(
                                    column![
                                        text("Low · 省流 32k").size(12),
                                        text("40ms 打包减半包头，热点/弱网省流")
                                            .size(10)
                                            .color(th::TEXT_MUTED),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "low",
                                    th::STATUS_P2P,
                                    th::STATUS_P2P_SOFT,
                                ))
                                .on_press(Message::EditChAudioChanged("low".to_string())),
                                button(
                                    column![
                                        text("Voice · 标准人声 64k").size(12),
                                        text("默认推荐，启用降噪与噪声门")
                                            .size(10)
                                            .color(th::TEXT_MUTED),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "voice",
                                    th::STATUS_P2P,
                                    th::STATUS_P2P_SOFT,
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
                                            .color(th::TEXT_MUTED),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "high",
                                    th::ACCENT_SFU,
                                    th::ACCENT_SFU_SOFT,
                                ))
                                .on_press(Message::EditChAudioChanged("high".to_string())),
                                button(
                                    column![
                                        text("Music · 高保真音乐 128k").size(12),
                                        text("自动旁路降噪，保留音乐细节")
                                            .size(10)
                                            .color(th::TEXT_MUTED),
                                    ]
                                    .spacing(2),
                                )
                                .width(Length::Fill)
                                .padding([10, 12])
                                .style(th::btn_card_select(
                                    self.edit_ch_audio == "music",
                                    th::ACCENT_SFU,
                                    th::ACCENT_SFU_SOFT,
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
            content = content.push(text(err).size(12).color(th::STATUS_DANGER));
        }

        let mut right_col = column![right_head, scrollable(content).height(Length::Fill)].spacing(16);
        if dirty {
            right_col = right_col.push(
                container(
                    row![
                        text("● 检测到未保存的频道配置更改")
                            .size(12)
                            .color(th::STATUS_RELAY),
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
                .style(th::box_style(th::BG_POPOVER, th::BORDER_STRONG, 10.0)),
            );
        }

        let shell = mouse_area(
            container(
                row![
                    container(nav)
                        .width(232)
                        .height(Length::Fill)
                        .padding([20, 14])
                        .style(th::panel(th::BG_SIDEBAR)),
                    container(right_col)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .padding([22, 28])
                        .style(th::panel(th::BG_MAIN)),
                ]
                .height(Length::Fill),
            )
            .width(920)
            .height(600)
            .style(th::box_style(th::BG_MAIN, th::BORDER_SUBTLE, 16.0)),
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
                .color(th::TEXT_PRIMARY),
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
                .color(th::TEXT_MUTED),
        ]
        .spacing(12);

        if let Some(err) = &self.edit_ch_pwd_error {
            col = col.push(text(err).size(12).color(th::STATUS_DANGER));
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
                .style(th::box_style(th::BG_SIDEBAR, th::BORDER_STRONG, 10.0)),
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
                text("删除频道").size(16).color(th::STATUS_DANGER),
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
            .color(th::TEXT_SECONDARY),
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
                .style(th::box_style(th::BG_SIDEBAR, th::STATUS_DANGER, 10.0)),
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
                .color(th::TEXT_PRIMARY),
            text_input("请输入频道访问密码", &self.join_pwd_input)
                .secure(true)
                .on_input(Message::JoinPwdInputChanged)
                .on_submit(Message::SubmitJoinWithPwd)
                .padding(10)
                .style(th::input_style),
        ]
        .spacing(12);
        if let Some(err) = &self.join_pwd_error {
            col = col.push(text(err).size(12).color(th::STATUS_DANGER));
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
                .style(th::box_style(th::BG_SIDEBAR, th::BORDER_STRONG, 10.0)),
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
        let ch_title = match self.center_tab {
            CenterTab::Settings => "客户端设置",
            CenterTab::GameLan => "虚拟局域网联机 (TUN)",
            _ => active_ch.map(|c| c.name.as_str()).unwrap_or("请选择频道"),
        };
        let active_members = self
            .active_channel_id
            .as_deref()
            .and_then(|id| self.voice_states.get(id))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let mut head_left = row![text(ch_title).size(16).color(th::TEXT_PRIMARY)]
            .spacing(10)
            .align_y(Alignment::Center);

        if matches!(self.center_tab, CenterTab::Voice | CenterTab::Topo) {
            if let Some(ch) = active_ch {
                if ch.kind == "voice" {
                    head_left = head_left.push(pill_mono(
                        format!("{} 人", active_members.len()),
                        th::STATUS_P2P_SOFT,
                        th::STATUS_P2P,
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
            CenterTab::Voice | CenterTab::Topo => {
                let is_voice_ch = active_ch.map(|c| c.kind == "voice").unwrap_or(false);
                if self.is_admin() {
                    if let Some(ch) = active_ch {
                        header_actions = header_actions.push(
                            button(text("⚙ 频道设置").size(12))
                                .padding([6, 10])
                                .style(th::btn_secondary(false))
                                .on_press(Message::OpenEditChannel(ch.id.clone())),
                        );
                    }
                }
                if is_voice_ch {
                    header_actions = header_actions
                        .push(
                            button(text("语音与聊天").size(12))
                                .padding([6, 10])
                                .style(th::btn_secondary(self.center_tab == CenterTab::Voice))
                                .on_press(Message::CenterTabChanged(CenterTab::Voice)),
                        )
                        .push(
                            button(text("连接拓扑").size(12))
                                .padding([6, 10])
                                .style(th::btn_secondary(self.center_tab == CenterTab::Topo))
                                .on_press(Message::CenterTabChanged(CenterTab::Topo)),
                        );
                }
            }
        }

        let header = container(
            row![head_left, container("").width(Length::Fill), header_actions]
                .align_y(Alignment::Center),
        )
        .padding([12, 18])
        .width(Length::Fill)
        .style(th::box_style(th::BG_MAIN, th::BORDER_SUBTLE, 0.0));

        let mut body = column![header].height(Length::Fill).width(Length::Fill);

        if let Some(n) = &self.notice {
            body = body.push(
                container(
                    container(
                        row![
                            text(n).size(12).color(th::ACCENT_SFU),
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
                    .style(th::box_style(th::ACCENT_SFU_SOFT, th::ACCENT_SFU, 8.0)),
                )
                .padding([10, 18]),
            );
        }

        match self.center_tab {
            CenterTab::Voice => {
                if active_ch.map(|c| c.kind == "voice").unwrap_or(false) {
                    let mut tile_row = row![].spacing(10);
                    if active_members.is_empty() {
                        tile_row = tile_row.push(
                            text("当前房间暂无成员，双击左侧语音频道即可加入。")
                                .size(12)
                                .color(th::TEXT_MUTED),
                        );
                    } else {
                        for m in active_members {
                            let speaking = self.is_member_speaking(&m.user_id);
                            let av: String = m.display_name.chars().take(2).collect();
                            let gain_pct = *self.peer_gains.get(&m.user_id).unwrap_or(&100.0) as u32;
                            let bitrate_seg = m
                                .audio_bitrate_kbps
                                .map(|k| format!(" · {k}k"))
                                .unwrap_or_default();
                            let status_txt = if m.server_muted {
                                format!("服务端禁言{bitrate_seg}")
                            } else if m.muted {
                                format!("已静音{bitrate_seg}")
                            } else if speaking {
                                format!("说话中{bitrate_seg}")
                            } else {
                                format!("{}{bitrate_seg} · {}%", m.platform, gain_pct)
                            };

                            let active_ch_id_str = self.active_channel_id.clone().unwrap_or_default();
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

                            tile_row = tile_row.push(
                                mouse_area(
                                    container(
                                        column![
                                            container(
                                                text(av.to_uppercase())
                                                    .size(16)
                                                    .color(th::TEXT_PRIMARY)
                                            )
                                            .width(44)
                                            .height(44)
                                            .align_x(Alignment::Center)
                                            .align_y(Alignment::Center)
                                            .style(th::box_style(
                                                th::BG_ELEVATED,
                                                if speaking {
                                                    th::STATUS_P2P
                                                } else if tile_hovered {
                                                    th::BORDER_STRONG
                                                } else {
                                                    th::BORDER_SUBTLE
                                                },
                                                99.0,
                                            )),
                                            text(&m.display_name).size(13).color(th::TEXT_PRIMARY),
                                            text(status_txt)
                                                .size(11)
                                                .font(th::MONO_FONT)
                                                .color(
                                                    if m.muted || m.server_muted {
                                                        th::STATUS_DANGER
                                                    } else if speaking {
                                                        th::STATUS_P2P
                                                    } else if tile_hovered {
                                                        th::TEXT_SECONDARY
                                                    } else {
                                                        th::TEXT_MUTED
                                                    }
                                                ),
                                        ]
                                        .spacing(6)
                                        .align_x(Alignment::Center),
                                    )
                                    .padding(14)
                                    .width(132)
                                    .style(th::box_style(
                                        if tile_hovered {
                                            th::BG_SURFACE
                                        } else {
                                            th::BG_SIDEBAR
                                        },
                                        if speaking {
                                            th::STATUS_P2P
                                        } else if tile_hovered {
                                            th::BORDER_STRONG
                                        } else {
                                            th::BORDER_SUBTLE
                                        },
                                        8.0,
                                    )),
                                )
                                .interaction(mouse::Interaction::Pointer)
                                .on_enter(Message::MemberHoverEnter(
                                    active_ch_id_str.clone(),
                                    m.user_id.clone(),
                                ))
                                .on_exit(Message::MemberHoverExit(
                                    active_ch_id_str,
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
                    }

                    body = body.push(
                        container(
                            column![
                                text("实时语音成员").size(11).color(th::TEXT_MUTED),
                                scrollable(tile_row).direction(scrollable::Direction::Horizontal(
                                    scrollable::Scrollbar::default(),
                                )),
                            ]
                            .spacing(10),
                        )
                        .padding([14, 18])
                        .width(Length::Fill)
                        .style(th::box_style(th::BG_MAIN, th::BORDER_SUBTLE, 0.0)),
                    );
                }

                let msgs = self
                    .active_channel_id
                    .as_deref()
                    .and_then(|id| self.messages.get(id))
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);

                let mut msg_col = column![].spacing(12);
                if msgs.is_empty() {
                    msg_col = msg_col.push(
                        text("还没有消息，发第一条消息打个招呼吧。")
                            .size(12)
                            .color(th::TEXT_MUTED),
                    );
                } else {
                    for m in msgs {
                        let av: String = m.author_display_name.chars().take(2).collect();
                        let mut msg_body = column![
                            row![
                                text(&m.author_display_name)
                                    .size(13)
                                    .color(th::TEXT_PRIMARY),
                                text(&m.created_at).size(10).color(th::TEXT_MUTED),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(4);
                        if !m.content.is_empty() {
                            msg_body =
                                msg_body.push(text(&m.content).size(13).color(th::TEXT_SECONDARY));
                        }
                        if !m.attachments.is_empty() {
                            let mut att_col = column![].spacing(6);
                            for att in &m.attachments {
                                att_col = att_col.push(self.view_message_attachment(att));
                            }
                            msg_body = msg_body.push(att_col);
                        }
                        msg_col = msg_col.push(
                            row![
                                container(text(av.to_uppercase()).size(12).color(th::TEXT_PRIMARY))
                                    .width(32)
                                    .height(32)
                                    .align_x(Alignment::Center)
                                    .align_y(Alignment::Center)
                                    .style(th::box_style(th::BG_ELEVATED, th::BORDER_SUBTLE, 99.0)),
                                msg_body,
                            ]
                            .spacing(10),
                        );
                    }
                }

                body = body.push(
                    scrollable(container(msg_col).padding([14, 18])).height(Length::Fill),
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
                                ("上传中...", th::STATUS_RELAY)
                            } else if item.error.is_some() {
                                ("上传失败", th::STATUS_DANGER)
                            } else {
                                ("已就绪", th::STATUS_P2P)
                            };
                            let display_name = truncate_label(&item.filename, 26);
                            let size_label = api_client::format_file_size(item.size);
                            strip_row = strip_row.push(
                                container(
                                    row![
                                        column![
                                            text(display_name)
                                                .size(12)
                                                .color(th::TEXT_PRIMARY),
                                            row![
                                                text(size_label)
                                                    .size(10)
                                                    .color(th::TEXT_MUTED),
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
                                .style(th::box_style(th::BG_SURFACE, th::BORDER_SUBTLE, 6.0)),
                            );
                        }
                        composer_col = composer_col.push(
                            scrollable(strip_row).direction(scrollable::Direction::Horizontal(
                                scrollable::Scrollbar::default(),
                            )),
                        );
                    }
                }

                composer_col = composer_col.push(
                    row![
                        button(text("+ 附件").size(12))
                            .padding([10, 12])
                            .style(th::btn_secondary(false))
                            .on_press(Message::PickAttachments),
                        text_input(&format!("发送消息到 {ch_title} ..."), &self.chat_draft)
                            .id(self.chat_input_id.clone())
                            .on_input(Message::ChatDraftChanged)
                            .on_submit(Message::SendMessage)
                            .padding(10)
                            .size(13)
                            .style(th::input_style),
                        button(text("发送").size(13))
                            .padding([10, 18])
                            .style(th::btn_primary)
                            .on_press(Message::SendMessage),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                );

                body = body.push(
                    container(composer_col)
                        .padding([12, 18])
                        .width(Length::Fill)
                        .style(th::box_style(th::BG_MAIN, th::BORDER_SUBTLE, 0.0)),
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

                // Visual node-link topology card
                let local_node = container(
                    column![
                        pill("本机节点", th::STATUS_P2P_SOFT, th::STATUS_P2P),
                        text(my_name).size(14).color(th::TEXT_PRIMARY),
                        text("Desktop · Native Rust").size(11).color(th::TEXT_MUTED),
                        text(format!(
                            "虚拟 IP: {}",
                            self.sidecar_status.virtual_ipv4.as_deref().unwrap_or("—")
                        ))
                        .size(11)
                        .font(th::MONO_FONT)
                        .color(th::TEXT_SECONDARY),
                    ]
                    .spacing(5),
                )
                .padding(14)
                .width(176)
                .style(th::box_style(th::BG_INPUT, th::STATUS_P2P, 8.0));

                let mut peer_links_col = column![].spacing(8);
                let peer_members: Vec<&VoiceMemberState> = active_members
                    .iter()
                    .filter(|m| m.user_id != my_id)
                    .collect();

                if peer_members.is_empty() {
                    peer_links_col = peer_links_col.push(
                        container(
                            row![
                                text("──────▶").size(12).color(tr_fg),
                                pill_mono(format!("{tr_label} · RTT {rtt_text}"), tr_bg, tr_fg),
                                text("当前频道暂无其他在线成员").size(12).color(th::TEXT_MUTED),
                            ]
                            .spacing(10)
                            .align_y(Alignment::Center),
                        )
                        .padding(12)
                        .width(Length::Fill)
                        .style(th::box_style(th::BG_INPUT, th::BORDER_SUBTLE, 8.0)),
                    );
                } else {
                    for m in peer_members {
                        let m_tr = if !m.active_transport.is_empty() {
                            m.active_transport.as_str()
                        } else {
                            self.active_transport.as_str()
                        };
                        let (m_label, m_fg, m_bg) = match m_tr {
                            "p2p_direct" | "p2p" => {
                                ("P2P 直连", th::STATUS_P2P, th::STATUS_P2P_SOFT)
                            }
                            "p2p_relayed" => {
                                ("EasyTier 中继", th::STATUS_RELAY, th::STATUS_RELAY_SOFT)
                            }
                            _ => ("Server SFU", th::ACCENT_SFU, th::ACCENT_SFU_SOFT),
                        };
                        let m_rtt = m
                            .rtt_ms
                            .or(self.active_rtt_ms)
                            .map(|r| format!("{r} ms"))
                            .unwrap_or_else(|| "—".to_string());
                        peer_links_col = peer_links_col.push(
                            row![
                                container(
                                    column![
                                        text("──────").size(11).color(m_fg),
                                        pill_mono(format!("{m_label} · {m_rtt}"), m_bg, m_fg),
                                    ]
                                    .spacing(2)
                                    .align_x(Alignment::Center),
                                )
                                .width(150)
                                .align_x(Alignment::Center),
                                container(
                                    row![
                                        column![
                                            text(&m.display_name).size(13).color(th::TEXT_PRIMARY),
                                            text(format!(
                                                "平台: {} · {}{}",
                                                if m.platform.is_empty() {
                                                    "unknown"
                                                } else {
                                                    &m.platform
                                                },
                                                if m.muted || m.server_muted {
                                                    "已静音"
                                                } else {
                                                    "在线"
                                                },
                                                m.audio_bitrate_kbps
                                                    .map(|k| format!(" · {k}k"))
                                                    .unwrap_or_default()
                                            ))
                                            .size(11)
                                            .font(th::MONO_FONT)
                                            .color(th::TEXT_MUTED),
                                        ]
                                        .spacing(2),
                                        container("").width(Length::Fill),
                                        pill_mono(m_rtt, m_bg, m_fg),
                                    ]
                                    .align_y(Alignment::Center),
                                )
                                .padding([10, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::BG_INPUT, m_fg, 8.0)),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        );
                    }
                }

                let topo_card = container(
                    column![
                        row![
                            text("实时节点与链路拓扑").size(15).color(th::TEXT_PRIMARY),
                            container("").width(Length::Fill),
                            pill_mono(format!("{tr_label} · RTT {rtt_text}"), tr_bg, tr_fg),
                        ]
                        .align_y(Alignment::Center),
                        row![local_node, peer_links_col]
                            .spacing(12)
                            .align_y(Alignment::Center),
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
                        .color(th::TEXT_MUTED),
                    ]
                    .spacing(12),
                )
                .padding(18)
                .width(Length::Fill)
                .style(th::card_style(th::BORDER_SUBTLE));

                let mesh_card = container(
                    column![
                        row![
                            text("EasyTier Mesh 实时状态")
                                .size(15)
                                .color(th::TEXT_PRIMARY),
                            container("").width(Length::Fill),
                            pill(
                                if self.sidecar_status.running {
                                    "Sidecar 运行中"
                                } else {
                                    "未启动"
                                },
                                if self.sidecar_status.running {
                                    th::STATUS_P2P_SOFT
                                } else {
                                    th::BG_ELEVATED
                                },
                                if self.sidecar_status.running {
                                    th::STATUS_P2P
                                } else {
                                    th::TEXT_MUTED
                                },
                            ),
                        ]
                        .align_y(Alignment::Center),
                        text(format!(
                            "隔离网络：{}",
                            self.sidecar_status
                                .active_network
                                .as_deref()
                                .unwrap_or("—")
                        ))
                        .size(12)
                        .color(th::TEXT_SECONDARY),
                        text(format!(
                            "本机虚拟 IP：{}",
                            self.sidecar_status.virtual_ipv4.as_deref().unwrap_or("—")
                        ))
                        .size(12)
                        .font(th::MONO_FONT)
                        .color(th::TEXT_SECONDARY),
                        text(format!(
                            "Sidecar 路径：{}（{}）",
                            self.sidecar_status.sidecar_path,
                            if self.sidecar_status.sidecar_available {
                                "已就绪"
                            } else {
                                "未找到"
                            }
                        ))
                        .size(12)
                        .color(th::TEXT_SECONDARY),
                        text(format!(
                            "TUN 模式：{}",
                            if self.sidecar_status.enable_tun {
                                "已开启（游戏联机）"
                            } else {
                                "关闭（纯用户态语音）"
                            }
                        ))
                        .size(12)
                        .color(th::TEXT_SECONDARY),
                        row![
                            button(text("刷新状态").size(12))
                                .padding([7, 14])
                                .style(th::btn_secondary(false))
                                .on_press(Message::RefreshSidecar),
                            button(text("停止 Sidecar").size(12))
                                .padding([7, 14])
                                .style(th::btn_danger)
                                .on_press_maybe(if self.sidecar_status.running {
                                    Some(Message::StopSidecar)
                                } else {
                                    None
                                }),
                        ]
                        .spacing(8),
                    ]
                    .spacing(8),
                )
                .padding(18)
                .width(Length::Fill)
                .style(th::card_style(th::BORDER_SUBTLE));

                let dsp_card = container(
                    column![
                        row![
                            text("原生 Rust 降噪引擎（cpal WASAPI）")
                                .size(15)
                                .color(th::TEXT_PRIMARY),
                            container("").width(Length::Fill),
                            pill_mono(
                                format!(
                                    "{} · {}kHz",
                                    dsp.default_backend.to_uppercase(),
                                    dsp.sample_rate_hz / 1000
                                ),
                                th::STATUS_P2P_SOFT,
                                th::STATUS_P2P,
                            ),
                        ]
                        .align_y(Alignment::Center),
                        text(format!("可用后端：{}", dsp.backends.join(", ")))
                            .size(12)
                            .color(th::TEXT_SECONDARY),
                        text(format!(
                            "处理帧长：{} samples (10ms) · 零 WebView 沙箱 · Opus LowDelay/Audio",
                            dsp.frame_samples
                        ))
                        .size(12)
                        .color(th::TEXT_SECONDARY),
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
                        .color(th::ACCENT_SFU),
                    ]
                    .spacing(8),
                )
                .padding(18)
                .width(Length::Fill)
                .style(th::card_style(th::BORDER_SUBTLE));

                body = body.push(
                    scrollable(
                        container(column![topo_card, mesh_card, dsp_card].spacing(14)).padding(20),
                    )
                    .height(Length::Fill),
                );
            }

            CenterTab::GameLan => {
                let mut gl_col = column![
                    row![
                        column![
                            text("游戏局域网联机（EasyTier TUN）")
                                .size(15)
                                .color(th::TEXT_PRIMARY),
                            text("按当前语音频道自动隔离虚拟网，仅桌面 / 移动端开放。")
                                .size(12)
                                .color(th::TEXT_SECONDARY),
                        ]
                        .spacing(3),
                        container("").width(Length::Fill),
                        button(text("获取当前频道联机票据").size(12))
                            .padding([8, 14])
                            .style(th::btn_p2p)
                            .on_press(Message::JoinGameLan),
                    ]
                    .align_y(Alignment::Center),
                ]
                .spacing(12);

                if !self.game_msg.is_empty() {
                    gl_col = gl_col.push(
                        container(text(&self.game_msg).size(12).color(th::ACCENT_SFU))
                            .padding(10)
                            .width(Length::Fill)
                            .style(th::box_style(th::ACCENT_SFU_SOFT, th::ACCENT_SFU, 8.0)),
                    );
                }

                if let Some(t) = &self.game_ticket {
                    gl_col = gl_col.push(
                        container(
                            column![
                                text(format!("networkName: {}", t.network_name))
                                    .size(12)
                                    .font(th::MONO_FONT)
                                    .color(th::TEXT_SECONDARY),
                                text(format!("virtualIpv4: {}", t.virtual_ipv4))
                                    .size(12)
                                    .font(th::MONO_FONT)
                                    .color(th::TEXT_SECONDARY),
                                text(format!("kcpProxy: {} | mtu: {}", t.kcp_proxy, t.mtu))
                                    .size(12)
                                    .font(th::MONO_FONT)
                                    .color(th::TEXT_SECONDARY),
                                row![
                                    button(text("启动联机 TUN").size(12))
                                        .padding([7, 14])
                                        .style(th::btn_p2p)
                                        .on_press(Message::StartGameLanTun),
                                    button(text("预览 easytier.toml").size(12))
                                        .padding([7, 14])
                                        .style(th::btn_secondary(false))
                                        .on_press(Message::ExportGameLanToml),
                                ]
                                .spacing(8),
                            ]
                            .spacing(6),
                        )
                        .padding(14)
                        .width(Length::Fill)
                        .style(th::box_style(th::BG_RAIL, th::BORDER_SUBTLE, 8.0)),
                    );
                }

                if !self.game_toml.is_empty() {
                    gl_col = gl_col.push(
                        container(
                            text(&self.game_toml)
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::TEXT_PRIMARY),
                        )
                            .padding(12)
                            .width(Length::Fill)
                            .style(th::box_style(th::BG_RAIL, th::BORDER_SUBTLE, 8.0)),
                    );
                }

                body = body.push(
                    scrollable(
                        container(
                            container(gl_col)
                                .padding(18)
                                .style(th::card_style(th::BORDER_SUBTLE)),
                        )
                        .padding(20),
                    )
                    .height(Length::Fill),
                );
            }

            CenterTab::Settings => {
                let sub_tabs = row![
                    button(text("语音与音频").size(12))
                        .padding([7, 12])
                        .style(th::btn_nav_tab(self.settings_tab == SettingsTab::Audio, false))
                        .on_press(Message::SettingsTabChanged(SettingsTab::Audio)),
                    button(text("按键说话与窗口").size(12))
                        .padding([7, 12])
                        .style(th::btn_nav_tab(
                            self.settings_tab == SettingsTab::PttWindow,
                            false
                        ))
                        .on_press(Message::SettingsTabChanged(SettingsTab::PttWindow)),
                    button(text("游戏悬浮窗").size(12))
                        .padding([7, 12])
                        .style(th::btn_nav_tab(
                            self.settings_tab == SettingsTab::Overlay,
                            false
                        ))
                        .on_press(Message::SettingsTabChanged(SettingsTab::Overlay)),
                    button(text("服务器实例").size(12))
                        .padding([7, 12])
                        .style(th::btn_nav_tab(
                            self.settings_tab == SettingsTab::Servers,
                            false
                        ))
                        .on_press(Message::SettingsTabChanged(SettingsTab::Servers)),
                    button(text("关于与 LGPL-3.0").size(12))
                        .padding([7, 12])
                        .style(th::btn_nav_tab(self.settings_tab == SettingsTab::About, false))
                        .on_press(Message::SettingsTabChanged(SettingsTab::About)),
                    container("").width(Length::Fill),
                    button(text("退出登录").size(12))
                        .padding([6, 14])
                        .style(th::btn_danger)
                        .on_press(Message::Logout),
                ]
                .spacing(6)
                .align_y(Alignment::Center);

                let tab_content: Element<'_, Message> = match self.settings_tab {
                    SettingsTab::Audio => {
                        let mut meter = row![].spacing(3);
                        let lvl = self.native_metrics.rms_level;
                        for i in 0..18 {
                            let active = lvl * 18.0 > i as f32;
                            let bar_color = if active {
                                if i > 13 {
                                    th::STATUS_RELAY
                                } else {
                                    th::STATUS_P2P
                                }
                            } else {
                                th::BG_SURFACE
                            };
                            meter = meter.push(
                                container("")
                                    .width(Length::Fill)
                                    .height(10)
                                    .style(th::box_style(bar_color, bar_color, 2.0)),
                            );
                        }

                        let devices_card = container(
                            column![
                                row![
                                    text("原生音频设备（WASAPI）")
                                        .size(15)
                                        .color(th::TEXT_PRIMARY),
                                    container("").width(Length::Fill),
                                    button(text("刷新设备").size(11))
                                        .padding([4, 10])
                                        .style(th::btn_secondary(false))
                                        .on_press(Message::RefreshAudioDevices),
                                ]
                                .align_y(Alignment::Center),
                                row![
                                    column![
                                        text("输入设备（麦克风）").size(11).color(th::TEXT_MUTED),
                                        pick_list(
                                            self.input_devices.as_slice(),
                                            Some(&self.selected_input),
                                            Message::InputDeviceSelected,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill),
                                    ]
                                    .width(Length::Fill)
                                    .spacing(4),
                                    column![
                                        text("输出设备（扬声器）").size(11).color(th::TEXT_MUTED),
                                        pick_list(
                                            self.output_devices.as_slice(),
                                            Some(&self.selected_output),
                                            Message::OutputDeviceSelected,
                                        )
                                        .text_size(12)
                                        .width(Length::Fill),
                                    ]
                                    .width(Length::Fill)
                                    .spacing(4),
                                ]
                                .spacing(14),
                                row![
                                    text("原生降噪回环试听").size(12).color(th::TEXT_SECONDARY),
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
                                .color(th::TEXT_MUTED),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::BORDER_SUBTLE));

                        let mut dsp_col = column![
                            text("AI 降噪与音频处理").size(15).color(th::TEXT_PRIMARY),
                            column![
                                text("降噪模式（实时热切）").size(11).color(th::TEXT_MUTED),
                                pick_list(
                                    UiNoiseOption::ALL.as_slice(),
                                    Some(self.noise_mode),
                                    Message::NoiseModeChanged,
                                )
                                .text_size(12)
                                .width(Length::Fill),
                            ]
                            .spacing(4),
                            checkbox(self.high_pass_on)
                                .label("80Hz 低切高通（抗喷麦）")
                                .on_toggle(Message::HighPassToggled)
                                .text_size(12),
                            checkbox(self.gate_enabled)
                                .label("VAD 噪声门（防键盘漏麦）")
                                .on_toggle(Message::GateToggled)
                                .text_size(12),
                        ]
                        .spacing(10);

                        if self.gate_enabled {
                            dsp_col = dsp_col.push(
                                column![
                                    row![
                                        text("VAD 门限阈值").size(11).color(th::TEXT_MUTED),
                                        container("").width(Length::Fill),
                                        text(format!(
                                            "{}%",
                                            (self.vad_threshold * 100.0).round() as u32
                                        ))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::ACCENT_SFU),
                                    ],
                                    slider(
                                        0.05..=0.85,
                                        self.vad_threshold,
                                        Message::VadThresholdChanged
                                    )
                                    .step(0.05_f32),
                                ]
                                .spacing(4),
                            );
                        }

                        let dsp_card = container(dsp_col)
                            .padding(18)
                            .width(Length::Fill)
                            .style(th::card_style(th::BORDER_SUBTLE));

                        let bitrate_card = container(
                            column![
                                text("发送音质与自适应码率")
                                    .size(15)
                                    .color(th::TEXT_PRIMARY),
                                pick_list(
                                    UserBitratePref::ALL.as_slice(),
                                    Some(self.send_bitrate_pref),
                                    Message::SendBitratePrefChanged,
                                )
                                .text_size(12)
                                .width(Length::Fill),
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
                                    th::STATUS_RELAY
                                } else {
                                    th::TEXT_MUTED
                                }),
                                checkbox(self.adaptive_bitrate)
                                    .label("弱网自动降码率（高 RTT / 丢包）")
                                    .on_toggle(Message::AdaptiveBitrateToggled)
                                    .text_size(12),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::BORDER_SUBTLE));

                        column![devices_card, dsp_card, bitrate_card]
                            .spacing(14)
                            .into()
                    }
                    SettingsTab::PttWindow => {
                        let ptt_card = container(
                            column![
                                row![
                                    text("全局按键说话（Global PTT）")
                                        .size(15)
                                        .color(th::TEXT_PRIMARY),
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
                                            th::STATUS_P2P_SOFT
                                        } else {
                                            th::BG_ELEVATED
                                        },
                                        if self.ptt_held {
                                            th::STATUS_P2P
                                        } else {
                                            th::TEXT_MUTED
                                        },
                                    ),
                                ]
                                .align_y(Alignment::Center),
                                checkbox(self.ptt_enabled)
                                    .label("启用按键说话（Windows GetAsyncKeyState，全屏游戏无焦点可用）")
                                    .on_toggle(Message::PttToggled)
                                    .text_size(12),
                                row![
                                    text("热键").size(12).color(th::TEXT_SECONDARY),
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
                        .style(th::card_style(th::BORDER_SUBTLE));

                        let ux_card = container(
                            column![
                                text("提示音、悬浮窗与窗口行为")
                                    .size(15)
                                    .color(th::TEXT_PRIMARY),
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
                        .style(th::card_style(th::BORDER_SUBTLE));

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
                                th::STATUS_P2P
                            } else {
                                th::STATUS_RELAY
                            }
                        } else if self.overlay_enabled {
                            th::ACCENT_SFU
                        } else {
                            th::TEXT_MUTED
                        };

                        let control_card = container(
                            column![
                                row![
                                    text("游戏内透明悬浮窗（Overlay）")
                                        .size(15)
                                        .color(th::TEXT_PRIMARY),
                                    container("").width(Length::Fill),
                                    container(text(status_label).size(11).color(status_color))
                                        .padding([3, 8])
                                        .style(th::box_style(
                                            th::BG_INPUT,
                                            status_color,
                                            999.0,
                                        )),
                                ]
                                .align_y(Alignment::Center),
                                text("独立无边框全透明置顶窗口，不占任务栏与 Alt+Tab，支持鼠标穿透防误触与游戏内全局快捷键。")
                                    .size(12)
                                    .color(th::TEXT_SECONDARY),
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
                        .style(th::card_style(th::BORDER_SUBTLE));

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
                                text("位置与显示外观").size(15).color(th::TEXT_PRIMARY),
                                row![
                                    text("屏幕停靠角落").size(12).color(th::TEXT_SECONDARY),
                                    container("").width(Length::Fill),
                                    text(format!(
                                        "当前：{} ({:.0}, {:.0})",
                                        self.overlay_anchor.label(),
                                        self.overlay_x,
                                        self.overlay_y
                                    ))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::TEXT_MUTED),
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
                                        text("最大显示成员数").size(12).color(th::TEXT_SECONDARY),
                                        container("").width(Length::Fill),
                                    ],
                                    max_row,
                                ]
                                .spacing(6),
                                column![
                                    row![
                                        text("胶囊不透明度").size(12).color(th::TEXT_SECONDARY),
                                        container("").width(Length::Fill),
                                        text(format!(
                                            "{}%",
                                            (self.overlay_opacity * 100.0).round() as u32
                                        ))
                                        .size(11)
                                        .font(th::MONO_FONT)
                                        .color(th::ACCENT_SFU),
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
                        .style(th::card_style(th::BORDER_SUBTLE));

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
                                    .color(th::TEXT_PRIMARY),
                                row![
                                    column![
                                        text("显示 / 隐藏悬浮窗")
                                            .size(11)
                                            .color(th::TEXT_MUTED),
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
                                            .color(th::TEXT_MUTED),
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
                                        .color(th::TEXT_MUTED),
                                )
                                .padding([8, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::BG_INPUT, th::BORDER_SUBTLE, 6.0)),
                            ]
                            .spacing(10),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::BORDER_SUBTLE));

                        column![control_card, appearance_card, hotkey_card]
                            .spacing(14)
                            .into()
                    }
                    SettingsTab::Servers => {
                        let mut srv_list = column![].spacing(6);
                        for s in &self.config.servers {
                            let active = SavedServer::normalized_url(&s.url)
                                == SavedServer::normalized_url(&self.server_url);
                            srv_list = srv_list.push(
                                container(
                                    row![
                                        column![
                                            text(&s.name).size(13).color(th::TEXT_PRIMARY),
                                            text(&s.url)
                                                .size(11)
                                                .font(th::MONO_FONT)
                                                .color(th::TEXT_MUTED),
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
                                .style(th::box_style(th::BG_INPUT, th::BORDER_SUBTLE, 6.0)),
                            );
                        }

                        container(
                            column![
                                text("多服务器实例管理").size(15).color(th::TEXT_PRIMARY),
                                text(format!(
                                    "配置文件路径：{}",
                                    config_store::config_path().display()
                                ))
                                .size(11)
                                .font(th::MONO_FONT)
                                .color(th::TEXT_MUTED),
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
                        .style(th::card_style(th::BORDER_SUBTLE))
                        .into()
                    }
                    SettingsTab::About => {
                        let about_card = container(
                            column![
                                row![
                                    image(self.logo_handle.clone()).width(42).height(42),
                                    column![
                                        text("RushHush Desktop").size(18).color(th::TEXT_PRIMARY),
                                        text("版本 v0.1.0 · 纯 Rust 原生客户端 (iced 0.14 GPU UI)")
                                            .size(12)
                                            .color(th::TEXT_MUTED),
                                    ]
                                    .spacing(2),
                                ]
                                .spacing(12)
                                .align_y(Alignment::Center),
                                text("零 WebView / 零 Electron / 零浏览器权限弹窗，内嵌原生 WASAPI 采集、DeepFilterNet3、RNNoise、纯 Rust WebRTC SFU 与双模 EasyTier P2P 语音传输。")
                                    .size(12)
                                    .color(th::TEXT_SECONDARY),
                            ]
                            .spacing(12),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::BORDER_SUBTLE));

                        let lgpl_card = container(
                            column![
                                row![
                                    text("EasyTier 独立 Sidecar 与 LGPL-3.0 合规声明")
                                        .size(15)
                                        .color(th::TEXT_PRIMARY),
                                    container("").width(Length::Fill),
                                    pill("LGPL-3.0 隔离进程", th::STATUS_RELAY_SOFT, th::STATUS_RELAY),
                                ]
                                .align_y(Alignment::Center),
                                text("1. RushHush Desktop 通过独立外部可执行文件（easytier-core / easytier-core.exe）以子进程 Sidecar 方式调用 EasyTier，不对其进行静态链接或代码合并。")
                                    .size(12)
                                    .color(th::TEXT_SECONDARY),
                                text("2. 通信仅通过命令行参数、TOML 配置及本机回环 UDP 端口转发完成，满足 LGPL-3.0 对可替换独立组件的隔离要求。")
                                    .size(12)
                                    .color(th::TEXT_SECONDARY),
                                text("3. 用户可随时自行替换同目录下的 easytier-core 二进制文件，并可在 EasyTier 上游仓库获取其完整源代码与许可证文本。")
                                    .size(12)
                                    .color(th::TEXT_SECONDARY),
                            ]
                            .spacing(8),
                        )
                        .padding(18)
                        .width(Length::Fill)
                        .style(th::card_style(th::STATUS_RELAY));

                        let licenses = [
                            ("iced 0.14", "MIT", "原生跨平台 GPU GUI 框架"),
                            ("cpal 0.18", "Apache-2.0", "原生 WASAPI/ALSA/CoreAudio 音频流"),
                            ("nnnoiseless 0.5", "BSD-3-Clause", "纯 Rust RNNoise 实时语音降噪"),
                            (
                                "deep-filter-rt 0.2",
                                "MIT / Apache-2.0",
                                "纯 Rust DeepFilterNet3 神经降噪",
                            ),
                            ("mousiki 0.2", "BSD-3 / MIT", "纯 Rust Opus 编解码（LowDelay/Audio）"),
                            ("webrtc 0.17", "MIT / Apache-2.0", "纯 Rust WebRTC SFU 协议栈"),
                            ("EasyTier Core", "LGPL-3.0 (Sidecar)", "独立进程 P2P Mesh / 游戏局域网组网"),
                        ];
                        let mut lic_col =
                            column![text("第三方开源组件与许可证").size(15).color(th::TEXT_PRIMARY)]
                                .spacing(6);
                        for (name, lic, desc) in licenses {
                            lic_col = lic_col.push(
                                container(
                                    row![
                                        text(name).size(12).color(th::TEXT_PRIMARY).width(150),
                                        pill(lic, th::ACCENT_SFU_SOFT, th::ACCENT_SFU),
                                        container("").width(Length::Fill),
                                        text(desc).size(11).color(th::TEXT_MUTED),
                                    ]
                                    .spacing(10)
                                    .align_y(Alignment::Center),
                                )
                                .padding([7, 12])
                                .width(Length::Fill)
                                .style(th::box_style(th::BG_INPUT, th::BORDER_SUBTLE, 6.0)),
                            );
                        }

                        let lic_card = container(lic_col)
                            .padding(18)
                            .width(Length::Fill)
                            .style(th::card_style(th::BORDER_SUBTLE));

                        column![about_card, lgpl_card, lic_card]
                            .spacing(14)
                            .into()
                    }
                };

                body = body.push(
                    container(sub_tabs)
                        .padding([10, 20])
                        .width(Length::Fill)
                        .style(th::box_style(th::BG_SIDEBAR, th::LINE_DIVIDER, 0.0)),
                );
                body = body.push(
                    scrollable(container(tab_content).padding(20)).height(Length::Fill),
                );
            }
        }

        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(th::panel(th::BG_MAIN))
            .into()
    }

    fn view_online_members_section(&self, compact_hint: bool) -> Element<'_, Message> {
        let mut mcol = column![
            row![
                text("在线成员").size(13).color(th::TEXT_PRIMARY),
                container("").width(Length::Fill),
                text(format!("{}", self.online_users.len()))
                    .size(11)
                    .font(th::MONO_FONT)
                    .color(th::STATUS_P2P),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(6);

        if compact_hint {
            mcol = mcol.push(
                text("右键成员可 @TA、改名、角色管理或封禁")
                    .size(10)
                    .color(th::TEXT_MUTED),
            );
        }

        if self.online_users.is_empty() {
            mcol = mcol.push(
                container(text("暂无在线成员").size(12).color(th::TEXT_MUTED)).padding([8, 0]),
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
                    th::STATUS_DANGER
                } else if speaking {
                    th::STATUS_P2P
                } else {
                    iced::Color::TRANSPARENT
                };
                let role_tag = match u.role.as_str() {
                    "owner" => Some(("房主", th::STATUS_RELAY, th::STATUS_RELAY_SOFT)),
                    "admin" => Some(("管理", th::ACCENT_SFU, th::ACCENT_SFU_SOFT)),
                    "moderator" => Some(("版主", th::STATUS_P2P, th::STATUS_P2P_SOFT)),
                    _ => None,
                };
                let mut name_row = row![
                    dual_ring_avatar(
                        &u.display_name,
                        ring_color,
                        th::BG_SIDEBAR,
                        if is_hovered {
                            th::BG_ELEVATED
                        } else {
                            th::BG_SURFACE
                        },
                    ),
                    column![
                        text(&u.display_name).size(12).color(if is_hovered {
                            th::TEXT_PRIMARY
                        } else {
                            th::TEXT_SECONDARY
                        }),
                        text(format!("@{}", u.username))
                            .size(10)
                            .font(th::MONO_FONT)
                            .color(th::TEXT_MUTED),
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
                                    th::OPACITY_ACTIVE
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
                .color(th::TEXT_MUTED)]
            .spacing(8);

            let others: Vec<&VoiceMemberState> = active_members
                .iter()
                .filter(|m| m.user_id != my_id)
                .collect();
            if others.is_empty() {
                peer_vol_col = peer_vol_col.push(
                    text("加入有其他成员的语音频道后可单独调节音量。")
                        .size(11)
                        .color(th::TEXT_MUTED),
                );
            } else {
                for m in others {
                    let uid = m.user_id.clone();
                    let val = (*self.peer_gains.get(&uid).unwrap_or(&100.0)).clamp(0.0, 150.0);
                    peer_vol_col = peer_vol_col.push(
                        column![
                            row![
                                text(&m.display_name).size(12).color(th::TEXT_PRIMARY),
                                container("").width(Length::Fill),
                                text(format!("{}%", val.round() as u32))
                                    .size(11)
                                    .font(th::MONO_FONT)
                                    .color(th::ACCENT_SFU),
                            ],
                            slider(0.0..=150.0, val, move |v| {
                                Message::PeerGainChanged(uid.clone(), v)
                            }),
                        ]
                        .spacing(4),
                    );
                }
            }

            let privacy_card = container(
                column![
                    text("隐私模式").size(12).color(th::TEXT_PRIMARY),
                    checkbox(self.privacy_relay_only)
                        .label("隐私模式（隐藏公网 IP）")
                        .on_toggle(Message::PrivacyToggled)
                        .text_size(12),
                    text("启用后强制走 Server SFU 转发，不对其他成员暴露本机公网 IP。")
                        .size(10)
                        .color(th::TEXT_MUTED),
                ]
                .spacing(6),
            )
            .padding(12)
            .width(Length::Fill)
            .style(th::box_style(th::BG_RECESSED, th::BORDER_SUBTLE, 8.0));

            let tun_card = container(
                column![
                    text("可选 TUN 扩展").size(12).color(th::TEXT_PRIMARY),
                    text("虚拟局域网联机 (TUN)，按当前语音频道隔离虚拟网段，仅桌面 / 移动端可用。")
                        .size(10)
                        .color(th::TEXT_MUTED),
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
            .style(th::box_style(th::BG_RECESSED, th::BORDER_SUBTLE, 8.0));

            column![
                text("成员音量与隐私").size(14).color(th::TEXT_PRIMARY),
                peer_vol_col,
                privacy_card,
                tun_card,
                container("")
                    .width(Length::Fill)
                    .height(1)
                    .style(th::panel(th::LINE_DIVIDER)),
                self.view_online_members_section(false),
            ]
            .spacing(12)
            .into()
        };

        container(
            scrollable(container(body_el).padding(14)).height(Length::Fill),
        )
        .width(276)
        .height(Length::Fill)
        .style(th::panel(th::BG_SIDEBAR))
        .into()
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
    let inner = container(text(ch.to_uppercase()).size(10).color(th::TEXT_PRIMARY))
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
        (0, th::BG_ELEVATED)
    } else {
        let color = if let Some(rtt) = rtt_ms {
            if rtt >= 150 {
                th::STATUS_DANGER
            } else if rtt >= 60 {
                th::STATUS_RELAY
            } else if transport == "sfu" {
                th::ACCENT_SFU
            } else {
                th::STATUS_P2P
            }
        } else {
            match transport {
                "p2p_direct" | "p2p" => th::STATUS_P2P,
                "p2p_relayed" => th::STATUS_RELAY,
                _ => th::ACCENT_SFU,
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
            th::BG_ELEVATED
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

fn denoise_wave_icon<'a>(active: bool) -> Element<'a, Message> {
    let heights = [5.0_f32, 9.0, 13.0, 9.0, 5.0];
    let colors = [
        iced::Color::from_rgb(0.463, 0.937, 0.490), // #76EF7D
        iced::Color::from_rgb(0.596, 0.886, 0.369),
        iced::Color::from_rgb(0.733, 0.835, 0.243), // #BBD53E
        iced::Color::from_rgb(0.784, 0.788, 0.212),
        iced::Color::from_rgb(0.839, 0.741, 0.180), // #D6BD2E
    ];
    let mut r = row![].spacing(1.5).align_y(Alignment::Center);
    for (h, c) in heights.into_iter().zip(colors) {
        let col = if active { c } else { th::TEXT_MUTED };
        r = r.push(
            container("")
                .width(2.0)
                .height(h)
                .style(th::box_style(col, iced::Color::TRANSPARENT, 1.0)),
        );
    }
    container(r)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

fn mic_glyph_icon<'a>(active: bool, muted: bool) -> Element<'a, Message> {
    let fg = if muted {
        th::STATUS_DANGER
    } else if active {
        th::STATUS_P2P
    } else {
        th::TEXT_SECONDARY
    };
    let glyph = column![
        container("")
            .width(6.0)
            .height(9.0)
            .style(th::box_style(fg, iced::Color::TRANSPARENT, 3.0)),
        container("")
            .width(2.0)
            .height(2.5)
            .style(th::panel(fg)),
        container("")
            .width(8.0)
            .height(1.5)
            .style(th::box_style(fg, iced::Color::TRANSPARENT, 1.0)),
    ]
    .align_x(Alignment::Center)
    .spacing(0.5);
    container(glyph)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

fn speaker_glyph_icon<'a>(deafened: bool) -> Element<'a, Message> {
    let fg = if deafened {
        th::STATUS_DANGER
    } else {
        th::TEXT_SECONDARY
    };
    let body = row![
        container("")
            .width(3.0)
            .height(6.0)
            .style(th::box_style(fg, iced::Color::TRANSPARENT, 1.0)),
        container("")
            .width(3.5)
            .height(11.0)
            .style(th::box_style(fg, iced::Color::TRANSPARENT, 1.0)),
    ]
    .spacing(1.0)
    .align_y(Alignment::Center);
    let waves: Element<'a, Message> = if deafened {
        text("×").size(10).color(th::STATUS_DANGER).into()
    } else {
        row![
            container("")
                .width(1.5)
                .height(6.0)
                .style(th::box_style(fg, iced::Color::TRANSPARENT, 1.0)),
            container("")
                .width(1.5)
                .height(10.0)
                .style(th::box_style(fg, iced::Color::TRANSPARENT, 1.0)),
        ]
        .spacing(1.5)
        .align_y(Alignment::Center)
        .into()
    };
    container(row![body, waves].spacing(2.0).align_y(Alignment::Center))
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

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
            text(title).size(10).color(th::TEXT_MUTED),
            text(val).size(12).color(color),
        ]
        .spacing(3),
    )
    .padding([8, 10])
    .width(Length::Fill)
    .style(th::box_style(th::BG_RAIL, th::BORDER_SUBTLE, 8.0))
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

pub fn main() -> iced::Result {
    iced::daemon(RushHushApp::boot, RushHushApp::update, RushHushApp::view)
        .title(RushHushApp::title)
        .theme(RushHushApp::theme)
        .style(RushHushApp::style)
        .subscription(RushHushApp::subscription)
        .default_font(Font::with_name("Microsoft YaHei"))
        .run()
}
