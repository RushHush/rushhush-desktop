//! Sandboxed `wasmtime` WebAssembly plugin runtime for RushHush Desktop (Plugin V2 · Phase 2A).
//!
//! # Security & Sandbox Guarantees
//! - **Zero WebView**: supports `ui.mode: "none"`, `ui.mode: "declarative"` (reusing V1
//!   `UiSpec` / `UiNode` validation and `PluginUiDrafts`), and `ui.mode: "canvas"` (bounded 2D
//!   vector draw lists rendered via `iced::widget::canvas`).
//! - **Load-time re-verification**: every load/start/reload re-verifies the installed `.rhplugin`
//!   package via [`PluginPackageManager::load_verified_package`] (manifest, `hashes.json`,
//!   strict Ed25519 signature, trust & revocation sets, developer-mode gate, symlink/path safety)
//!   and re-hashes the `.wasm` bytes in memory before compilation to eliminate TOCTOU races.
//! - **No WASI / FS / Network**: only functions from the `"rushhush"` host module explicitly
//!   granted by `manifest.permissions` (and `ui.mode == "declarative"` for UI imports) are
//!   linkable. Any unknown module, WASI import, unauthorized import, or memory/table/global import
//!   is rejected before instantiation.
//! - **Fuel & Memory Circuit Breakers**: enables `wasmtime` deterministic instruction fuel
//!   (`Config::consume_fuel(true)`), epoch interruption (`Config::epoch_interruption(true)`),
//!   and `StoreLimitsBuilder` linear memory limits (`min(manifest.limits.maxMemoryMiB, hostCap)`
//!   with `trap_on_grow_failure(true)`).
//! - **Crash Isolation**: every guest invocation runs inside `catch_unwind` with staged side
//!   effects (KV flush and UI updates commit only after a successful guest call). Any trap,
//!   fuel exhaustion, memory overflow, or panic isolates cleanly to that plugin.
//!
//! # Guest ABI (`module "rushhush"`, ABI v1 — aligned with `rushhush-server` `wazero` host)
//!
//! Guest exports:
//! - `memory` (required if `rh_on_event` or `rh_on_ui_action` is exported, or when calling imports
//!   that pass guest pointers)
//! - `rh_alloc(len: i32) -> ptr: i32` (required when `rh_on_event` or `rh_on_ui_action` is exported)
//! - `rh_init() -> i32` (optional; called once on start; non-zero fails startup)
//! - `rh_on_event(kind: i32, ptr: i32, len: i32) -> i32` (optional; JSON UTF-8 event payload)
//! - `rh_on_ui_action(ptr: i32, len: i32) -> i32` (optional; desktop declarative UI action callback;
//!   when absent, `rh_on_event(EVENT_UI_ACTION, ...)` is used if `ui.slots` is granted)
//! - `rh_shutdown() -> ()` (optional; best-effort cleanup hook on graceful stop)
//!
//! Host imports (module `"rushhush"`):
//! - `log(level: i32, ptr: i32, len: i32)` — always allowed (`0=debug 1=info 2=warn 3=error`;
//!   `<= 4 KiB`/line, `<= 32` lines/call)
//! - `kv_get(kptr, klen, vptr, vcap: i32) -> i32` — `storage.kv` (len, `-1` not found, `-2` bad args)
//! - `kv_set(kptr, klen, vptr, vlen: i32) -> i32` — `storage.kv` (`0` ok, `-2` bad args, `-3` quota)
//! - `kv_delete(kptr, klen: i32) -> i32` — `storage.kv` (`0` deleted, `-1` not found, `-2` bad args)
//! - `ui_publish(sptr, slen, nptr, nlen: i32) -> i32` — `ui.slots` + `ui.mode == "declarative"`
//!   (`0` ok, `-2` bad args / invalid `UiSpec`, `-3` undeclared slot or per-call budget exceeded)
//! - `ui_clear(sptr, slen: i32) -> i32` — `ui.slots` + `ui.mode == "declarative"` (`slen == 0`
//!   clears all slots for this plugin; `0` ok, `-2` bad args, `-3` undeclared slot / budget)
//! - `canvas_publish(sptr, slen, cptr, clen: i32) -> i32` — `ui.slots` + `ui.mode == "canvas"`
//!   (JSON `CanvasDrawList`; `0` ok, `-2` bad args / invalid draw list, `-3` undeclared slot / budget)
//! - `canvas_clear(sptr, slen: i32) -> i32` — `ui.slots` + `ui.mode == "canvas"` (`slen == 0`
//!   clears all slots for this plugin; `0` ok, `-2` bad args, `-3` undeclared slot / budget)
//! - `message_send(cptr, clen, tptr, tlen: i32) -> i32` — `message.send` (aligned with server
//!   `wazero` ABI so cross-platform `["server", "desktop"]` `.wasm` modules link cleanly;
//!   `0` queued, `-2` bad args, `-3` per-call limit)

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use wasmtime::{
    Caller, Config, Engine, Extern, ExternType, Instance, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, Trap, TypedFunc, ValType,
};

use crate::plugin_ipc::UiActionPayload;
use crate::plugin_package::{
    NormalizedManifest, PluginKind, PluginPackageManager, PluginPlatform, PluginUiMode,
    SignatureStatus, VerifiedInstalledPackage, VerifyOptions,
};
use crate::plugin_ui::{
    validate_canvas_draw_list, validate_ui_spec, CanvasDrawList, PluginSlot, UiNode,
};

/// Host import module name (identical to `rushhush-server/internal/pluginhost`).
pub const WASM_HOST_MODULE: &str = "rushhush";
/// Guest ABI version.
pub const WASM_ABI_VERSION: u32 = 1;

// Event kinds delivered to `rh_on_event(kind, ptr, len) -> i32`.
// Kinds 1 and 2 match `rushhush-server/internal/pluginhost` verbatim.
pub const EVENT_MESSAGE_CREATED: u32 = 1;
pub const EVENT_CHANNEL: u32 = 2;
pub const EVENT_VOICE_STATE: u32 = 3;
pub const EVENT_UI_ACTION: u32 = 4;
pub const EVENT_CUSTOM: u32 = 5;

// Sandbox defaults & hard caps.
pub const DEFAULT_MAX_MEMORY_MIB: u32 = 64;
pub const HARD_MAX_MEMORY_MIB: u32 = 512;
pub const DEFAULT_MAX_FUEL_PER_CALL: u64 = 50_000_000;
pub const HARD_MAX_FUEL_PER_CALL: u64 = 500_000_000;
pub const MIN_FUEL_PER_CALL: u64 = 1_000;
pub const DEFAULT_CALL_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_EVENT_QUEUE_SIZE: usize = 64;

// Per-call host import quotas (aligned with server `wazero` host).
pub const MAX_LOG_BYTES: usize = 4 * 1024;
pub const MAX_LOGS_PER_CALL: usize = 32;
pub const MAX_RECENT_LOGS: usize = 120;
pub const MAX_EVENT_BYTES: usize = 64 * 1024;
pub const MAX_UI_JSON_BYTES: usize = 256 * 1024;
pub const MAX_UI_UPDATES_PER_CALL: usize = 16;
pub const MAX_SENDS_PER_CALL: usize = 5;
pub const MAX_CHANNEL_ID_BYTES: usize = 128;
pub const MAX_MESSAGE_BYTES: usize = 4_000;

// Persistent `storage.kv` quotas (aligned with server `internal/pluginhost/kv.go`).
pub const KV_MAX_KEY_BYTES: usize = 256;
pub const KV_MAX_VALUE_BYTES: usize = 64 * 1024;
pub const KV_MAX_KEYS: usize = 1024;
pub const KV_MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Upper bound on persisted `kv.json` file size (1 MiB binary ~ 1.33 MiB base64 + JSON overhead).
pub const KV_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Upper bound on raw `.wasm` module bytes before Cranelift compilation.
pub const MAX_WASM_MODULE_BYTES: usize = 32 * 1024 * 1024;

const WASM_PAGE_BYTES: u64 = 65_536;
const MAX_TABLE_ELEMENTS: usize = 10_000;
const MAX_TABLES: usize = 4;
const MAX_MEMORIES: usize = 1;
const MAX_INSTANCES: usize = 1;

/// Event kinds routed to `rh_on_event` with their gating manifest permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasmEventKind {
    MessageCreated,
    Channel,
    VoiceState,
    UiAction,
    Custom,
}

impl WasmEventKind {
    pub fn code(self) -> u32 {
        match self {
            Self::MessageCreated => EVENT_MESSAGE_CREATED,
            Self::Channel => EVENT_CHANNEL,
            Self::VoiceState => EVENT_VOICE_STATE,
            Self::UiAction => EVENT_UI_ACTION,
            Self::Custom => EVENT_CUSTOM,
        }
    }

    pub fn required_permission(self) -> Option<&'static str> {
        match self {
            Self::MessageCreated => Some("message.read"),
            Self::Channel => Some("channel.read"),
            Self::VoiceState => Some("voice.state"),
            Self::UiAction => Some("ui.slots"),
            Self::Custom => None,
        }
    }
}

/// Structured errors produced by the desktop `wasmtime` sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmError {
    PackageVerify(String),
    UnsupportedKind(String),
    UnsupportedPlatform(String),
    UnsupportedUiMode(String),
    ImportDenied(String),
    MemoryLimitExceeded(String),
    ModuleInvalid(String),
    FuelExhausted(u64),
    CallInterrupted(String),
    Crashed(String),
    KvError(String),
}

impl fmt::Display for WasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PackageVerify(m) => write!(f, "package verification failed: {m}"),
            Self::UnsupportedKind(m) => write!(f, "unsupported plugin kind: {m}"),
            Self::UnsupportedPlatform(m) => write!(f, "unsupported platform: {m}"),
            Self::UnsupportedUiMode(m) => write!(f, "unsupported ui.mode: {m}"),
            Self::ImportDenied(m) => write!(f, "import denied: {m}"),
            Self::MemoryLimitExceeded(m) => write!(f, "memory limit exceeded: {m}"),
            Self::ModuleInvalid(m) => write!(f, "invalid wasm module: {m}"),
            Self::FuelExhausted(limit) => {
                write!(f, "fuel exhausted (per-call limit: {limit})")
            }
            Self::CallInterrupted(m) => write!(f, "execution interrupted: {m}"),
            Self::Crashed(m) => write!(f, "wasm plugin crashed: {m}"),
            Self::KvError(m) => write!(f, "plugin kv store error: {m}"),
        }
    }
}

impl std::error::Error for WasmError {}

/// Host-enforced sandbox limits for Wasm plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmHostLimits {
    /// Host upper bound for linear memory per plugin in MiB (`1..=512`, default 64).
    pub max_memory_mib: u32,
    /// Host upper bound for instruction fuel per guest call (default 50,000,000).
    pub max_fuel_per_call: u64,
    /// Backstop wall-clock deadline hint (used with epoch interruption on stop).
    pub call_timeout: Duration,
    /// Per-plugin bounded async event queue size (default 64).
    pub queue_size: usize,
    /// Desktop host SemVer used when re-verifying `minDesktopVersion`.
    pub host_version: String,
}

impl Default for WasmHostLimits {
    fn default() -> Self {
        Self {
            max_memory_mib: DEFAULT_MAX_MEMORY_MIB,
            max_fuel_per_call: DEFAULT_MAX_FUEL_PER_CALL,
            call_timeout: Duration::from_millis(DEFAULT_CALL_TIMEOUT_MS),
            queue_size: DEFAULT_EVENT_QUEUE_SIZE,
            host_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

impl WasmHostLimits {
    /// Effective linear memory cap in MiB: `min(manifest.limits.maxMemoryMiB, host_cap)`.
    pub fn effective_memory_mib(&self, manifest: &NormalizedManifest) -> u32 {
        let host_cap = self.max_memory_mib.clamp(1, HARD_MAX_MEMORY_MIB);
        match manifest.limits.as_ref().and_then(|l| l.max_memory_mib) {
            Some(m) => host_cap.min(m.max(1)),
            None => host_cap,
        }
    }

    /// Effective per-call fuel budget: `min(manifest.limits.maxFuelPerCall, host_cap)`.
    pub fn effective_fuel(&self, manifest: &NormalizedManifest) -> u64 {
        let host_cap = self
            .max_fuel_per_call
            .clamp(MIN_FUEL_PER_CALL, HARD_MAX_FUEL_PER_CALL);
        match manifest.limits.as_ref().and_then(|l| l.max_fuel_per_call) {
            Some(f) => host_cap.min(f.max(MIN_FUEL_PER_CALL)),
            None => host_cap,
        }
    }
}

/// Declarative UI mutation staged during a guest call and committed only on success.
#[derive(Debug, Clone, PartialEq)]
pub enum UiUpdateEffect {
    Publish {
        slot: PluginSlot,
        nodes: Vec<UiNode>,
    },
    ClearSlot {
        slot: PluginSlot,
    },
    ClearAll,
}

/// Outgoing message staged by `rushhush.message_send` during a guest call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingPluginMessage {
    pub channel_id: String,
    pub content: String,
}

/// Side effects collected during one successful guest invocation.
#[derive(Debug, Clone, Default)]
pub struct WasmCallEffects {
    pub logs: Vec<String>,
    pub ui_updates: Vec<UiUpdateEffect>,
    pub outgoing_messages: Vec<OutgoingPluginMessage>,
    pub fuel_consumed: u64,
}

/// Thread-safe handle to immediately interrupt a running Wasm instance via `wasmtime` epoch.
#[derive(Clone)]
pub struct WasmStopHandle {
    engine: Engine,
    stopped: Arc<AtomicBool>,
}

impl WasmStopHandle {
    /// Marks the instance stopped and increments its private engine epoch to interrupt
    /// any in-flight guest execution immediately.
    pub fn interrupt(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.engine.increment_epoch();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Persistent per-plugin KV store (wire-compatible with server `kv.json`)
// ---------------------------------------------------------------------------

/// Per-plugin persistent key/value store backing `storage.kv`.
///
/// Persists to `<plugins_dir>/<plugin_id>/kv.json` as `{ "<key>": "<standard-base64>" }`,
/// matching `rushhush-server/internal/pluginhost/kv.go` in both layout and quotas.
#[derive(Debug, Clone)]
pub struct PluginKvStore {
    path: PathBuf,
    data: BTreeMap<String, Vec<u8>>,
    total_bytes: usize,
    dirty: bool,
}

impl PluginKvStore {
    pub fn open(path: PathBuf) -> Result<Self, WasmError> {
        let mut store = Self {
            path,
            data: BTreeMap::new(),
            total_bytes: 0,
            dirty: false,
        };
        let file = match File::open(&store.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(e) => {
                return Err(WasmError::KvError(format!(
                    "failed to read '{}': {e}",
                    store.path.display()
                )))
            }
        };
        let mut raw = Vec::new();
        file.take(KV_MAX_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|e| {
                WasmError::KvError(format!("failed to read '{}': {e}", store.path.display()))
            })?;
        if raw.len() as u64 > KV_MAX_FILE_BYTES {
            return Err(WasmError::KvError(format!(
                "kv file '{}' exceeds {KV_MAX_FILE_BYTES} bytes",
                store.path.display()
            )));
        }
        let encoded: BTreeMap<String, String> = serde_json::from_slice(&raw).map_err(|e| {
            WasmError::KvError(format!("failed to parse '{}': {e}", store.path.display()))
        })?;
        if encoded.len() > KV_MAX_KEYS {
            return Err(WasmError::KvError(format!(
                "kv file '{}' exceeds {KV_MAX_KEYS} keys",
                store.path.display()
            )));
        }
        for (k, v_b64) in encoded {
            if k.is_empty() || k.len() > KV_MAX_KEY_BYTES {
                return Err(WasmError::KvError(format!(
                    "invalid key length in '{}'",
                    store.path.display()
                )));
            }
            let v = BASE64_STD.decode(&v_b64).map_err(|e| {
                WasmError::KvError(format!(
                    "invalid base64 value for key {k:?} in '{}': {e}",
                    store.path.display()
                ))
            })?;
            if v.len() > KV_MAX_VALUE_BYTES {
                return Err(WasmError::KvError(format!(
                    "value for key {k:?} exceeds {KV_MAX_VALUE_BYTES} bytes"
                )));
            }
            store.total_bytes = store.total_bytes.saturating_add(k.len() + v.len());
            if store.total_bytes > KV_MAX_TOTAL_BYTES {
                return Err(WasmError::KvError(format!(
                    "kv file '{}' exceeds {KV_MAX_TOTAL_BYTES} total bytes",
                    store.path.display()
                )));
            }
            store.data.insert(k, v);
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.data.get(key).map(Vec::as_slice)
    }

    pub fn set(&mut self, key: String, value: Vec<u8>) -> Result<(), ()> {
        if key.is_empty() || key.len() > KV_MAX_KEY_BYTES || value.len() > KV_MAX_VALUE_BYTES {
            return Err(());
        }
        let mut new_total = self.total_bytes + key.len() + value.len();
        if let Some(old) = self.data.get(&key) {
            new_total = new_total.saturating_sub(key.len() + old.len());
        } else if self.data.len() >= KV_MAX_KEYS {
            return Err(());
        }
        if new_total > KV_MAX_TOTAL_BYTES {
            return Err(());
        }
        self.data.insert(key, value);
        self.total_bytes = new_total;
        self.dirty = true;
        Ok(())
    }

    pub fn delete(&mut self, key: &str) -> bool {
        let Some(old) = self.data.remove(key) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(key.len() + old.len());
        self.dirty = true;
        true
    }

    /// Atomically persists pending writes if dirty.
    pub fn flush(&mut self) -> Result<(), WasmError> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    WasmError::KvError(format!(
                        "failed to create kv dir '{}': {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let mut encoded = BTreeMap::new();
        for (k, v) in &self.data {
            encoded.insert(k.clone(), BASE64_STD.encode(v));
        }
        let json = serde_json::to_vec(&encoded)
            .map_err(|e| WasmError::KvError(format!("serialize kv.json failed: {e}")))?;

        let mut suffix_bytes = [0u8; 8];
        if getrandom::getrandom(&mut suffix_bytes).is_err() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            suffix_bytes = (nanos as u64).to_le_bytes();
        }
        let tmp = self
            .path
            .with_extension(format!("json.tmp-{}", hex::encode(suffix_bytes)));
        fs::write(&tmp, &json)
            .map_err(|e| WasmError::KvError(format!("write temp kv file failed: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            fs::write(&self.path, &json).map_err(|e2| {
                WasmError::KvError(format!(
                    "write '{}' failed: {e} / {e2}",
                    self.path.display()
                ))
            })?;
        }
        self.dirty = false;
        Ok(())
    }
}

/// Returns the default KV persistence path `<plugins_dir>/<plugin_id>/kv.json`.
pub fn plugin_kv_path(plugins_dir: &Path, plugin_id: &str) -> PathBuf {
    plugins_dir.join(plugin_id).join("kv.json")
}

// ---------------------------------------------------------------------------
// Load-time `.wasm` byte verification (closes TOCTOU after load_verified_package)
// ---------------------------------------------------------------------------

/// Reads the verified `.wasm` entrypoint file from an installed package and re-checks
/// its exact byte length and SHA-256 digest against `pkg.hashes.files`.
pub fn read_verified_wasm_bytes(pkg: &VerifiedInstalledPackage) -> Result<Vec<u8>, WasmError> {
    if pkg.manifest.kind != PluginKind::Wasm {
        return Err(WasmError::UnsupportedKind(format!(
            "expected kind=wasm, got {}",
            pkg.manifest.kind.as_str()
        )));
    }
    if !pkg.manifest.platforms.contains(&PluginPlatform::Desktop) {
        return Err(WasmError::UnsupportedPlatform(
            "manifest platforms does not include \"desktop\"".to_string(),
        ));
    }
    let entry_rel = pkg.manifest.entrypoint.as_deref().ok_or_else(|| {
        WasmError::PackageVerify("wasm manifest missing entrypoint".to_string())
    })?;
    let expected = pkg.hashes.files.get(entry_rel).ok_or_else(|| {
        WasmError::PackageVerify(format!(
            "entrypoint {entry_rel:?} missing from verified hashes.json"
        ))
    })?;
    let file = File::open(&pkg.entrypoint_path).map_err(|e| {
        WasmError::PackageVerify(format!(
            "failed to open wasm entrypoint '{}': {e}",
            pkg.entrypoint_path.display()
        ))
    })?;
    let mut bytes = Vec::with_capacity((expected.size as usize).min(16 * 1024 * 1024));
    file.take(expected.size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            WasmError::PackageVerify(format!(
                "failed to read wasm entrypoint '{}': {e}",
                pkg.entrypoint_path.display()
            ))
        })?;
    if bytes.len() as u64 != expected.size {
        return Err(WasmError::PackageVerify(format!(
            "wasm entrypoint size mismatch (expected {}, got {})",
            expected.size,
            bytes.len()
        )));
    }
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if actual_sha != expected.sha256 {
        return Err(WasmError::PackageVerify(format!(
            "wasm entrypoint SHA-256 mismatch for {entry_rel:?}"
        )));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Store state & host import implementation
// ---------------------------------------------------------------------------

struct StoreData {
    plugin_id: String,
    limits: StoreLimits,
    kv: Option<PluginKvStore>,
    allowed_slots: BTreeSet<PluginSlot>,
    log_budget: usize,
    ui_budget: usize,
    send_budget: usize,
    call_logs: Vec<String>,
    pending_ui_updates: Vec<UiUpdateEffect>,
    pending_messages: Vec<OutgoingPluginMessage>,
}

impl StoreData {
    fn reset_call_state(&mut self) {
        self.log_budget = MAX_LOGS_PER_CALL;
        self.ui_budget = MAX_UI_UPDATES_PER_CALL;
        self.send_budget = MAX_SENDS_PER_CALL;
        self.call_logs.clear();
        self.pending_ui_updates.clear();
        self.pending_messages.clear();
    }

    fn take_effects(&mut self, fuel_consumed: u64) -> WasmCallEffects {
        WasmCallEffects {
            logs: std::mem::take(&mut self.call_logs),
            ui_updates: std::mem::take(&mut self.pending_ui_updates),
            outgoing_messages: std::mem::take(&mut self.pending_messages),
            fuel_consumed,
        }
    }

    fn discard_pending_effects(&mut self) {
        self.call_logs.clear();
        self.pending_ui_updates.clear();
        self.pending_messages.clear();
    }
}

fn guest_memory(caller: &mut Caller<'_, StoreData>) -> Option<Memory> {
    caller.get_export("memory").and_then(Extern::into_memory)
}

fn read_guest_bytes(
    caller: &mut Caller<'_, StoreData>,
    ptr: i32,
    len: i32,
    max_len: usize,
) -> Option<Vec<u8>> {
    if len < 0 {
        return None;
    }
    let len_usize = len as usize;
    if len_usize > max_len {
        return None;
    }
    let start = (ptr as u32) as usize;
    let end = start.checked_add(len_usize)?;
    let mem = guest_memory(caller)?;
    let data = mem.data(&caller);
    if end > data.len() {
        return None;
    }
    Some(data[start..end].to_vec())
}

fn write_guest_bytes(caller: &mut Caller<'_, StoreData>, ptr: i32, bytes: &[u8]) -> bool {
    let start = (ptr as u32) as usize;
    let Some(end) = start.checked_add(bytes.len()) else {
        return false;
    };
    let Some(mem) = guest_memory(caller) else {
        return false;
    };
    let data = mem.data_mut(caller);
    if end > data.len() {
        return false;
    }
    data[start..end].copy_from_slice(bytes);
    true
}

fn has_permission(manifest: &NormalizedManifest, perm: &str) -> bool {
    manifest.permissions.iter().any(|p| p == perm)
}

fn check_i32_sig(ty: &wasmtime::FuncType, expected_params: usize, expected_results: usize) -> bool {
    ty.params().len() == expected_params
        && ty.results().len() == expected_results
        && ty.params().all(|v| matches!(v, ValType::I32))
        && ty.results().all(|v| matches!(v, ValType::I32))
}

/// Validates module imports (allowlist + permission check), exported memory minimums,
/// and guest ABI export signatures prior to instantiation.
fn validate_compiled_module(
    module: &Module,
    manifest: &NormalizedManifest,
    max_memory_pages: u64,
) -> Result<(), WasmError> {
    let allow_kv = has_permission(manifest, "storage.kv");
    let allow_ui = manifest.ui.mode == PluginUiMode::Declarative
        && has_permission(manifest, "ui.slots");
    let allow_canvas = manifest.ui.mode == PluginUiMode::Canvas
        && has_permission(manifest, "ui.slots");
    let allow_msg_send = has_permission(manifest, "message.send");

    let mut denied_imports = Vec::new();
    for import in module.imports() {
        let mod_name = import.module();
        let name = import.name();
        let func_ty = match import.ty() {
            ExternType::Func(f) => f,
            ExternType::Memory(_) => {
                denied_imports.push(format!("{mod_name}.{name} (memory imports forbidden)"));
                continue;
            }
            ExternType::Table(_) => {
                denied_imports.push(format!("{mod_name}.{name} (table imports forbidden)"));
                continue;
            }
            ExternType::Global(_) => {
                denied_imports.push(format!("{mod_name}.{name} (global imports forbidden)"));
                continue;
            }
            ExternType::Tag(_) => {
                denied_imports.push(format!("{mod_name}.{name} (tag imports forbidden)"));
                continue;
            }
        };

        if mod_name != WASM_HOST_MODULE {
            denied_imports.push(format!("{mod_name}.{name} (forbidden host module)"));
            continue;
        }

        match name {
            "log" => {
                if !check_i32_sig(&func_ty, 3, 0) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.log has wrong signature (expected (i32, i32, i32) -> ())"
                            .to_string(),
                    ));
                }
            }
            "kv_get" => {
                if !allow_kv {
                    denied_imports
                        .push("rushhush.kv_get (requires permission storage.kv)".to_string());
                } else if !check_i32_sig(&func_ty, 4, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.kv_get has wrong signature".to_string(),
                    ));
                }
            }
            "kv_set" => {
                if !allow_kv {
                    denied_imports
                        .push("rushhush.kv_set (requires permission storage.kv)".to_string());
                } else if !check_i32_sig(&func_ty, 4, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.kv_set has wrong signature".to_string(),
                    ));
                }
            }
            "kv_delete" => {
                if !allow_kv {
                    denied_imports
                        .push("rushhush.kv_delete (requires permission storage.kv)".to_string());
                } else if !check_i32_sig(&func_ty, 2, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.kv_delete has wrong signature".to_string(),
                    ));
                }
            }
            "ui_publish" => {
                if !allow_ui {
                    denied_imports.push(
                        "rushhush.ui_publish (requires ui.mode=declarative and permission ui.slots)"
                            .to_string(),
                    );
                } else if !check_i32_sig(&func_ty, 4, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.ui_publish has wrong signature".to_string(),
                    ));
                }
            }
            "ui_clear" => {
                if !allow_ui {
                    denied_imports.push(
                        "rushhush.ui_clear (requires ui.mode=declarative and permission ui.slots)"
                            .to_string(),
                    );
                } else if !check_i32_sig(&func_ty, 2, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.ui_clear has wrong signature".to_string(),
                    ));
                }
            }
            "canvas_publish" => {
                if !allow_canvas {
                    denied_imports.push(
                        "rushhush.canvas_publish (requires ui.mode=canvas and permission ui.slots)"
                            .to_string(),
                    );
                } else if !check_i32_sig(&func_ty, 4, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.canvas_publish has wrong signature".to_string(),
                    ));
                }
            }
            "canvas_clear" => {
                if !allow_canvas {
                    denied_imports.push(
                        "rushhush.canvas_clear (requires ui.mode=canvas and permission ui.slots)"
                            .to_string(),
                    );
                } else if !check_i32_sig(&func_ty, 2, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.canvas_clear has wrong signature".to_string(),
                    ));
                }
            }
            "message_send" => {
                if !allow_msg_send {
                    denied_imports.push(
                        "rushhush.message_send (requires permission message.send)".to_string(),
                    );
                } else if !check_i32_sig(&func_ty, 4, 1) {
                    return Err(WasmError::ModuleInvalid(
                        "import rushhush.message_send has wrong signature".to_string(),
                    ));
                }
            }
            _ => {
                denied_imports.push(format!("{mod_name}.{name} (unknown import)"));
            }
        }
    }
    if !denied_imports.is_empty() {
        return Err(WasmError::ImportDenied(denied_imports.join(", ")));
    }

    let mut has_exported_memory = false;
    let mut has_alloc = false;
    let mut has_on_event = false;
    let mut has_on_ui_action = false;

    for export in module.exports() {
        match export.ty() {
            ExternType::Memory(mem_ty) => {
                if mem_ty.is_64() {
                    return Err(WasmError::ModuleInvalid(format!(
                        "export memory {:?} uses unsupported memory64",
                        export.name()
                    )));
                }
                if mem_ty.minimum() > max_memory_pages {
                    return Err(WasmError::MemoryLimitExceeded(format!(
                        "memory {:?} declares {} pages (cap is {} pages)",
                        export.name(),
                        mem_ty.minimum(),
                        max_memory_pages
                    )));
                }
                if let Some(max) = mem_ty.maximum() {
                    if max > max_memory_pages {
                        return Err(WasmError::MemoryLimitExceeded(format!(
                            "memory {:?} declares max {} pages (cap is {} pages)",
                            export.name(),
                            max,
                            max_memory_pages
                        )));
                    }
                }
                if export.name() == "memory" {
                    has_exported_memory = true;
                }
            }
            ExternType::Func(func_ty) => match export.name() {
                "rh_alloc" => {
                    if !check_i32_sig(&func_ty, 1, 1) {
                        return Err(WasmError::ModuleInvalid(
                            "export rh_alloc must have signature (i32) -> (i32)".to_string(),
                        ));
                    }
                    has_alloc = true;
                }
                "rh_init" => {
                    if !check_i32_sig(&func_ty, 0, 1) {
                        return Err(WasmError::ModuleInvalid(
                            "export rh_init must have signature () -> (i32)".to_string(),
                        ));
                    }
                }
                "rh_on_event" => {
                    if !check_i32_sig(&func_ty, 3, 1) {
                        return Err(WasmError::ModuleInvalid(
                            "export rh_on_event must have signature (i32, i32, i32) -> (i32)"
                                .to_string(),
                        ));
                    }
                    has_on_event = true;
                }
                "rh_on_ui_action" => {
                    if !check_i32_sig(&func_ty, 2, 1) {
                        return Err(WasmError::ModuleInvalid(
                            "export rh_on_ui_action must have signature (i32, i32) -> (i32)"
                                .to_string(),
                        ));
                    }
                    has_on_ui_action = true;
                }
                "rh_shutdown" => {
                    if !check_i32_sig(&func_ty, 0, 0) {
                        return Err(WasmError::ModuleInvalid(
                            "export rh_shutdown must have signature () -> ()".to_string(),
                        ));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    if (has_on_event || has_on_ui_action) && (!has_exported_memory || !has_alloc) {
        return Err(WasmError::ModuleInvalid(
            "rh_on_event / rh_on_ui_action requires exported memory and rh_alloc".to_string(),
        ));
    }

    Ok(())
}

fn link_host_imports(
    linker: &mut Linker<StoreData>,
    manifest: &NormalizedManifest,
) -> Result<(), WasmError> {
    // 1. Always link `rushhush.log`.
    linker
        .func_wrap(
            WASM_HOST_MODULE,
            "log",
            |mut caller: Caller<'_, StoreData>, level: i32, ptr: i32, len: i32| {
                if caller.data().log_budget == 0 {
                    return;
                }
                caller.data_mut().log_budget -= 1;
                let clamped = if len < 0 {
                    return;
                } else {
                    (len as usize).min(MAX_LOG_BYTES) as i32
                };
                let Some(bytes) = read_guest_bytes(&mut caller, ptr, clamped, MAX_LOG_BYTES) else {
                    return;
                };
                let lv = match level {
                    0 => "debug",
                    2 => "warn",
                    3 => "error",
                    _ => "info",
                };
                let msg = String::from_utf8_lossy(&bytes);
                let line = format!("[plugin:{}] {lv}: {msg}", caller.data().plugin_id);
                caller.data_mut().call_logs.push(line);
            },
        )
        .map_err(|e| WasmError::ModuleInvalid(format!("failed to link rushhush.log: {e}")))?;

    // 2. Permission-gated `storage.kv` imports.
    if has_permission(manifest, "storage.kv") {
        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "kv_get",
                |mut caller: Caller<'_, StoreData>,
                 kptr: i32,
                 klen: i32,
                 vptr: i32,
                 vcap: i32|
                 -> i32 {
                    if vcap < 0 {
                        return -2;
                    }
                    let Some(key_bytes) = read_guest_bytes(&mut caller, kptr, klen, KV_MAX_KEY_BYTES)
                    else {
                        return -2;
                    };
                    if key_bytes.is_empty() {
                        return -2;
                    }
                    let Ok(key) = std::str::from_utf8(&key_bytes) else {
                        return -2;
                    };
                    let val = match caller.data().kv.as_ref().and_then(|kv| kv.get(key)) {
                        Some(v) => v.to_vec(),
                        None => return -1,
                    };
                    let vlen = val.len();
                    if vlen <= (vcap as usize) && vlen > 0 && !write_guest_bytes(&mut caller, vptr, &val)
                    {
                        return -2;
                    }
                    i32::try_from(vlen).unwrap_or(-2)
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link kv_get: {e}")))?;

        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "kv_set",
                |mut caller: Caller<'_, StoreData>,
                 kptr: i32,
                 klen: i32,
                 vptr: i32,
                 vlen: i32|
                 -> i32 {
                    let Some(key_bytes) = read_guest_bytes(&mut caller, kptr, klen, KV_MAX_KEY_BYTES)
                    else {
                        return -2;
                    };
                    if key_bytes.is_empty() {
                        return -2;
                    }
                    let Ok(key) = String::from_utf8(key_bytes) else {
                        return -2;
                    };
                    if vlen < 0 {
                        return -2;
                    }
                    if (vlen as usize) > KV_MAX_VALUE_BYTES {
                        return -3;
                    }
                    let Some(val) = read_guest_bytes(&mut caller, vptr, vlen, KV_MAX_VALUE_BYTES)
                    else {
                        return -2;
                    };
                    let Some(kv) = caller.data_mut().kv.as_mut() else {
                        return -2;
                    };
                    match kv.set(key, val) {
                        Ok(()) => 0,
                        Err(()) => -3,
                    }
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link kv_set: {e}")))?;

        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "kv_delete",
                |mut caller: Caller<'_, StoreData>, kptr: i32, klen: i32| -> i32 {
                    let Some(key_bytes) = read_guest_bytes(&mut caller, kptr, klen, KV_MAX_KEY_BYTES)
                    else {
                        return -2;
                    };
                    if key_bytes.is_empty() {
                        return -2;
                    }
                    let Ok(key) = std::str::from_utf8(&key_bytes) else {
                        return -2;
                    };
                    let Some(kv) = caller.data_mut().kv.as_mut() else {
                        return -2;
                    };
                    if kv.delete(key) {
                        0
                    } else {
                        -1
                    }
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link kv_delete: {e}")))?;
    }

    // 3. Permission-gated declarative UI imports (`ui.slots` + `ui.mode == "declarative"`).
    if manifest.ui.mode == PluginUiMode::Declarative && has_permission(manifest, "ui.slots") {
        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "ui_publish",
                |mut caller: Caller<'_, StoreData>,
                 sptr: i32,
                 slen: i32,
                 nptr: i32,
                 nlen: i32|
                 -> i32 {
                    if caller.data().ui_budget == 0 {
                        return -3;
                    }
                    let Some(slot_bytes) = read_guest_bytes(&mut caller, sptr, slen, 64) else {
                        return -2;
                    };
                    let Ok(slot_str) = std::str::from_utf8(&slot_bytes) else {
                        return -2;
                    };
                    let Some(slot) = PluginSlot::from_str_name(slot_str) else {
                        return -2;
                    };
                    if !caller.data().allowed_slots.contains(&slot) {
                        return -3;
                    }
                    let Some(nodes_bytes) =
                        read_guest_bytes(&mut caller, nptr, nlen, MAX_UI_JSON_BYTES)
                    else {
                        return -2;
                    };
                    let Ok(nodes) = serde_json::from_slice::<Vec<UiNode>>(&nodes_bytes) else {
                        return -2;
                    };
                    if validate_ui_spec(&nodes).is_err() {
                        return -2;
                    }
                    caller.data_mut().ui_budget -= 1;
                    caller
                        .data_mut()
                        .pending_ui_updates
                        .push(UiUpdateEffect::Publish { slot, nodes });
                    0
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link ui_publish: {e}")))?;

        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "ui_clear",
                |mut caller: Caller<'_, StoreData>, sptr: i32, slen: i32| -> i32 {
                    if caller.data().ui_budget == 0 {
                        return -3;
                    }
                    if slen < 0 {
                        return -2;
                    }
                    if slen == 0 {
                        caller.data_mut().ui_budget -= 1;
                        caller
                            .data_mut()
                            .pending_ui_updates
                            .push(UiUpdateEffect::ClearAll);
                        return 0;
                    }
                    let Some(slot_bytes) = read_guest_bytes(&mut caller, sptr, slen, 64) else {
                        return -2;
                    };
                    let Ok(slot_str) = std::str::from_utf8(&slot_bytes) else {
                        return -2;
                    };
                    let Some(slot) = PluginSlot::from_str_name(slot_str) else {
                        return -2;
                    };
                    if !caller.data().allowed_slots.contains(&slot) {
                        return -3;
                    }
                    caller.data_mut().ui_budget -= 1;
                    caller
                        .data_mut()
                        .pending_ui_updates
                        .push(UiUpdateEffect::ClearSlot { slot });
                    0
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link ui_clear: {e}")))?;
    }

    // 3b. Permission-gated 2D Canvas imports (`ui.slots` + `ui.mode == "canvas"`).
    if manifest.ui.mode == PluginUiMode::Canvas && has_permission(manifest, "ui.slots") {
        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "canvas_publish",
                |mut caller: Caller<'_, StoreData>,
                 sptr: i32,
                 slen: i32,
                 cptr: i32,
                 clen: i32|
                 -> i32 {
                    if caller.data().ui_budget == 0 {
                        return -3;
                    }
                    let Some(slot_bytes) = read_guest_bytes(&mut caller, sptr, slen, 64) else {
                        return -2;
                    };
                    let Ok(slot_str) = std::str::from_utf8(&slot_bytes) else {
                        return -2;
                    };
                    let Some(slot) = PluginSlot::from_str_name(slot_str) else {
                        return -2;
                    };
                    if !caller.data().allowed_slots.contains(&slot) {
                        return -3;
                    }
                    let Some(canvas_bytes) =
                        read_guest_bytes(&mut caller, cptr, clen, MAX_UI_JSON_BYTES)
                    else {
                        return -2;
                    };
                    let Ok(draw_list) = serde_json::from_slice::<CanvasDrawList>(&canvas_bytes)
                    else {
                        return -2;
                    };
                    if validate_canvas_draw_list(&draw_list).is_err() {
                        return -2;
                    }
                    let node = UiNode::Canvas {
                        id: draw_list.id,
                        width: draw_list.width,
                        height: draw_list.height,
                        background: draw_list.background,
                        commands: draw_list.commands,
                    };
                    caller.data_mut().ui_budget -= 1;
                    caller
                        .data_mut()
                        .pending_ui_updates
                        .push(UiUpdateEffect::Publish {
                            slot,
                            nodes: vec![node],
                        });
                    0
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link canvas_publish: {e}")))?;

        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "canvas_clear",
                |mut caller: Caller<'_, StoreData>, sptr: i32, slen: i32| -> i32 {
                    if caller.data().ui_budget == 0 {
                        return -3;
                    }
                    if slen < 0 {
                        return -2;
                    }
                    if slen == 0 {
                        caller.data_mut().ui_budget -= 1;
                        caller
                            .data_mut()
                            .pending_ui_updates
                            .push(UiUpdateEffect::ClearAll);
                        return 0;
                    }
                    let Some(slot_bytes) = read_guest_bytes(&mut caller, sptr, slen, 64) else {
                        return -2;
                    };
                    let Ok(slot_str) = std::str::from_utf8(&slot_bytes) else {
                        return -2;
                    };
                    let Some(slot) = PluginSlot::from_str_name(slot_str) else {
                        return -2;
                    };
                    if !caller.data().allowed_slots.contains(&slot) {
                        return -3;
                    }
                    caller.data_mut().ui_budget -= 1;
                    caller
                        .data_mut()
                        .pending_ui_updates
                        .push(UiUpdateEffect::ClearSlot { slot });
                    0
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link canvas_clear: {e}")))?;
    }

    // 4. Permission-gated `message.send` (cross-platform ABI compatibility with server host).
    if has_permission(manifest, "message.send") {
        linker
            .func_wrap(
                WASM_HOST_MODULE,
                "message_send",
                |mut caller: Caller<'_, StoreData>,
                 cptr: i32,
                 clen: i32,
                 tptr: i32,
                 tlen: i32|
                 -> i32 {
                    let Some(ch_bytes) =
                        read_guest_bytes(&mut caller, cptr, clen, MAX_CHANNEL_ID_BYTES)
                    else {
                        return -2;
                    };
                    if ch_bytes.is_empty() {
                        return -2;
                    }
                    let Ok(channel_id) = String::from_utf8(ch_bytes) else {
                        return -2;
                    };
                    let Some(text_bytes) =
                        read_guest_bytes(&mut caller, tptr, tlen, MAX_MESSAGE_BYTES)
                    else {
                        return -2;
                    };
                    if text_bytes.is_empty() {
                        return -2;
                    }
                    let Ok(content) = String::from_utf8(text_bytes) else {
                        return -2;
                    };
                    if caller.data().send_budget == 0 {
                        return -3;
                    }
                    caller.data_mut().send_budget -= 1;
                    caller
                        .data_mut()
                        .pending_messages
                        .push(OutgoingPluginMessage {
                            channel_id,
                            content,
                        });
                    0
                },
            )
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to link message_send: {e}")))?;
    }

    Ok(())
}

fn classify_wasmtime_error(err: &wasmtime::Error, fuel_limit: u64) -> WasmError {
    if let Some(trap) = err.downcast_ref::<Trap>() {
        return match trap {
            Trap::OutOfFuel => WasmError::FuelExhausted(fuel_limit),
            Trap::Interrupt => {
                WasmError::CallInterrupted("epoch deadline reached (stopped or timed out)".into())
            }
            other => WasmError::Crashed(format!("wasm trap: {other}")),
        };
    }
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    if lower.contains("growing memory")
        || lower.contains("memory minimum size")
        || lower.contains("memory growth")
        || lower.contains("exceeds memory limit")
        || lower.contains("out of memory")
    {
        return WasmError::MemoryLimitExceeded(msg);
    }
    if lower.contains("out of fuel") || lower.contains("fuel") {
        return WasmError::FuelExhausted(fuel_limit);
    }
    if lower.contains("interrupt") || lower.contains("epoch") {
        return WasmError::CallInterrupted(msg);
    }
    WasmError::Crashed(msg)
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

// ---------------------------------------------------------------------------
// Live sandboxed Wasm plugin instance
// ---------------------------------------------------------------------------

/// One sandboxed, isolated `wasmtime` plugin instance with its own private `Engine` and `Store`.
///
/// Dropping the instance releases its compiled JIT code, linear memory, and store resources
/// immediately — enabling zero-restart hot unload/reload.
pub struct WasmPluginInstance {
    engine: Engine,
    stopped: Arc<AtomicBool>,
    store: Store<StoreData>,
    #[allow(dead_code)]
    instance: Instance,
    memory: Option<Memory>,
    rh_alloc: Option<TypedFunc<i32, i32>>,
    rh_on_event: Option<TypedFunc<(i32, i32, i32), i32>>,
    rh_on_ui_action: Option<TypedFunc<(i32, i32), i32>>,
    rh_shutdown: Option<TypedFunc<(), ()>>,
    manifest: NormalizedManifest,
    signature_status: SignatureStatus,
    key_id: Option<String>,
    memory_limit_mib: u32,
    fuel_limit: u64,
}

impl WasmPluginInstance {
    /// Re-verifies an installed `.rhplugin` package from disk via
    /// [`PluginPackageManager::load_verified_package`], validates the Wasm module against the
    /// sandbox policy, instantiates it under Fuel + Memory limits, and runs `rh_init` if present.
    pub fn load_verified(
        pkg_mgr: &PluginPackageManager,
        plugin_id: &str,
        verify_opts: &VerifyOptions,
        limits: &WasmHostLimits,
    ) -> Result<(Self, WasmCallEffects), WasmError> {
        let verified = pkg_mgr
            .load_verified_package(plugin_id, verify_opts)
            .map_err(|e| WasmError::PackageVerify(e.to_string()))?;
        let wasm_bytes = read_verified_wasm_bytes(&verified)?;
        let kv_path = plugin_kv_path(pkg_mgr.plugins_dir(), &verified.manifest.id);
        Self::from_verified_bytes(
            verified.manifest,
            &wasm_bytes,
            Some(kv_path),
            limits,
            verified.signature_status,
            verified.key_id,
        )
    }

    /// Instantiates an already-verified Wasm module with strict sandbox limits.
    pub fn from_verified_bytes(
        manifest: NormalizedManifest,
        wasm_bytes: &[u8],
        kv_path: Option<PathBuf>,
        limits: &WasmHostLimits,
        signature_status: SignatureStatus,
        key_id: Option<String>,
    ) -> Result<(Self, WasmCallEffects), WasmError> {
        if manifest.kind != PluginKind::Wasm {
            return Err(WasmError::UnsupportedKind(
                manifest.kind.as_str().to_string(),
            ));
        }
        if !manifest.platforms.contains(&PluginPlatform::Desktop) {
            return Err(WasmError::UnsupportedPlatform(
                "manifest platforms must include \"desktop\"".to_string(),
            ));
        }
        match manifest.ui.mode {
            PluginUiMode::None | PluginUiMode::Declarative | PluginUiMode::Canvas => {}
            PluginUiMode::Webview => {
                return Err(WasmError::UnsupportedUiMode(
                    "ui.mode \"webview\" is forbidden for kind=wasm plugins".to_string(),
                ));
            }
        }

        if wasm_bytes.len() > MAX_WASM_MODULE_BYTES {
            return Err(WasmError::ModuleInvalid(format!(
                "wasm module size {} bytes exceeds cap {} bytes",
                wasm_bytes.len(),
                MAX_WASM_MODULE_BYTES
            )));
        }

        let memory_limit_mib = limits.effective_memory_mib(&manifest);
        let max_memory_bytes = (memory_limit_mib as usize) * 1024 * 1024;
        let max_memory_pages = (memory_limit_mib as u64) * (1024 * 1024 / WASM_PAGE_BYTES);
        let fuel_limit = limits.effective_fuel(&manifest);

        let mut config = Config::new();
        config.consume_fuel(true);
        config.epoch_interruption(true);
        config.wasm_multi_memory(false);
        config.wasm_memory64(false);

        let engine = Engine::new(&config)
            .map_err(|e| WasmError::ModuleInvalid(format!("failed to create wasmtime engine: {e}")))?;

        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| WasmError::ModuleInvalid(format!("wasm compilation failed: {e}")))?;

        validate_compiled_module(&module, &manifest, max_memory_pages)?;

        let kv = if has_permission(&manifest, "storage.kv") {
            match kv_path {
                Some(p) => Some(PluginKvStore::open(p)?),
                None => None,
            }
        } else {
            None
        };

        let allowed_slots: BTreeSet<PluginSlot> = manifest
            .ui
            .slots
            .iter()
            .filter_map(|s| PluginSlot::from_str_name(s))
            .collect();

        let store_limits = StoreLimitsBuilder::new()
            .memory_size(max_memory_bytes)
            .table_elements(MAX_TABLE_ELEMENTS)
            .instances(MAX_INSTANCES)
            .tables(MAX_TABLES)
            .memories(MAX_MEMORIES)
            .trap_on_grow_failure(true)
            .build();

        let store_data = StoreData {
            plugin_id: manifest.id.clone(),
            limits: store_limits,
            kv,
            allowed_slots,
            log_budget: MAX_LOGS_PER_CALL,
            ui_budget: MAX_UI_UPDATES_PER_CALL,
            send_budget: MAX_SENDS_PER_CALL,
            call_logs: Vec::new(),
            pending_ui_updates: Vec::new(),
            pending_messages: Vec::new(),
        };

        let mut store = Store::new(&engine, store_data);
        store.limiter(|state| &mut state.limits);

        let mut linker = Linker::new(&engine);
        link_host_imports(&mut linker, &manifest)?;

        // Instantiate inside fuel + epoch + panic isolation (covers Wasm `start` section too).
        store.data_mut().reset_call_state();
        store
            .set_fuel(fuel_limit)
            .map_err(|e| WasmError::Crashed(format!("failed to set fuel: {e}")))?;
        store.set_epoch_deadline(1);

        let inst_result = catch_unwind(AssertUnwindSafe(|| linker.instantiate(&mut store, &module)));
        let instance = match inst_result {
            Ok(Ok(inst)) => inst,
            Ok(Err(e)) => {
                store.data_mut().discard_pending_effects();
                return Err(classify_wasmtime_error(&e, fuel_limit));
            }
            Err(panic_payload) => {
                store.data_mut().discard_pending_effects();
                return Err(WasmError::Crashed(format!(
                    "panic during instantiation: {}",
                    panic_payload_to_string(panic_payload)
                )));
            }
        };

        let start_fuel_used = fuel_limit.saturating_sub(store.get_fuel().unwrap_or(0));
        let mut combined_effects = store.data_mut().take_effects(start_fuel_used);
        if let Some(kv) = store.data_mut().kv.as_mut() {
            kv.flush()?;
        }

        let memory = instance.get_memory(&mut store, "memory");
        let rh_alloc = instance.get_typed_func::<i32, i32>(&mut store, "rh_alloc").ok();
        let rh_init = instance.get_typed_func::<(), i32>(&mut store, "rh_init").ok();
        let rh_on_event = instance
            .get_typed_func::<(i32, i32, i32), i32>(&mut store, "rh_on_event")
            .ok();
        let rh_on_ui_action = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "rh_on_ui_action")
            .ok();
        let rh_shutdown = instance.get_typed_func::<(), ()>(&mut store, "rh_shutdown").ok();

        let mut this = Self {
            engine,
            stopped: Arc::new(AtomicBool::new(false)),
            store,
            instance,
            memory,
            rh_alloc,
            rh_on_event,
            rh_on_ui_action,
            rh_shutdown,
            manifest,
            signature_status,
            key_id,
            memory_limit_mib,
            fuel_limit,
        };

        if let Some(init_fn) = rh_init {
            let init_effects = this.run_guarded(|store| {
                let code = init_fn
                    .call(store, ())
                    .map_err(|e| classify_wasmtime_error(&e, fuel_limit))?;
                if code != 0 {
                    return Err(WasmError::Crashed(format!("rh_init returned non-zero ({code})")));
                }
                Ok(())
            })?;
            combined_effects.logs.extend(init_effects.logs);
            combined_effects.ui_updates.extend(init_effects.ui_updates);
            combined_effects
                .outgoing_messages
                .extend(init_effects.outgoing_messages);
            combined_effects.fuel_consumed = combined_effects
                .fuel_consumed
                .saturating_add(init_effects.fuel_consumed);
        }

        Ok((this, combined_effects))
    }

    pub fn manifest(&self) -> &NormalizedManifest {
        &self.manifest
    }

    pub fn signature_status(&self) -> SignatureStatus {
        self.signature_status
    }

    pub fn key_id(&self) -> Option<&str> {
        self.key_id.as_deref()
    }

    pub fn memory_limit_mib(&self) -> u32 {
        self.memory_limit_mib
    }

    pub fn fuel_limit(&self) -> u64 {
        self.fuel_limit
    }

    pub fn stop_handle(&self) -> WasmStopHandle {
        WasmStopHandle {
            engine: self.engine.clone(),
            stopped: Arc::clone(&self.stopped),
        }
    }

    pub fn has_permission(&self, perm: &str) -> bool {
        has_permission(&self.manifest, perm)
    }

    pub fn supports_event_hook(&self) -> bool {
        self.rh_on_event.is_some()
    }

    pub fn supports_ui_action(&self) -> bool {
        matches!(
            self.manifest.ui.mode,
            PluginUiMode::Declarative | PluginUiMode::Canvas
        ) && self.has_permission("ui.slots")
            && (self.rh_on_ui_action.is_some() || self.rh_on_event.is_some())
    }

    pub fn kv_get(&self, key: &str) -> Option<Vec<u8>> {
        self.store
            .data()
            .kv
            .as_ref()
            .and_then(|kv| kv.get(key))
            .map(|b| b.to_vec())
    }

    fn run_guarded<F>(&mut self, f: F) -> Result<WasmCallEffects, WasmError>
    where
        F: FnOnce(&mut Store<StoreData>) -> Result<(), WasmError>,
    {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(WasmError::CallInterrupted("plugin stopped".to_string()));
        }
        let fuel_limit = self.fuel_limit;
        self.store.data_mut().reset_call_state();
        self.store
            .set_fuel(fuel_limit)
            .map_err(|e| WasmError::Crashed(format!("failed to set fuel: {e}")))?;
        self.store.set_epoch_deadline(1);

        let res = catch_unwind(AssertUnwindSafe(|| f(&mut self.store)));
        match res {
            Ok(Ok(())) => {
                let remaining = self.store.get_fuel().unwrap_or(0);
                let fuel_used = fuel_limit.saturating_sub(remaining);
                let effects = self.store.data_mut().take_effects(fuel_used);
                if let Some(kv) = self.store.data_mut().kv.as_mut() {
                    kv.flush()?;
                }
                Ok(effects)
            }
            Ok(Err(err)) => {
                self.store.data_mut().discard_pending_effects();
                Err(err)
            }
            Err(panic_payload) => {
                self.store.data_mut().discard_pending_effects();
                Err(WasmError::Crashed(format!(
                    "panic during wasm call: {}",
                    panic_payload_to_string(panic_payload)
                )))
            }
        }
    }

    fn write_payload_via_alloc(
        store: &mut Store<StoreData>,
        alloc: &TypedFunc<i32, i32>,
        memory: &Memory,
        payload: &[u8],
        fuel_limit: u64,
    ) -> Result<(i32, i32), WasmError> {
        let len_i32 = i32::try_from(payload.len())
            .map_err(|_| WasmError::Crashed("event payload exceeds i32::MAX".to_string()))?;
        let ptr_i32 = alloc
            .call(&mut *store, len_i32)
            .map_err(|e| classify_wasmtime_error(&e, fuel_limit))?;
        let start = (ptr_i32 as u32) as usize;
        let end = start.checked_add(payload.len()).ok_or_else(|| {
            WasmError::Crashed(format!(
                "rh_alloc returned overflowing buffer {start} (+{})",
                payload.len()
            ))
        })?;
        let data = memory.data_mut(&mut *store);
        if end > data.len() {
            return Err(WasmError::Crashed(format!(
                "rh_alloc returned out-of-bounds buffer {start} (+{}, mem={})",
                payload.len(),
                data.len()
            )));
        }
        if !payload.is_empty() {
            data[start..end].copy_from_slice(payload);
        }
        Ok((ptr_i32, len_i32))
    }

    /// Invokes `rh_on_event(kind, ptr, len) -> i32` if exported.
    pub fn call_on_event(&mut self, kind: u32, payload: &[u8]) -> Result<WasmCallEffects, WasmError> {
        if payload.len() > MAX_EVENT_BYTES {
            return Ok(WasmCallEffects::default());
        }
        let (Some(on_event), Some(alloc), Some(memory)) = (
            self.rh_on_event.clone(),
            self.rh_alloc.clone(),
            self.memory,
        ) else {
            return Ok(WasmCallEffects::default());
        };
        let fuel_limit = self.fuel_limit;
        let kind_i32 = kind as i32;
        self.run_guarded(|store| {
            let (ptr, len) = Self::write_payload_via_alloc(store, &alloc, &memory, payload, fuel_limit)?;
            on_event
                .call(store, (kind_i32, ptr, len))
                .map_err(|e| classify_wasmtime_error(&e, fuel_limit))?;
            Ok(())
        })
    }

    /// Dispatches a declarative `UiActionPayload` to `rh_on_ui_action(ptr, len) -> i32`,
    /// falling back to `rh_on_event(EVENT_UI_ACTION, ptr, len) -> i32` if only `rh_on_event`
    /// is exported.
    pub fn call_on_ui_action(
        &mut self,
        action: &UiActionPayload,
    ) -> Result<WasmCallEffects, WasmError> {
        if !matches!(
            self.manifest.ui.mode,
            PluginUiMode::Declarative | PluginUiMode::Canvas
        ) || !self.has_permission("ui.slots")
        {
            return Ok(WasmCallEffects::default());
        }
        let (Some(alloc), Some(memory)) = (self.rh_alloc.clone(), self.memory) else {
            return Ok(WasmCallEffects::default());
        };
        let fuel_limit = self.fuel_limit;

        if let Some(on_ui_action) = self.rh_on_ui_action.clone() {
            let payload = serde_json::to_vec(action)
                .map_err(|e| WasmError::Crashed(format!("serialize UiAction failed: {e}")))?;
            if payload.len() > MAX_EVENT_BYTES {
                return Ok(WasmCallEffects::default());
            }
            return self.run_guarded(|store| {
                let (ptr, len) =
                    Self::write_payload_via_alloc(store, &alloc, &memory, &payload, fuel_limit)?;
                on_ui_action
                    .call(store, (ptr, len))
                    .map_err(|e| classify_wasmtime_error(&e, fuel_limit))?;
                Ok(())
            });
        }

        if let Some(on_event) = self.rh_on_event.clone() {
            let envelope = serde_json::json!({
                "type": "ui.action",
                "slot": action.slot,
                "controlId": action.control_id,
                "action": action.action,
                "value": action.value,
            });
            let payload = serde_json::to_vec(&envelope)
                .map_err(|e| WasmError::Crashed(format!("serialize ui.action event failed: {e}")))?;
            if payload.len() > MAX_EVENT_BYTES {
                return Ok(WasmCallEffects::default());
            }
            return self.run_guarded(|store| {
                let (ptr, len) =
                    Self::write_payload_via_alloc(store, &alloc, &memory, &payload, fuel_limit)?;
                on_event
                    .call(store, (EVENT_UI_ACTION as i32, ptr, len))
                    .map_err(|e| classify_wasmtime_error(&e, fuel_limit))?;
                Ok(())
            });
        }

        Ok(WasmCallEffects::default())
    }

    /// Best-effort graceful shutdown hook (`rh_shutdown`) with tight fuel cap, then flushes KV.
    pub fn shutdown_best_effort(&mut self) {
        let mut shutdown_ok = true;
        if let Some(shutdown_fn) = self.rh_shutdown.clone() {
            let small_fuel = (MIN_FUEL_PER_CALL * 100).min(self.fuel_limit);
            self.store.data_mut().reset_call_state();
            if self.store.set_fuel(small_fuel).is_ok() {
                self.store.set_epoch_deadline(1);
                let res = catch_unwind(AssertUnwindSafe(|| {
                    shutdown_fn.call(&mut self.store, ())
                }));
                shutdown_ok = matches!(res, Ok(Ok(())));
            } else {
                shutdown_ok = false;
            }
            self.store.data_mut().discard_pending_effects();
        }
        if shutdown_ok {
            if let Some(kv) = self.store.data_mut().kv.as_mut() {
                let _ = kv.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_package::{PluginLimits, PluginUiConfig};

    fn test_manifest(
        id: &str,
        ui_mode: PluginUiMode,
        ui_slots: Vec<&str>,
        permissions: Vec<&str>,
        limits: Option<PluginLimits>,
    ) -> NormalizedManifest {
        NormalizedManifest {
            id: id.to_string(),
            name: format!("Test {id}"),
            version: "1.0.0".to_string(),
            api_version: 2,
            original_api_version: 2,
            kind: PluginKind::Wasm,
            platforms: vec![PluginPlatform::Desktop],
            description: String::new(),
            author: None,
            license: None,
            homepage: None,
            min_desktop_version: None,
            min_server_version: None,
            entrypoint: Some("plugin.wasm".to_string()),
            entrypoints: BTreeMap::new(),
            ui: PluginUiConfig {
                mode: ui_mode,
                entry: None,
                slots: ui_slots.into_iter().map(String::from).collect(),
            },
            permissions: permissions.into_iter().map(String::from).collect(),
            capabilities: Vec::new(),
            fallback: None,
            limits,
            auto_start: false,
            legacy_sha256: BTreeMap::new(),
        }
    }

    #[test]
    fn kv_store_quotas_and_atomic_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-wasm-kv-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("kv.json");

        let mut kv = PluginKvStore::open(path.clone()).unwrap();
        assert_eq!(kv.get("k1"), None);
        kv.set("k1".into(), b"hello".to_vec()).unwrap();
        assert_eq!(kv.get("k1"), Some(b"hello".as_slice()));
        // Oversize key / value rejected
        assert!(kv.set("".into(), b"x".to_vec()).is_err());
        assert!(kv.set("a".repeat(KV_MAX_KEY_BYTES + 1), b"x".to_vec()).is_err());
        assert!(kv.set("big".into(), vec![0u8; KV_MAX_VALUE_BYTES + 1]).is_err());

        kv.flush().unwrap();
        let reopened = PluginKvStore::open(path).unwrap();
        assert_eq!(reopened.get("k1"), Some(b"hello".as_slice()));

        let mut kv2 = reopened;
        assert!(kv2.delete("k1"));
        assert!(!kv2.delete("k1"));
        kv2.flush().unwrap();
        let reopened2 = PluginKvStore::open(dir.join("kv.json")).unwrap();
        assert_eq!(reopened2.get("k1"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_wasi_and_unauthorized_imports_before_instantiation() {
        let wasi_wasm = wat::parse_str(
            r#"
            (module
                (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
            )
            "#,
        )
        .unwrap();
        let m = test_manifest(
            "test.wasi",
            PluginUiMode::None,
            vec![],
            vec!["storage.kv", "ui.slots", "message.read", "message.send"],
            None,
        );
        let err = match WasmPluginInstance::from_verified_bytes(
            m,
            &wasi_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected WASI import rejection"),
        };
        assert!(
            matches!(err, WasmError::ImportDenied(_)),
            "expected ImportDenied, got {err:?}"
        );

        // Unauthorized kv_set without storage.kv
        let kv_wasm = wat::parse_str(
            r#"
            (module
                (import "rushhush" "kv_set" (func (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
            )
            "#,
        )
        .unwrap();
        let m2 = test_manifest("test.nokv", PluginUiMode::None, vec![], vec![], None);
        let err2 = match WasmPluginInstance::from_verified_bytes(
            m2,
            &kv_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected kv_set denial"),
        };
        assert!(matches!(err2, WasmError::ImportDenied(ref s) if s.contains("storage.kv")));

        // ui_publish denied when ui.mode == none even if ui.slots is in permissions
        let ui_wasm = wat::parse_str(
            r#"
            (module
                (import "rushhush" "ui_publish" (func (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
            )
            "#,
        )
        .unwrap();
        let m3 = test_manifest(
            "test.noui",
            PluginUiMode::None,
            vec![],
            vec!["ui.slots"],
            None,
        );
        let err3 = match WasmPluginInstance::from_verified_bytes(
            m3,
            &ui_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected ui_publish denial under ui.mode=none"),
        };
        assert!(matches!(err3, WasmError::ImportDenied(_)));
    }

    #[test]
    fn infinite_loop_trips_fuel_limit_deterministically() {
        let loop_wasm = wat::parse_str(
            r#"
            (module
                (memory (export "memory") 1)
                (func (export "rh_alloc") (param i32) (result i32)
                    i32.const 0)
                (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                    (loop $spin
                        br $spin)
                    i32.const 0)
            )
            "#,
        )
        .unwrap();
        let m = test_manifest(
            "test.loop",
            PluginUiMode::None,
            vec![],
            vec!["message.read"],
            Some(PluginLimits {
                max_memory_mib: Some(4),
                max_fuel_per_call: Some(10_000),
            }),
        );
        let (mut inst, _) = WasmPluginInstance::from_verified_bytes(
            m,
            &loop_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        )
        .unwrap();
        let err = inst
            .call_on_event(EVENT_MESSAGE_CREATED, br#"{"type":"message.created"}"#)
            .unwrap_err();
        assert_eq!(err, WasmError::FuelExhausted(10_000));
    }

    #[test]
    fn memory_limits_reject_declared_and_runtime_grow_overflow() {
        // Case 1: initial declared memory exceeds manifest.limits.maxMemoryMiB (1 MiB = 16 pages)
        let big_init_wasm = wat::parse_str(
            r#"
            (module
                (memory (export "memory") 32)
            )
            "#,
        )
        .unwrap();
        let m1 = test_manifest(
            "test.biginit",
            PluginUiMode::None,
            vec![],
            vec![],
            Some(PluginLimits {
                max_memory_mib: Some(1),
                max_fuel_per_call: None,
            }),
        );
        let err1 = match WasmPluginInstance::from_verified_bytes(
            m1,
            &big_init_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected MemoryLimitExceeded for big initial memory"),
        };
        assert!(
            matches!(err1, WasmError::MemoryLimitExceeded(_)),
            "got {err1:?}"
        );

        // Case 2: runtime memory.grow past cap traps immediately via trap_on_grow_failure(true)
        let grow_wasm = wat::parse_str(
            r#"
            (module
                (memory (export "memory") 1)
                (func (export "rh_alloc") (param i32) (result i32)
                    i32.const 0)
                (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                    (drop (memory.grow (i32.const 32)))
                    i32.const 0)
            )
            "#,
        )
        .unwrap();
        let m2 = test_manifest(
            "test.grow",
            PluginUiMode::None,
            vec![],
            vec!["message.read"],
            Some(PluginLimits {
                max_memory_mib: Some(1),
                max_fuel_per_call: None,
            }),
        );
        let (mut inst, _) = WasmPluginInstance::from_verified_bytes(
            m2,
            &grow_wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        )
        .unwrap();
        let err2 = inst
            .call_on_event(EVENT_MESSAGE_CREATED, br#"{}"#)
            .unwrap_err();
        assert!(
            matches!(err2, WasmError::MemoryLimitExceeded(_)),
            "expected MemoryLimitExceeded on runtime grow, got {err2:?}"
        );
    }

    #[test]
    fn declarative_ui_publish_and_ui_action_callback_and_kv_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "rushhush-wasm-decl-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let kv_path = dir.join("kv.json");

        let slot = "SettingsPluginPanel";
        let init_nodes = r#"[{"type":"text","text":"Clicks: 0"},{"type":"button","id":"btn_inc","label":"Inc"}]"#;
        let updated_nodes = r#"[{"type":"text","text":"Clicks: 1"}]"#;

        let wat_src = format!(
            r#"
            (module
                (import "rushhush" "log" (func $log (param i32 i32 i32)))
                (import "rushhush" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
                (import "rushhush" "ui_publish" (func $ui_publish (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "{slot}")
                (data (i32.const 64) {init_nodes_lit})
                (data (i32.const 512) {updated_nodes_lit})
                (data (i32.const 1024) "clicks")
                (data (i32.const 1040) "1")
                (data (i32.const 1056) "init ok")
                (func (export "rh_alloc") (param i32) (result i32)
                    i32.const 2048)
                (func (export "rh_init") (result i32)
                    (call $log (i32.const 1) (i32.const 1056) (i32.const 7))
                    (call $ui_publish (i32.const 0) (i32.const {slot_len}) (i32.const 64) (i32.const {init_len})))
                (func (export "rh_on_ui_action") (param i32 i32) (result i32)
                    (drop (call $kv_set (i32.const 1024) (i32.const 6) (i32.const 1040) (i32.const 1)))
                    (call $ui_publish (i32.const 0) (i32.const {slot_len}) (i32.const 512) (i32.const {upd_len})))
            )
            "#,
            slot = slot,
            slot_len = slot.len(),
            init_nodes_lit = serde_json::to_string(init_nodes).unwrap(),
            init_len = init_nodes.len(),
            updated_nodes_lit = serde_json::to_string(updated_nodes).unwrap(),
            upd_len = updated_nodes.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();
        let m = test_manifest(
            "test.decl",
            PluginUiMode::Declarative,
            vec!["SettingsPluginPanel"],
            vec!["ui.slots", "storage.kv"],
            None,
        );
        let (mut inst, init_eff) = WasmPluginInstance::from_verified_bytes(
            m,
            &wasm,
            Some(kv_path.clone()),
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        )
        .unwrap();
        assert_eq!(init_eff.logs, vec!["[plugin:test.decl] info: init ok"]);
        assert_eq!(init_eff.ui_updates.len(), 1);
        match &init_eff.ui_updates[0] {
            UiUpdateEffect::Publish { slot, nodes } => {
                assert_eq!(*slot, PluginSlot::SettingsPluginPanel);
                assert_eq!(nodes.len(), 2);
            }
            other => panic!("unexpected ui update: {other:?}"),
        }

        let act_eff = inst
            .call_on_ui_action(&UiActionPayload {
                slot: PluginSlot::SettingsPluginPanel,
                control_id: "btn_inc".into(),
                action: "click".into(),
                value: serde_json::Value::Null,
            })
            .unwrap();
        assert_eq!(act_eff.ui_updates.len(), 1);
        assert_eq!(inst.kv_get("clicks"), Some(b"1".to_vec()));
        // Persisted to kv.json on disk
        let reopened = PluginKvStore::open(kv_path).unwrap();
        assert_eq!(reopened.get("clicks"), Some(b"1".as_slice()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canvas_mode_publishes_and_clears_vector_draw_list_and_enforces_gates() {
        let slot = "SettingsPluginPanel";
        let undeclared_slot = "OverlayBadge";
        let draw_list = r#"{"id":"rtt_chart","width":320,"height":100,"background":{"r":20,"g":22,"b":26,"a":255},"commands":[{"op":"line","x1":0,"y1":50,"x2":320,"y2":50,"color":{"r":100,"g":100,"b":110}},{"op":"polyline","points":[{"x":0,"y":80},{"x":160,"y":40},{"x":320,"y":60}],"color":{"r":46,"g":204,"b":113},"strokeWidth":2.0},{"op":"text","x":8,"y":8,"text":"18 ms","color":{"r":240,"g":240,"b":245},"size":12.0}]}"#;
        let bad_draw_list = r#"{"id":"bad","width":0,"height":100,"commands":[]}"#;

        let wat_src = format!(
            r#"
            (module
                (import "rushhush" "canvas_publish" (func $canvas_publish (param i32 i32 i32 i32) (result i32)))
                (import "rushhush" "canvas_clear" (func $canvas_clear (param i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "{slot}")
                (data (i32.const 64) "{undeclared}")
                (data (i32.const 128) {draw_lit})
                (data (i32.const 1024) {bad_lit})
                (func (export "rh_alloc") (param i32) (result i32)
                    i32.const 2048)
                (func (export "rh_init") (result i32)
                    ;; Reject invalid draw list (-2)
                    (if (i32.ne (call $canvas_publish (i32.const 0) (i32.const {slot_len}) (i32.const 1024) (i32.const {bad_len})) (i32.const -2))
                        (then (return (i32.const 11))))
                    ;; Reject undeclared slot (-3)
                    (if (i32.ne (call $canvas_publish (i32.const 64) (i32.const {undecl_len}) (i32.const 128) (i32.const {draw_len})) (i32.const -3))
                        (then (return (i32.const 12))))
                    ;; Publish valid draw list (0)
                    (call $canvas_publish (i32.const 0) (i32.const {slot_len}) (i32.const 128) (i32.const {draw_len})))
                (func (export "rh_on_event") (param i32 i32 i32) (result i32)
                    (call $canvas_clear (i32.const 0) (i32.const {slot_len})))
            )
            "#,
            slot = slot,
            slot_len = slot.len(),
            undeclared = undeclared_slot,
            undecl_len = undeclared_slot.len(),
            draw_lit = serde_json::to_string(draw_list).unwrap(),
            draw_len = draw_list.len(),
            bad_lit = serde_json::to_string(bad_draw_list).unwrap(),
            bad_len = bad_draw_list.len(),
        );
        let wasm = wat::parse_str(&wat_src).unwrap();

        // Denied when ui.mode != canvas
        let wrong_mode = test_manifest(
            "test.canvas.denied",
            PluginUiMode::Declarative,
            vec!["SettingsPluginPanel"],
            vec!["ui.slots"],
            None,
        );
        let denied = WasmPluginInstance::from_verified_bytes(
            wrong_mode,
            &wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        );
        assert!(matches!(denied, Err(WasmError::ImportDenied(_))));

        // Allowed when ui.mode == canvas + ui.slots
        let ok_manifest = test_manifest(
            "test.canvas.ok",
            PluginUiMode::Canvas,
            vec!["SettingsPluginPanel"],
            vec!["ui.slots"],
            None,
        );
        let (mut inst, init_eff) = WasmPluginInstance::from_verified_bytes(
            ok_manifest,
            &wasm,
            None,
            &WasmHostLimits::default(),
            SignatureStatus::Verified,
            None,
        )
        .expect("canvas plugin should instantiate");

        assert_eq!(init_eff.ui_updates.len(), 1);
        match &init_eff.ui_updates[0] {
            UiUpdateEffect::Publish { slot, nodes } => {
                assert_eq!(*slot, PluginSlot::SettingsPluginPanel);
                assert_eq!(nodes.len(), 1);
                match &nodes[0] {
                    UiNode::Canvas {
                        id,
                        width,
                        height,
                        commands,
                        ..
                    } => {
                        assert_eq!(id, "rtt_chart");
                        assert_eq!(*width, 320);
                        assert_eq!(*height, 100);
                        assert_eq!(commands.len(), 3);
                    }
                    other => panic!("expected UiNode::Canvas, got {other:?}"),
                }
            }
            other => panic!("unexpected ui update: {other:?}"),
        }

        let clear_eff = inst
            .call_on_event(EVENT_CUSTOM, br#"{"clear":true}"#)
            .expect("canvas_clear event");
        assert_eq!(
            clear_eff.ui_updates,
            vec![UiUpdateEffect::ClearSlot {
                slot: PluginSlot::SettingsPluginPanel
            }]
        );
    }
}
