//! Standalone OS child-window host for `kind: "web-extension"` plugins using
//! `wry` + `tao` in an on-demand isolated child process (`--web-ext-child`).
//!
//! Architecture & invariants (issue `desktop#7`, `specs/plugin-bridge-sdk.md`):
//! - **On-demand creation, destroy on close**: ZERO WebView / GTK / WebView2
//!   instances exist in the main `iced 0.14` process. Opening a `web-extension`
//!   spawns `current_exe() --web-ext-child` running its own OS event loop on
//!   the child's main thread (works cleanly on Windows, Linux Wayland/X11, and
//!   macOS without conflicting with `iced`'s `winit` event loop or z-order).
//!   Closing the window pushes `bridge.closing`, waits up to 1s, destroys the
//!   WebView and temp data dir, and exits the child process — guaranteeing zero
//!   idle memory, zero memory leaks, and zero ghost windows.
//! - **Zero voice-path coupling**: real-time audio capture / DSP / WebRTC stays
//!   100% in `rushhush-core` inside the main process. The child process never
//!   initializes audio, never receives RushHush auth tokens, and denies all
//!   WebView device/media permissions (`PermissionResponse::Deny` + JS guard).
//! - **Reusable launcher API**: [`WebExtWindowManager`] exposes `open_plugin`,
//!   `close_plugin`, `close_all`, `push_event`, `broadcast_event`, and
//!   `update_host_snapshot` so `desktop#8` (`roomPlugins`) can reuse it directly.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rushhush_core::native_audio::AudioClipMixer;
use rushhush_core::plugin_bridge::{
    build_init_script, execute_net_fetch, generate_receiver_name, plugin_origin,
    proxy_message_list, proxy_message_send, BridgeAction, BridgeAuditEntry, BridgeError,
    BridgeErrorCode, BridgeEventKind, BridgeIncomingOutcome, BridgeSession, BridgeSessionConfig,
    ChannelSummary, ClosingReason, LaunchSource, PluginKvStore, VoiceState, PLAY_CLIP_COOLDOWN_MS,
};
use rushhush_core::plugin_package::{
    FileHashEntry, PluginError, PluginErrorCode, PluginKind, VerifiedInstalledPackage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

/// CLI flag used when spawning the isolated WebView child window process.
pub const WEB_EXT_CHILD_FLAG: &str = "--web-ext-child";

/// Grace period after pushing `bridge.closing` before destroying the WebView
/// (spec §2.1 requires `<= 1s`).
const CLOSING_GRACE_MS: u64 = 250;

/// Maximum time the parent waits for a closing child to exit before force-killing.
const REAP_TIMEOUT: Duration = Duration::from_millis(1200);

/// Maximum size of a single child <-> parent IPC JSON line (16 MiB).
const MAX_IPC_LINE_BYTES: usize = 16 * 1024 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Read-only host runtime snapshot shared with [`WebExtWindowManager`] to serve
/// Bridge RPC queries without exposing tokens or credentials to the child process.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct HostBridgeSnapshot {
    pub server_url: String,
    pub access_token: String,
    pub ws_connected: bool,
    pub self_user_id: Option<String>,
    pub active_channel_id: Option<String>,
    pub joined_voice_channel_id: Option<String>,
    pub active_transport: String,
    pub channels: Vec<ChannelSummary>,
    pub voice_state: VoiceState,
}

/// Parameters for launching a verified `kind: "web-extension"` plugin window.
#[derive(Debug, Clone)]
pub struct OpenWebExtRequest {
    pub package: VerifiedInstalledPackage,
    /// Permissions approved by the user (subset of verified signed manifest).
    /// Must NOT contain `ipc.control` or `net.local_loopback`.
    pub granted_permissions: Vec<String>,
    pub launch_source: LaunchSource,
    pub launch_slot: Option<String>,
    /// Fixed context channel for `roomPlugin`, or `None` to follow user's active channel.
    pub fixed_channel_id: Option<String>,
    pub dev_mode: bool,
    pub locale: String,
}

/// Host UI notices produced by open plugin windows for `RushHushApp` to process.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum WebExtHostNotice {
    Toast {
        plugin_id: String,
        plugin_name: String,
        message: String,
        level: String,
    },
    SlotUpdated {
        plugin_id: String,
        slot: String,
        label: Option<String>,
        tooltip: Option<String>,
        badge: Option<Option<String>>,
    },
    WindowClosed {
        plugin_id: String,
        reason: ClosingReason,
        security_violation: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Parent <-> Child process line-delimited JSON protocol
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChildBootstrapConfig {
    plugin_id: String,
    plugin_name: String,
    package_dir: PathBuf,
    ui_entry: String,
    registered_files: BTreeMap<String, FileHashEntry>,
    expected_origin: String,
    initial_title: String,
    dev_mode: bool,
    receiver_name: String,
    init_script: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum ChildCommand {
    EvalBridge {
        json_payload: String,
    },
    SetTitle {
        title: String,
    },
    BeginClose {
        closing_event_json: Option<String>,
        grace_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "camelCase")]
enum ChildEvent {
    IpcMessage {
        source_url: String,
        payload: String,
    },
    VisibilityChanged {
        visible: bool,
        focused: bool,
    },
    CloseRequested,
    Closed,
}

// ---------------------------------------------------------------------------
// Child process entrypoint (called at the top of `main()` before `iced`)
// ---------------------------------------------------------------------------

/// Checks whether this process was invoked as an isolated `web-extension` child
/// window (`--web-ext-child`). If so, runs the `tao` + `wry` window event loop
/// and returns `Some(exit_code)`; otherwise returns `None` immediately so normal
/// `iced` boot proceeds with zero WebView overhead.
pub fn maybe_run_child_process() -> Option<i32> {
    if !std::env::args_os().any(|a| a == WEB_EXT_CHILD_FLAG) {
        return None;
    }
    #[cfg(feature = "web-extension-window")]
    {
        Some(child_impl::run_child_window())
    }
    #[cfg(not(feature = "web-extension-window"))]
    {
        Some(2)
    }
}

// ---------------------------------------------------------------------------
// Parent-side window manager (zero WebView instances until `open_plugin`)
// ---------------------------------------------------------------------------

/// Reads a single `\n`-delimited UTF-8 line capped at `max_bytes` so a
/// misbehaving child cannot exhaust host memory by omitting newlines.
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let n = reader.take(limit).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        // Drain remainder of the oversized line up to '\n' without losing the next line.
        if !buf.ends_with(b"\n") {
            loop {
                let available = reader.fill_buf()?;
                if available.is_empty() {
                    break;
                }
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = available.len();
                reader.consume(len);
            }
        }
        return Ok(Some(String::new()));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

struct OpenWindowEntry {
    session: Arc<Mutex<BridgeSession>>,
    cmd_tx: mpsc::Sender<ChildCommand>,
    child: Arc<Mutex<Option<Child>>>,
    cancel_tokens: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    closed_flag: Arc<AtomicBool>,
}

/// Manages on-demand standalone OS `wry` windows for `kind: web-extension` plugins.
///
/// Guarantees at most one window per `plugin_id` (spec §1) and closes all
/// child windows cleanly on [`Drop`].
pub struct WebExtWindowManager {
    kv_store: PluginKvStore,
    clip_mixer: Arc<AudioClipMixer>,
    snapshot: Arc<Mutex<HostBridgeSnapshot>>,
    notices: Arc<Mutex<VecDeque<WebExtHostNotice>>>,
    windows: HashMap<String, OpenWindowEntry>,
    audit_history: Arc<Mutex<HashMap<String, Vec<BridgeAuditEntry>>>>,
    tokio_handle: Option<tokio::runtime::Handle>,
}

impl WebExtWindowManager {
    #[cfg(test)]
    pub fn new(kv_store: PluginKvStore) -> Self {
        Self::new_with_clip_mixer(kv_store, Arc::new(AudioClipMixer::new()))
    }

    pub fn new_with_clip_mixer(kv_store: PluginKvStore, clip_mixer: Arc<AudioClipMixer>) -> Self {
        Self {
            kv_store,
            clip_mixer,
            snapshot: Arc::new(Mutex::new(HostBridgeSnapshot::default())),
            notices: Arc::new(Mutex::new(VecDeque::new())),
            windows: HashMap::new(),
            audit_history: Arc::new(Mutex::new(HashMap::new())),
            tokio_handle: tokio::runtime::Handle::try_current().ok(),
        }
    }

    /// Registers a Tokio runtime handle for async Bridge RPCs (`net.fetch`,
    /// `message.list`, `message.send`). If unset, a lightweight fallback runtime
    /// is created lazily only when an async RPC actually runs.
    pub fn set_tokio_handle(&mut self, handle: tokio::runtime::Handle) {
        self.tokio_handle = Some(handle);
    }

    pub fn kv_store(&self) -> &PluginKvStore {
        &self.kv_store
    }

    /// Returns `true` when compiled with the `web-extension-window` (`wry`) feature.
    pub fn is_supported(&self) -> bool {
        cfg!(feature = "web-extension-window")
    }

    /// Updates the host state snapshot and pushes `channel.currentChanged` when
    /// a `user`-launched window's active channel switches OR when any open window's
    /// context channel attributes are modified by `channel.updated` (§4.4).
    pub fn update_host_snapshot(&mut self, next: HostBridgeSnapshot) {
        self.reap_exited_entries();
        let prev = {
            let mut guard = self.snapshot.lock().unwrap();
            std::mem::replace(&mut *guard, next.clone())
        };
        let lookup_ch = |snap: &HostBridgeSnapshot, cid: Option<&str>| -> Option<ChannelSummary> {
            let id = cid?;
            snap.channels.iter().find(|c| c.id == id).cloned()
        };
        for entry in self.windows.values() {
            if let Ok(mut sess) = entry.session.lock() {
                let (old_ch, new_ch) = match sess.launch_source() {
                    LaunchSource::User => {
                        let old_c = lookup_ch(&prev, sess.context_channel_id());
                        sess.set_user_context_channel(next.active_channel_id.clone());
                        let new_c = lookup_ch(&next, next.active_channel_id.as_deref());
                        (old_c, new_c)
                    }
                    LaunchSource::RoomPlugin => {
                        let fixed = sess.context_channel_id().map(str::to_string);
                        let old_c = lookup_ch(&prev, fixed.as_deref());
                        let new_c = lookup_ch(&next, fixed.as_deref());
                        (old_c, new_c)
                    }
                };
                if old_ch != new_ch {
                    let payload = json!({ "channel": new_ch });
                    if let Some(ev_json) = sess.prepare_event(
                        BridgeEventKind::ChannelCurrentChanged,
                        payload,
                        None,
                    ) {
                        let _ = entry
                            .cmd_tx
                            .send(ChildCommand::EvalBridge { json_payload: ev_json });
                    }
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn is_open(&mut self, plugin_id: &str) -> bool {
        self.reap_exited_entries();
        self.windows
            .get(plugin_id)
            .is_some_and(|e| !e.closed_flag.load(Ordering::Acquire))
    }

    pub fn open_plugin_ids(&mut self) -> Vec<String> {
        self.reap_exited_entries();
        let mut ids: Vec<String> = self.windows.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Opens a standalone sandboxed `wry` child window for a load-time verified
    /// `web-extension` package. Enforces at most one window per `plugin_id` (§1).
    pub fn open_plugin(&mut self, req: OpenWebExtRequest) -> Result<(), PluginError> {
        self.reap_exited_entries();

        if !self.is_supported() {
            return Err(PluginError::new(
                PluginErrorCode::PluginPlatformUnsupported,
                "this build was compiled without the web-extension-window (wry) feature",
            ));
        }
        if req.package.manifest.kind != PluginKind::WebExtension {
            return Err(PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                "only kind=web-extension packages can open a WebView window",
            ));
        }
        let ui_entry = req.package.manifest.ui.entry.clone().ok_or_else(|| {
            PluginError::new(
                PluginErrorCode::PluginManifestInvalid,
                "web-extension manifest is missing ui.entry",
            )
        })?;
        // Enforce §4.1: web-extension may never request or be granted sidecar permissions.
        for perm in req
            .package
            .manifest
            .permissions
            .iter()
            .chain(req.granted_permissions.iter())
        {
            if matches!(perm.as_str(), "ipc.control" | "net.local_loopback") {
                return Err(PluginError::new(
                    PluginErrorCode::PluginManifestInvalid,
                    format!("permission {perm:?} is forbidden for kind=web-extension"),
                ));
            }
        }
        // Only permissions declared in the verified signed manifest may be granted (§7 rule 6).
        let signed_perms: std::collections::BTreeSet<&str> = req
            .package
            .manifest
            .permissions
            .iter()
            .map(String::as_str)
            .collect();
        let granted_permissions: Vec<String> = req
            .granted_permissions
            .into_iter()
            .filter(|p| signed_perms.contains(p.as_str()))
            .collect();

        let plugin_id = req.package.manifest.id.clone();
        if self.windows.contains_key(&plugin_id) {
            return Ok(());
        }

        let context_channel_id = match req.launch_source {
            LaunchSource::RoomPlugin => req.fixed_channel_id.clone(),
            LaunchSource::User => self
                .snapshot
                .lock()
                .ok()
                .and_then(|s| s.active_channel_id.clone()),
        };

        let expected_origin = plugin_origin(&plugin_id);
        let session = BridgeSession::new(BridgeSessionConfig {
            plugin_id: plugin_id.clone(),
            plugin_version: req.package.manifest.version.clone(),
            plugin_name: req.package.manifest.name.clone(),
            expected_origin: expected_origin.clone(),
            granted_permissions,
            declared_ui_slots: req.package.manifest.ui.slots.clone(),
            launch_source: req.launch_source,
            launch_slot: req.launch_slot,
            host_version: env!("CARGO_PKG_VERSION").to_string(),
            locale: if req.locale.trim().is_empty() {
                "zh-CN".to_string()
            } else {
                req.locale
            },
            context_channel_id,
        })?;

        let receiver_name = generate_receiver_name();
        let init_script = build_init_script(&receiver_name, session.theme());
        let initial_title = format!("{} — RushHush 插件", req.package.manifest.name);
        let bootstrap = ChildBootstrapConfig {
            plugin_id: plugin_id.clone(),
            plugin_name: req.package.manifest.name.clone(),
            package_dir: req.package.package_dir.clone(),
            ui_entry,
            registered_files: req.package.hashes.files.clone(),
            expected_origin,
            initial_title,
            dev_mode: req.dev_mode,
            receiver_name,
            init_script,
        };

        let exe = std::env::current_exe().map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("cannot resolve desktop executable path: {e}"),
            )
        })?;
        let mut cmd = Command::new(exe);
        cmd.arg(WEB_EXT_CHILD_FLAG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| {
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to spawn web-extension child window: {e}"),
            )
        })?;

        let mut child_stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                "failed to open stdin pipe to web-extension child",
            )
        })?;
        let child_stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                "failed to open stdout pipe from web-extension child",
            )
        })?;

        let boot_line = serde_json::to_string(&bootstrap).map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to serialize child bootstrap config: {e}"),
            )
        })?;
        if let Err(e) = writeln!(child_stdin, "{boot_line}").and_then(|_| child_stdin.flush()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginError::new(
                PluginErrorCode::PluginPackageInvalid,
                format!("failed to send bootstrap config to child: {e}"),
            ));
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<ChildCommand>();
        let session_arc = Arc::new(Mutex::new(session));
        let child_arc = Arc::new(Mutex::new(Some(child)));
        let cancel_tokens: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed_flag = Arc::new(AtomicBool::new(false));
        let tokio_handle = self
            .tokio_handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());

        // Dedicated writer thread forwards ChildCommands to child's stdin.
        let writer_closed = Arc::clone(&closed_flag);
        thread::Builder::new()
            .name(format!("rh-webext-tx-{plugin_id}"))
            .spawn(move || {
                while let Ok(command) = cmd_rx.recv() {
                    if let Ok(line) = serde_json::to_string(&command) {
                        if writeln!(child_stdin, "{line}").is_err() || child_stdin.flush().is_err()
                        {
                            break;
                        }
                    }
                    if matches!(command, ChildCommand::BeginClose { .. }) {
                        // Allow child to read BeginClose cleanly before EOF.
                        break;
                    }
                }
                writer_closed.store(true, Ordering::Release);
            })
            .ok();

        // Dedicated reader thread handles ChildEvents from child's stdout and
        // enforces the 10-step BridgeSession pipeline in the parent process.
        let reader_ctx = ReaderThreadCtx {
            plugin_id: plugin_id.clone(),
            session: Arc::clone(&session_arc),
            cmd_tx: cmd_tx.clone(),
            child: Arc::clone(&child_arc),
            cancel_tokens: Arc::clone(&cancel_tokens),
            closed_flag: Arc::clone(&closed_flag),
            snapshot: Arc::clone(&self.snapshot),
            clip_mixer: Arc::clone(&self.clip_mixer),
            kv_store: self.kv_store.clone(),
            notices: Arc::clone(&self.notices),
            audit_history: Arc::clone(&self.audit_history),
            tokio_handle,
        };
        thread::Builder::new()
            .name(format!("rh-webext-rx-{plugin_id}"))
            .spawn(move || run_parent_reader_loop(child_stdout, reader_ctx))
            .ok();

        self.windows.insert(
            plugin_id,
            OpenWindowEntry {
                session: session_arc,
                cmd_tx,
                child: child_arc,
                cancel_tokens,
                closed_flag,
            },
        );
        Ok(())
    }

    /// Gracefully closes an open plugin window with the given normative reason
    /// (pushes `bridge.closing`, cancels in-flight requests, destroys child process).
    pub fn close_plugin(&mut self, plugin_id: &str, reason: ClosingReason) -> bool {
        let Some(entry) = self.windows.remove(plugin_id) else {
            return false;
        };
        self.teardown_entry(plugin_id, entry, reason, false);
        true
    }

    /// Gracefully closes all open plugin windows (called on disconnect / logout / app exit).
    pub fn close_all(&mut self, reason: ClosingReason) {
        let drained: Vec<(String, OpenWindowEntry)> = self.windows.drain().collect();
        let sync_reap = reason == ClosingReason::HostShutdown;
        for (id, entry) in drained {
            self.teardown_entry(&id, entry, reason, sync_reap);
        }
    }

    /// Pushes a filtered event to a specific open plugin window (Step 10 enforced).
    /// Reusable API for `desktop#8` (`roomPlugins` & slot activation).
    #[allow(dead_code)]
    pub fn push_event(
        &mut self,
        plugin_id: &str,
        event: BridgeEventKind,
        data: Value,
        event_channel_id: Option<&str>,
    ) {
        self.reap_exited_entries();
        let Some(entry) = self.windows.get(plugin_id) else {
            return;
        };
        if let Ok(mut sess) = entry.session.lock() {
            if let Some(ev_json) = sess.prepare_event(event, data, event_channel_id) {
                let _ = entry
                    .cmd_tx
                    .send(ChildCommand::EvalBridge { json_payload: ev_json });
            }
        }
    }

    /// Broadcasts a filtered event to ALL open plugin windows (Step 10 enforced per window).
    pub fn broadcast_event(
        &mut self,
        event: BridgeEventKind,
        data: Value,
        event_channel_id: Option<&str>,
    ) {
        self.reap_exited_entries();
        for entry in self.windows.values() {
            if let Ok(mut sess) = entry.session.lock() {
                if let Some(ev_json) = sess.prepare_event(event, data.clone(), event_channel_id) {
                    let _ = entry
                        .cmd_tx
                        .send(ChildCommand::EvalBridge { json_payload: ev_json });
                }
            }
        }
    }

    /// Drains queued UI notices (`ui.toast`, `ui.updateSlot`, `WindowClosed`).
    pub fn drain_notices(&mut self) -> Vec<WebExtHostNotice> {
        self.reap_exited_entries();
        let mut guard = self.notices.lock().unwrap();
        guard.drain(..).collect()
    }

    /// Returns the local bridge audit ring buffer for `plugin_id` (§7).
    #[allow(dead_code)]
    pub fn audit_logs(&self, plugin_id: &str) -> Vec<BridgeAuditEntry> {
        if let Some(entry) = self.windows.get(plugin_id) {
            if let Ok(sess) = entry.session.lock() {
                return sess.audit_logs();
            }
        }
        self.audit_history
            .lock()
            .ok()
            .and_then(|h| h.get(plugin_id).cloned())
            .unwrap_or_default()
    }

    fn reap_exited_entries(&mut self) {
        let finished: Vec<String> = self
            .windows
            .iter()
            .filter(|(_, e)| e.closed_flag.load(Ordering::Acquire))
            .map(|(k, _)| k.clone())
            .collect();
        for id in finished {
            if let Some(entry) = self.windows.remove(&id) {
                if let Ok(sess) = entry.session.lock() {
                    if let Ok(mut hist) = self.audit_history.lock() {
                        hist.insert(id, sess.audit_logs());
                    }
                }
                reap_child_blocking(&entry.child, Duration::from_millis(50));
            }
        }
    }

    fn teardown_entry(
        &self,
        plugin_id: &str,
        entry: OpenWindowEntry,
        reason: ClosingReason,
        sync_reap: bool,
    ) {
        entry.closed_flag.store(true, Ordering::Release);
        if let Ok(mut tokens) = entry.cancel_tokens.lock() {
            for (_, tx) in tokens.drain() {
                let _ = tx.send(());
            }
        }
        let closing_ev = entry.session.lock().ok().map(|mut sess| {
            let ev = sess.begin_closing(reason);
            if let Ok(mut hist) = self.audit_history.lock() {
                hist.insert(plugin_id.to_string(), sess.audit_logs());
            }
            ev
        });
        let _ = entry.cmd_tx.send(ChildCommand::BeginClose {
            closing_event_json: closing_ev,
            grace_ms: CLOSING_GRACE_MS,
        });
        if sync_reap {
            reap_child_blocking(&entry.child, REAP_TIMEOUT);
        } else {
            let child_arc = Arc::clone(&entry.child);
            thread::Builder::new()
                .name(format!("rh-webext-reap-{plugin_id}"))
                .spawn(move || reap_child_blocking(&child_arc, REAP_TIMEOUT))
                .ok();
        }
    }
}

impl Drop for WebExtWindowManager {
    fn drop(&mut self) {
        self.close_all(ClosingReason::HostShutdown);
    }
}

fn reap_child_blocking(child_arc: &Arc<Mutex<Option<Child>>>, timeout: Duration) {
    let mut child = match child_arc.lock().ok().and_then(|mut g| g.take()) {
        Some(c) => c,
        None => return,
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return,
        }
    }
}

struct ReaderThreadCtx {
    plugin_id: String,
    session: Arc<Mutex<BridgeSession>>,
    cmd_tx: mpsc::Sender<ChildCommand>,
    child: Arc<Mutex<Option<Child>>>,
    cancel_tokens: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    closed_flag: Arc<AtomicBool>,
    snapshot: Arc<Mutex<HostBridgeSnapshot>>,
    clip_mixer: Arc<AudioClipMixer>,
    kv_store: PluginKvStore,
    notices: Arc<Mutex<VecDeque<WebExtHostNotice>>>,
    audit_history: Arc<Mutex<HashMap<String, Vec<BridgeAuditEntry>>>>,
    tokio_handle: Option<tokio::runtime::Handle>,
}

fn run_parent_reader_loop(stdout: std::process::ChildStdout, ctx: ReaderThreadCtx) {
    let mut reader = BufReader::new(stdout);
    let mut close_reason = ClosingReason::UserClosed;
    let mut security_violation: Option<String> = None;

    while let Ok(Some(line)) = read_line_bounded(&mut reader, MAX_IPC_LINE_BYTES) {
        if line.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<ChildEvent>(line.trim_end()) else {
            continue;
        };
        match ev {
            ChildEvent::IpcMessage {
                source_url,
                payload,
            } => {
                let outcome = {
                    let Ok(mut sess) = ctx.session.lock() else {
                        break;
                    };
                    sess.handle_incoming(&source_url, &payload)
                };
                match outcome {
                    BridgeIncomingOutcome::Drop => {}
                    BridgeIncomingOutcome::ImmediateResponses {
                        responses,
                        cancelled_req_id,
                    } => {
                        if let Some(cid) = cancelled_req_id {
                            if let Ok(mut tokens) = ctx.cancel_tokens.lock() {
                                if let Some(tx) = tokens.remove(&cid) {
                                    let _ = tx.send(());
                                }
                            }
                        }
                        for r in responses {
                            let _ = ctx
                                .cmd_tx
                                .send(ChildCommand::EvalBridge { json_payload: r });
                        }
                    }
                    BridgeIncomingOutcome::SecurityViolation {
                        closing_event_json,
                        detail,
                    } => {
                        close_reason = ClosingReason::PluginDisabled;
                        security_violation = Some(detail);
                        let _ = ctx.cmd_tx.send(ChildCommand::BeginClose {
                            closing_event_json: Some(closing_event_json),
                            grace_ms: 0,
                        });
                        break;
                    }
                    BridgeIncomingOutcome::Execute {
                        req_id,
                        action,
                        effective_timeout_ms,
                        ..
                    } => {
                        execute_bridge_action(&ctx, req_id, action, effective_timeout_ms, &mut close_reason);
                    }
                }
            }
            ChildEvent::VisibilityChanged { visible, focused } => {
                if let Ok(mut sess) = ctx.session.lock() {
                    if let Some(ev_json) = sess.prepare_event(
                        BridgeEventKind::WindowVisibilityChanged,
                        json!({ "visible": visible, "focused": focused }),
                        None,
                    ) {
                        let _ = ctx
                            .cmd_tx
                            .send(ChildCommand::EvalBridge { json_payload: ev_json });
                    }
                }
            }
            ChildEvent::CloseRequested => {
                close_reason = ClosingReason::UserClosed;
                let closing_ev = ctx
                    .session
                    .lock()
                    .ok()
                    .map(|mut s| s.begin_closing(ClosingReason::UserClosed));
                let _ = ctx.cmd_tx.send(ChildCommand::BeginClose {
                    closing_event_json: closing_ev,
                    grace_ms: CLOSING_GRACE_MS,
                });
            }
            ChildEvent::Closed => {
                break;
            }
        }
    }

    ctx.closed_flag.store(true, Ordering::Release);
    if let Ok(mut tokens) = ctx.cancel_tokens.lock() {
        for (_, tx) in tokens.drain() {
            let _ = tx.send(());
        }
    }
    if let Ok(sess) = ctx.session.lock() {
        if let Ok(mut hist) = ctx.audit_history.lock() {
            hist.insert(ctx.plugin_id.clone(), sess.audit_logs());
        }
    }
    reap_child_blocking(&ctx.child, REAP_TIMEOUT);
    if let Ok(mut notices) = ctx.notices.lock() {
        notices.push_back(WebExtHostNotice::WindowClosed {
            plugin_id: ctx.plugin_id,
            reason: close_reason,
            security_violation,
        });
    }
}

fn execute_bridge_action(
    ctx: &ReaderThreadCtx,
    req_id: String,
    action: BridgeAction,
    effective_timeout_ms: u64,
    close_reason: &mut ClosingReason,
) {
    let finish_sync = |outcome: Result<Value, BridgeError>| {
        if let Ok(mut sess) = ctx.session.lock() {
            if let Some(resp_json) = sess.complete_request(&req_id, outcome) {
                let _ = ctx
                    .cmd_tx
                    .send(ChildCommand::EvalBridge { json_payload: resp_json });
            }
        }
    };

    match action {
        BridgeAction::WindowSetTitle { prefixed_title, .. } => {
            let _ = ctx.cmd_tx.send(ChildCommand::SetTitle {
                title: prefixed_title,
            });
            finish_sync(Ok(json!({})));
        }
        BridgeAction::WindowClose => {
            *close_reason = ClosingReason::PluginRequested;
            finish_sync(Ok(json!({})));
            let closing_ev = ctx
                .session
                .lock()
                .ok()
                .map(|mut s| s.begin_closing(ClosingReason::PluginRequested));
            let _ = ctx.cmd_tx.send(ChildCommand::BeginClose {
                closing_event_json: closing_ev,
                grace_ms: CLOSING_GRACE_MS,
            });
        }
        BridgeAction::VoiceGetState => {
            let state = ctx
                .snapshot
                .lock()
                .map(|s| s.voice_state.to_wire_value())
                .unwrap_or_else(|_| VoiceState::disconnected().to_wire_value());
            finish_sync(Ok(state));
        }
        BridgeAction::VoicePlayClip {
            pcm16_le,
            channels,
            gain,
            duration_ms,
            ..
        } => {
            let in_voice = ctx
                .snapshot
                .lock()
                .map(|s| s.voice_state.in_voice)
                .unwrap_or(false);
            if !in_voice || !ctx.clip_mixer.is_enabled() {
                finish_sync(Ok(json!({
                    "accepted": false,
                    "durationMs": duration_ms,
                })));
                return;
            }
            match ctx.clip_mixer.enqueue_pcm16_le(&pcm16_le, channels, gain) {
                Ok(true) => finish_sync(Ok(json!({
                    "accepted": true,
                    "durationMs": duration_ms,
                    "cooldownMs": PLAY_CLIP_COOLDOWN_MS,
                }))),
                Ok(false) => finish_sync(Ok(json!({
                    "accepted": false,
                    "durationMs": duration_ms,
                }))),
                Err(msg) => finish_sync(Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    msg,
                ))),
            }
        }
        BridgeAction::ChannelGetCurrent => {
            let ctx_ch_id = ctx
                .session
                .lock()
                .ok()
                .and_then(|s| s.context_channel_id().map(str::to_string));
            let ch = ctx.snapshot.lock().ok().and_then(|snap| {
                let cid = ctx_ch_id.as_deref()?;
                snap.channels.iter().find(|c| c.id == cid).cloned()
            });
            finish_sync(Ok(json!({ "channel": ch })));
        }
        BridgeAction::ChannelList => {
            let channels = ctx
                .snapshot
                .lock()
                .map(|s| s.channels.clone())
                .unwrap_or_default();
            finish_sync(Ok(json!({ "channels": channels })));
        }
        BridgeAction::StorageGet { key } => {
            let srv = current_server_origin(&ctx.snapshot);
            let res = ctx
                .kv_store
                .get(&srv, &ctx.plugin_id, &key)
                .map(|v| json!({ "value": v }));
            finish_sync(res);
        }
        BridgeAction::StorageSet { key, value } => {
            let srv = current_server_origin(&ctx.snapshot);
            let res = ctx
                .kv_store
                .set(&srv, &ctx.plugin_id, &key, value)
                .map(|()| json!({}));
            finish_sync(res);
        }
        BridgeAction::StorageDelete { key } => {
            let srv = current_server_origin(&ctx.snapshot);
            let res = ctx
                .kv_store
                .delete(&srv, &ctx.plugin_id, &key)
                .map(|()| json!({}));
            finish_sync(res);
        }
        BridgeAction::StorageKeys { prefix } => {
            let srv = current_server_origin(&ctx.snapshot);
            let res = ctx
                .kv_store
                .keys(&srv, &ctx.plugin_id, prefix.as_deref())
                .map(|keys| json!({ "keys": keys }));
            finish_sync(res);
        }
        BridgeAction::UiUpdateSlot {
            slot,
            label,
            tooltip,
            badge,
        } => {
            if let Ok(mut notices) = ctx.notices.lock() {
                notices.push_back(WebExtHostNotice::SlotUpdated {
                    plugin_id: ctx.plugin_id.clone(),
                    slot,
                    label,
                    tooltip,
                    badge,
                });
            }
            finish_sync(Ok(json!({})));
        }
        BridgeAction::UiToast { message, level } => {
            let plugin_name = ctx
                .session
                .lock()
                .map(|s| s.plugin_name().to_string())
                .unwrap_or_else(|_| ctx.plugin_id.clone());
            if let Ok(mut notices) = ctx.notices.lock() {
                notices.push_back(WebExtHostNotice::Toast {
                    plugin_id: ctx.plugin_id.clone(),
                    plugin_name,
                    message,
                    level,
                });
            }
            finish_sync(Ok(json!({})));
        }
        BridgeAction::MessageList {
            channel_id,
            before,
            limit,
        } => {
            let Some(handle) = resolve_async_handle(ctx) else {
                finish_sync(Err(BridgeError::new(
                    BridgeErrorCode::Unavailable,
                    "async runtime unavailable",
                )));
                return;
            };
            let (server_url, access_token) = ctx
                .snapshot
                .lock()
                .map(|s| (s.server_url.clone(), s.access_token.clone()))
                .unwrap_or_default();
            spawn_cancellable_async(ctx, handle, req_id, effective_timeout_ms, async move {
                proxy_message_list(
                    &server_url,
                    &access_token,
                    &channel_id,
                    before.as_deref(),
                    limit,
                )
                .await
                .map(|messages| json!({ "messages": messages }))
            });
        }
        BridgeAction::MessageSend {
            channel_id,
            content,
        } => {
            let Some(handle) = resolve_async_handle(ctx) else {
                finish_sync(Err(BridgeError::new(
                    BridgeErrorCode::Unavailable,
                    "async runtime unavailable",
                )));
                return;
            };
            let (server_url, access_token) = ctx
                .snapshot
                .lock()
                .map(|s| (s.server_url.clone(), s.access_token.clone()))
                .unwrap_or_default();
            spawn_cancellable_async(ctx, handle, req_id, effective_timeout_ms, async move {
                proxy_message_send(&server_url, &access_token, &channel_id, &content)
                    .await
                    .map(|message| json!({ "message": message }))
            });
        }
        BridgeAction::NetFetch(net_req) => {
            let Some(handle) = resolve_async_handle(ctx) else {
                finish_sync(Err(BridgeError::new(
                    BridgeErrorCode::Unavailable,
                    "async runtime unavailable",
                )));
                return;
            };
            let (pid, pver) = ctx
                .session
                .lock()
                .map(|s| (s.plugin_id().to_string(), s.plugin_version().to_string()))
                .unwrap_or_else(|_| (ctx.plugin_id.clone(), "0.0.0".to_string()));
            spawn_cancellable_async(ctx, handle, req_id, effective_timeout_ms, async move {
                execute_net_fetch(&net_req, &pid, &pver)
                    .await
                    .and_then(|r| {
                        serde_json::to_value(r).map_err(|_| {
                            BridgeError::new(
                                BridgeErrorCode::HostError,
                                "failed to serialize fetch result",
                            )
                        })
                    })
            });
        }
    }
}

fn current_server_origin(snapshot: &Arc<Mutex<HostBridgeSnapshot>>) -> String {
    snapshot
        .lock()
        .ok()
        .map(|s| s.server_url.clone())
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "local".to_string())
}

fn fallback_tokio_handle() -> Option<tokio::runtime::Handle> {
    static FALLBACK_RT: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    FALLBACK_RT
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("rh-webext-async")
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
        .map(|rt| rt.handle().clone())
}

fn resolve_async_handle(ctx: &ReaderThreadCtx) -> Option<tokio::runtime::Handle> {
    ctx.tokio_handle.clone().or_else(fallback_tokio_handle)
}

fn spawn_cancellable_async<F>(
    ctx: &ReaderThreadCtx,
    handle: tokio::runtime::Handle,
    req_id: String,
    timeout_ms: u64,
    fut: F,
) where
    F: std::future::Future<Output = Result<Value, BridgeError>> + Send + 'static,
{
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
    if let Ok(mut tokens) = ctx.cancel_tokens.lock() {
        tokens.insert(req_id.clone(), cancel_tx);
    }
    let session = Arc::clone(&ctx.session);
    let cmd_tx = ctx.cmd_tx.clone();
    let cancel_tokens = Arc::clone(&ctx.cancel_tokens);
    let id_for_task = req_id.clone();

    handle.spawn(async move {
        let outcome = tokio::select! {
            _ = cancel_rx => {
                // `bridge.cancel` already sent PLUGIN_BRIDGE_CANCELLED for this request.
                return;
            }
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                Err(BridgeError::new(BridgeErrorCode::Timeout, "bridge request timed out"))
            }
            res = fut => res,
        };
        if let Ok(mut tokens) = cancel_tokens.lock() {
            tokens.remove(&id_for_task);
        }
        if let Ok(mut sess) = session.lock() {
            if let Some(resp_json) = sess.complete_request(&id_for_task, outcome) {
                let _ = cmd_tx.send(ChildCommand::EvalBridge {
                    json_payload: resp_json,
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Standalone `tao` + `wry` OS child window implementation
// ---------------------------------------------------------------------------

#[cfg(feature = "web-extension-window")]
mod child_impl {
    use std::borrow::Cow;
    use std::fs;
    use std::io::{self, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use rushhush_core::plugin_bridge::{
        build_host_dispatch_js, is_same_plugin_origin, plugin_entry_wry_url,
        PluginProtocolHandler, CUSTOM_PROTOCOL_SCHEME,
    };
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::window::WindowBuilder;
    use wry::{NewWindowResponse, PermissionResponse, WebViewBuilder};

    use super::{
        read_line_bounded, ChildBootstrapConfig, ChildCommand, ChildEvent, MAX_IPC_LINE_BYTES,
    };

    fn create_ephemeral_data_dir(plugin_id: &str) -> PathBuf {
        let safe_id: String = plugin_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(32)
            .collect();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rushhush-webext-{safe_id}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn emit_event(stdout_lock: &Arc<Mutex<io::Stdout>>, ev: &ChildEvent) {
        if let Ok(line) = serde_json::to_string(ev) {
            if let Ok(mut out) = stdout_lock.lock() {
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
        }
    }

    fn cleanup_temp_dir(dir: &Path) {
        // WebView2 on Windows may briefly hold a lock for a few ms after drop; retry lightly.
        for _ in 0..5 {
            if fs::remove_dir_all(dir).is_ok() || !dir.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn run_child_window() -> i32 {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin);
        let Ok(Some(boot_line)) = read_line_bounded(&mut reader, MAX_IPC_LINE_BYTES) else {
            return 1;
        };
        if boot_line.is_empty() {
            return 1;
        }
        let Ok(cfg) = serde_json::from_str::<ChildBootstrapConfig>(boot_line.trim_end()) else {
            return 1;
        };

        let Ok(protocol_handler) =
            PluginProtocolHandler::new(&cfg.plugin_id, cfg.package_dir, cfg.registered_files)
        else {
            return 1;
        };
        let protocol_handler = Arc::new(protocol_handler);
        let stdout_lock = Arc::new(Mutex::new(io::stdout()));

        let event_loop = EventLoopBuilder::<ChildCommand>::with_user_event().build();
        let proxy = event_loop.create_proxy();

        // Spawn stdin command reader thread: parent commands -> tao UserEvent.
        thread::Builder::new()
            .name("rh-webext-child-rx".to_string())
            .spawn(move || loop {
                match read_line_bounded(&mut reader, MAX_IPC_LINE_BYTES) {
                    Ok(None) | Err(_) => {
                        let _ = proxy.send_event(ChildCommand::BeginClose {
                            closing_event_json: None,
                            grace_ms: 0,
                        });
                        break;
                    }
                    Ok(Some(line)) => {
                        if line.is_empty() {
                            continue;
                        }
                        if let Ok(cmd) = serde_json::from_str::<ChildCommand>(line.trim_end()) {
                            let is_close = matches!(cmd, ChildCommand::BeginClose { .. });
                            let _ = proxy.send_event(cmd);
                            if is_close {
                                break;
                            }
                        }
                    }
                }
            })
            .ok();

        let Ok(window) = WindowBuilder::new()
            .with_title(&cfg.initial_title)
            .with_inner_size(LogicalSize::new(920.0, 640.0))
            .with_min_inner_size(LogicalSize::new(360.0, 260.0))
            .with_visible(true)
            .build(&event_loop)
        else {
            return 1;
        };

        let temp_data_dir = create_ephemeral_data_dir(&cfg.plugin_id);
        #[cfg(target_os = "windows")]
        let mut web_context = wry::WebContext::new(Some(temp_data_dir.clone()));

        let nav_origin = cfg.expected_origin.clone();
        let ipc_stdout = Arc::clone(&stdout_lock);
        let proto_handler = Arc::clone(&protocol_handler);
        let entry_url = plugin_entry_wry_url(&cfg.plugin_id, &cfg.ui_entry);

        #[cfg(target_os = "windows")]
        let builder = WebViewBuilder::new_with_web_context(&mut web_context);
        #[cfg(not(target_os = "windows"))]
        let builder = WebViewBuilder::new();

        let builder = builder
            .with_incognito(true)
            .with_devtools(cfg.dev_mode)
            .with_clipboard(false)
            .with_background_color((0x36, 0x39, 0x3E, 0xFF))
            .with_hotkeys_zoom(false)
            .with_back_forward_navigation_gestures(false)
            .with_general_autofill_enabled(false)
            // Spec §2.5 rule 3: deny ALL WebView device/media/notification/FS permissions.
            .with_permission_handler(|_kind| PermissionResponse::Deny)
            // Spec §2.5 rule 2: deny ALL downloads.
            .with_download_started_handler(|_, _| false)
            // Spec §2.5 rule 1: deny target="_blank" & window.open.
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            // Prevent OS file drag-drop path leakage.
            .with_drag_drop_handler(|_| true)
            // Spec §2.5 rule 1: allow navigation ONLY within this plugin's own origin.
            .with_navigation_handler(move |url| is_same_plugin_origin(&url, &nav_origin))
            // Spec §2.2 & §2.4: custom protocol serving ONLY verified hashes.json files
            // with strict CSP & security headers on EVERY response.
            .with_custom_protocol(CUSTOM_PROTOCOL_SCHEME.to_string(), move |_id, req| {
                let method = req.method().as_str();
                let uri = req.uri().to_string();
                let resp = proto_handler.handle_request(method, &uri);
                let mut http_builder = http::Response::builder().status(resp.status);
                for (k, v) in resp.headers {
                    http_builder = http_builder.header(k.as_str(), v.as_str());
                }
                http_builder
                    .body(Cow::Owned(resp.body))
                    .unwrap_or_else(|_| {
                        http::Response::builder()
                            .status(500)
                            .header(
                                "Content-Security-Policy",
                                rushhush_core::plugin_bridge::STRICT_CSP_HEADER,
                            )
                            .body(Cow::Borrowed(&b"Internal Error"[..]))
                            .unwrap()
                    })
            })
            // Spec §2.3, §5, §6: inject frozen RushHushPluginBridge + 37 --rh-* CSS vars.
            .with_initialization_script(&cfg.init_script)
            // Spec §2.3 & §7 rule 1: forward real WebView source URL + IPC payload to parent.
            .with_ipc_handler(move |req| {
                let source_url = req.uri().to_string();
                let payload = req.into_body();
                emit_event(
                    &ipc_stdout,
                    &ChildEvent::IpcMessage {
                        source_url,
                        payload,
                    },
                );
            })
            .with_url(&entry_url);

        #[cfg(target_os = "windows")]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            builder
                .with_https_scheme(true)
                .with_theme(wry::Theme::Dark)
                .with_browser_accelerator_keys(cfg.dev_mode)
                .with_default_context_menus(cfg.dev_mode)
        };

        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let webview_res = builder.build(&window);

        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let webview_res = {
            use tao::platform::unix::WindowExtUnix;
            use wry::WebViewBuilderExtUnix;
            if let Some(vbox) = window.default_vbox() {
                builder.build_gtk(vbox)
            } else {
                builder.build_gtk(window.gtk_window())
            }
        };

        let Ok(webview) = webview_res else {
            cleanup_temp_dir(&temp_data_dir);
            return 1;
        };

        let receiver_name = cfg.receiver_name;
        let mut window_opt = Some(window);
        let mut webview_opt = Some(webview);
        let mut close_deadline: Option<Instant> = None;
        let mut close_requested_sent = false;
        let mut last_vis_state: Option<(bool, bool)> = None;

        event_loop.run(move |event, _, control_flow| {
            *control_flow = match close_deadline {
                Some(dl) => ControlFlow::WaitUntil(dl),
                None => ControlFlow::Wait,
            };

            let finish_and_exit = |webview_opt: &mut Option<wry::WebView>,
                                   window_opt: &mut Option<tao::window::Window>,
                                   control_flow: &mut ControlFlow| {
                // Explicitly destroy WebView before Window so WebView2 / WebKitGTK
                // releases all handles cleanly prior to process exit.
                let _ = webview_opt.take();
                let _ = window_opt.take();
                cleanup_temp_dir(&temp_data_dir);
                emit_event(&stdout_lock, &ChildEvent::Closed);
                *control_flow = ControlFlow::Exit;
            };

            if let Some(dl) = close_deadline {
                if Instant::now() >= dl {
                    finish_and_exit(&mut webview_opt, &mut window_opt, control_flow);
                    return;
                }
            }

            match event {
                Event::UserEvent(cmd) => match cmd {
                    ChildCommand::EvalBridge { json_payload } => {
                        if let Some(wv) = &webview_opt {
                            let js = build_host_dispatch_js(&receiver_name, &json_payload);
                            let _ = wv.evaluate_script(&js);
                        }
                    }
                    ChildCommand::SetTitle { title } => {
                        if let Some(win) = &window_opt {
                            win.set_title(&title);
                        }
                    }
                    ChildCommand::BeginClose {
                        closing_event_json,
                        grace_ms,
                    } => {
                        if let (Some(ev_json), Some(wv)) = (closing_event_json, &webview_opt) {
                            let js = build_host_dispatch_js(&receiver_name, &ev_json);
                            let _ = wv.evaluate_script(&js);
                        }
                        if grace_ms == 0 {
                            finish_and_exit(&mut webview_opt, &mut window_opt, control_flow);
                        } else {
                            let dl = Instant::now() + Duration::from_millis(grace_ms.min(1000));
                            close_deadline = Some(dl);
                            *control_flow = ControlFlow::WaitUntil(dl);
                        }
                    }
                },
                Event::WindowEvent { event: win_ev, .. } => match win_ev {
                    WindowEvent::CloseRequested => {
                        if close_requested_sent {
                            finish_and_exit(&mut webview_opt, &mut window_opt, control_flow);
                        } else {
                            close_requested_sent = true;
                            emit_event(&stdout_lock, &ChildEvent::CloseRequested);
                            let dl = Instant::now() + Duration::from_millis(1000);
                            close_deadline = Some(dl);
                            *control_flow = ControlFlow::WaitUntil(dl);
                        }
                    }
                    WindowEvent::Focused(focused) => {
                        let visible = window_opt
                            .as_ref()
                            .map(|w| w.is_visible() && !w.is_minimized())
                            .unwrap_or(false);
                        let state = (visible, focused);
                        if last_vis_state != Some(state) {
                            last_vis_state = Some(state);
                            emit_event(
                                &stdout_lock,
                                &ChildEvent::VisibilityChanged { visible, focused },
                            );
                        }
                    }
                    WindowEvent::Resized(_) => {
                        if let Some(w) = &window_opt {
                            let visible = w.is_visible() && !w.is_minimized();
                            let focused = w.is_focused();
                            let state = (visible, focused);
                            if last_vis_state != Some(state) {
                                last_vis_state = Some(state);
                                emit_event(
                                    &stdout_lock,
                                    &ChildEvent::VisibilityChanged { visible, focused },
                                );
                            }
                        }
                    }
                    WindowEvent::Destroyed => {
                        finish_and_exit(&mut webview_opt, &mut window_opt, control_flow);
                    }
                    _ => {}
                },
                _ => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rushhush_core::plugin_package::{
        HashesManifest, InstalledPackageRecord, NormalizedManifest, PluginPlatform, PluginUiConfig,
        PluginUiMode, SignatureStatus,
    };

    fn fake_verified(kind: PluginKind, permissions: Vec<&str>) -> VerifiedInstalledPackage {
        let perms: Vec<String> = permissions.into_iter().map(str::to_string).collect();
        let record = InstalledPackageRecord {
            id: "community.demo".into(),
            version: "0.1.0".into(),
            api_version: 2,
            kind,
            name: "Demo".into(),
            description: String::new(),
            platforms: vec![PluginPlatform::Desktop],
            permissions: perms.clone(),
            capabilities: Vec::new(),
            ui_mode: if kind == PluginKind::WebExtension {
                PluginUiMode::Webview
            } else {
                PluginUiMode::None
            },
            ui_slots: vec!["StandaloneWindow".into()],
            signature_status: SignatureStatus::Unsigned,
            key_id: None,
            registry_url: None,
            server_url: None,
            package_sha256: "0".repeat(64),
            installed_at: "2026-12-23T12:00:00Z".into(),
            package_dir: PathBuf::from("."),
        };
        let manifest = NormalizedManifest {
            id: "community.demo".into(),
            name: "Demo".into(),
            version: "0.1.0".into(),
            api_version: 2,
            original_api_version: 2,
            kind,
            platforms: vec![PluginPlatform::Desktop],
            description: String::new(),
            author: None,
            license: None,
            homepage: None,
            min_desktop_version: None,
            min_server_version: None,
            entrypoint: if kind == PluginKind::Wasm {
                Some("plugin.wasm".into())
            } else {
                None
            },
            entrypoints: BTreeMap::new(),
            ui: PluginUiConfig {
                mode: if kind == PluginKind::WebExtension {
                    PluginUiMode::Webview
                } else {
                    PluginUiMode::None
                },
                entry: if kind == PluginKind::WebExtension {
                    Some("ui/index.html".into())
                } else {
                    None
                },
                slots: vec!["StandaloneWindow".into()],
            },
            permissions: perms,
            capabilities: Vec::new(),
            fallback: None,
            limits: None,
            auto_start: false,
            legacy_sha256: BTreeMap::new(),
        };
        VerifiedInstalledPackage {
            record,
            manifest,
            hashes: HashesManifest {
                schema_version: 1,
                algorithm: "sha256".into(),
                files: BTreeMap::new(),
            },
            signature_status: SignatureStatus::Unsigned,
            key_id: None,
            package_dir: PathBuf::from("."),
            entrypoint_path: PathBuf::from("ui/index.html"),
        }
    }

    #[test]
    fn manager_starts_empty_and_rejects_non_webext_or_sidecar_permissions() {
        let mut mgr = WebExtWindowManager::new(PluginKvStore::new(std::env::temp_dir()));
        assert!(mgr.open_plugin_ids().is_empty());
        assert!(!mgr.is_open("community.demo"));
        assert!(!mgr.close_plugin("community.demo", ClosingReason::UserClosed));
        assert!(mgr.audit_logs("community.demo").is_empty());
        mgr.push_event(
            "community.demo",
            BridgeEventKind::ThemeChanged,
            json!({}),
            None,
        );

        // When compiled with feature enabled, non-web-extension & forbidden perms are
        // rejected cleanly before spawning any child process.
        if mgr.is_supported() {
            let wasm_err = mgr
                .open_plugin(OpenWebExtRequest {
                    package: fake_verified(PluginKind::Wasm, vec![]),
                    granted_permissions: vec![],
                    launch_source: LaunchSource::User,
                    launch_slot: None,
                    fixed_channel_id: None,
                    dev_mode: false,
                    locale: "zh-CN".into(),
                })
                .unwrap_err();
            assert_eq!(wasm_err.code, PluginErrorCode::PluginManifestInvalid);

            let ipc_err = mgr
                .open_plugin(OpenWebExtRequest {
                    package: fake_verified(PluginKind::WebExtension, vec!["ipc.control"]),
                    granted_permissions: vec!["ipc.control".into()],
                    launch_source: LaunchSource::User,
                    launch_slot: None,
                    fixed_channel_id: None,
                    dev_mode: false,
                    locale: "zh-CN".into(),
                })
                .unwrap_err();
            assert_eq!(ipc_err.code, PluginErrorCode::PluginManifestInvalid);
            assert!(mgr.open_plugin_ids().is_empty());
        }
    }

    #[test]
    fn read_line_bounded_caps_oversized_lines_and_recovers() {
        let input = b"ok-line\n0123456789abcdef0123456789\nafter\n";
        let mut cursor = std::io::Cursor::new(&input[..]);
        assert_eq!(
            read_line_bounded(&mut cursor, 12).unwrap().as_deref(),
            Some("ok-line\n")
        );
        // Oversized middle line is drained and returned as empty string.
        assert_eq!(
            read_line_bounded(&mut cursor, 12).unwrap().as_deref(),
            Some("")
        );
        // Subsequent valid line is read cleanly.
        assert_eq!(
            read_line_bounded(&mut cursor, 12).unwrap().as_deref(),
            Some("after\n")
        );
        assert_eq!(read_line_bounded(&mut cursor, 12).unwrap(), None);
    }
}
