//! Pluggable `kind: "audio-dsp"` extension layer and MIT CLAP host evaluation adapter
//! for RushHush Desktop (`rushhush-core`, V2.5 track).
//!
//! # Real-Time Safety Contract
//!
//! 1. **Never block the `cpal` real-time audio callback thread**:
//!    - In RushHush Desktop, [`crate::native_audio`] runs [`crate::audio_dsp::DspChain`] on a
//!      dedicated capture DSP worker thread decoupled from the OS `cpal` audio callback.
//!    - Even on that DSP thread, [`AudioDspPluginSlot::process_frame`] uses an atomic fast-path
//!      and non-blocking `Mutex::try_lock()`. If a control thread is mid hot-swap/unload, the
//!      frame transparently bypasses the plugin without ever waiting.
//!    - Plugin lifecycle operations (`activate`, `deactivate`, `Drop`) execute *outside* the
//!      slot mutex so expensive initialization or teardown never contends with audio processing.
//! 2. **Automatic transparent bypass & circuit-breaker fallback**:
//!    - Every frame is backed up on the stack (`[f32; 480]`, 1,920 bytes, zero heap allocation)
//!      prior to invoking the plugin stage.
//!    - Rust panics (`catch_unwind`), explicit stage errors, non-finite (`NaN`/`Inf`) samples,
//!      or consecutive per-frame latency budget overruns (default `> 5ms` for 3 consecutive 10ms
//!      frames) roll back the corrupted frame and trip the circuit breaker into O(1) atomic
//!      bypass so the built-in Rust DSP chain (`HPF -> RNNoise/DeepFilterNet3 -> VadGate`) keeps
//!      voice flowing uninterrupted.
//! 3. **Zero impact on default voice path**:
//!    - Default [`crate::audio_dsp::DspChain::new`] attaches no slot (`None`).
//!    - Default workspace build remains 100% pure Rust, zero C/C++ build deps, and zero WebView.

use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, TryLockError};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::audio_dsp::{FRAME_SAMPLES, SAMPLE_RATE_HZ};

/// Manifest `kind` identifier reserved for RushHush V2.5 real-time audio DSP plugins.
pub const AUDIO_DSP_PLUGIN_KIND: &str = "audio-dsp";

/// Default per-frame plugin execution time budget: 5.0 ms (50% of a 10ms @ 48kHz voice frame).
pub const DEFAULT_FRAME_BUDGET_US: u64 = 5_000;

/// Default consecutive latency budget overruns before the circuit breaker trips into bypass.
pub const DEFAULT_MAX_CONSECUTIVE_OVERRUNS: u32 = 3;

/// Default consecutive processing errors (or non-finite outputs) before tripping into bypass.
pub const DEFAULT_MAX_CONSECUTIVE_ERRORS: u32 = 3;

/// Maximum algorithmic lookahead latency allowed for a voice-call DSP plugin (50ms @ 48kHz).
pub const DEFAULT_MAX_VOICE_LATENCY_SAMPLES: u32 = 2_400;

/// Insertion point within [`crate::audio_dsp::DspChain`] where an `audio-dsp` stage executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DspHookPoint {
    /// After built-in 80Hz HPF, before built-in NoiseSuppressor (e.g. third-party denoiser / pre-EQ).
    PreSuppressor = 0,
    /// After built-in NoiseSuppressor, before VadGate (default; ideal for parametric EQ / compressor).
    #[default]
    PostSuppressor = 1,
    /// After VadGate, right before Opus encoding (ideal for voice changer / pitch shift / limiter).
    PostGate = 2,
}

impl DspHookPoint {
    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::PreSuppressor,
            1 => Self::PostSuppressor,
            2 => Self::PostGate,
            _ => Self::PostSuppressor,
        }
    }
}

/// Process-isolation architecture options for native third-party audio plugins (e.g. `.clap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioDspIsolationMode {
    /// Runs inside the desktop process guarded by `catch_unwind` + latency circuit breaker.
    /// Safe for pure-Rust stages; CANNOT survive native C/C++ SIGSEGV/abort crashes.
    InProcessGuarded,
    /// Hosts untrusted native `.clap` binaries inside a dedicated sidecar process communicating
    /// over bounded shared-memory ring buffers (`ShmFrame`) + control IPC. A native plugin crash
    /// terminates only the worker process while the desktop voice pipeline bypasses transparently.
    OutOfProcessSidecar,
}

/// Errors produced by `audio-dsp` plugin negotiation, activation, processing, or CLAP discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", content = "detail", rename_all = "camelCase")]
pub enum AudioDspPluginError {
    UnsupportedSampleRate {
        actual_hz: u32,
        supported_min_hz: u32,
        supported_max_hz: u32,
    },
    UnsupportedFrameSize {
        actual: usize,
        min_frames: usize,
        max_frames: usize,
    },
    ExcessiveLatency {
        reported_samples: u32,
        max_allowed_samples: u32,
    },
    InvalidParameter {
        id: u32,
        reason: String,
    },
    ProcessingFailed(String),
    NonFiniteOutput,
    Panicked(String),
    LatencyBudgetExceeded {
        elapsed_us: u64,
        budget_us: u64,
        consecutive: u32,
    },
    AbiIncompatible {
        reason: String,
    },
    DiscoveryFailed(String),
    Unloaded,
}

impl fmt::Display for AudioDspPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSampleRate {
                actual_hz,
                supported_min_hz,
                supported_max_hz,
            } => write!(
                f,
                "unsupported sample rate {actual_hz}Hz (plugin supports {supported_min_hz}..={supported_max_hz}Hz)"
            ),
            Self::UnsupportedFrameSize {
                actual,
                min_frames,
                max_frames,
            } => write!(
                f,
                "unsupported frame size {actual} samples (plugin supports {min_frames}..={max_frames})"
            ),
            Self::ExcessiveLatency {
                reported_samples,
                max_allowed_samples,
            } => write!(
                f,
                "plugin algorithmic latency {reported_samples} samples exceeds voice limit {max_allowed_samples}"
            ),
            Self::InvalidParameter { id, reason } => {
                write!(f, "invalid parameter {id}: {reason}")
            }
            Self::ProcessingFailed(msg) => write!(f, "audio-dsp processing failed: {msg}"),
            Self::NonFiniteOutput => {
                write!(f, "audio-dsp plugin produced non-finite (NaN/Inf) PCM samples")
            }
            Self::Panicked(msg) => write!(f, "audio-dsp plugin panicked: {msg}"),
            Self::LatencyBudgetExceeded {
                elapsed_us,
                budget_us,
                consecutive,
            } => write!(
                f,
                "audio-dsp latency budget exceeded ({elapsed_us}us > {budget_us}us for {consecutive} consecutive frames)"
            ),
            Self::AbiIncompatible { reason } => write!(f, "CLAP ABI incompatible: {reason}"),
            Self::DiscoveryFailed(msg) => write!(f, "audio-dsp plugin discovery failed: {msg}"),
            Self::Unloaded => write!(f, "audio-dsp plugin is not activated"),
        }
    }
}

impl std::error::Error for AudioDspPluginError {}

/// Static metadata describing a loaded `audio-dsp` plugin stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDspStageDescriptor {
    pub plugin_id: String,
    pub name: String,
    pub version: String,
    pub vendor: String,
    /// Always [`AUDIO_DSP_PLUGIN_KIND`] (`"audio-dsp"`).
    pub kind: String,
    /// Algorithmic lookahead latency in samples at 48kHz.
    pub latency_samples: u32,
    /// Preferred insertion point in [`crate::audio_dsp::DspChain`].
    pub hook_point: DspHookPoint,
    /// Recommended isolation boundary for this stage implementation.
    pub isolation_mode: AudioDspIsolationMode,
    /// True if the stage natively handles 48kHz 480-sample mono voice frames.
    pub supports_48k_mono_10ms: bool,
}

/// Zero-allocation per-frame context handed to [`AudioDspPluginStage::process_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDspContext {
    pub sample_rate_hz: u32,
    pub frame_samples: usize,
    pub frame_index: u64,
}

/// Core extension trait for any pluggable `kind: "audio-dsp"` stage in `rushhush-core`.
///
/// Implementations may wrap pure-Rust DSP effects, an in-process CLAP adapter, or an
/// out-of-process sidecar proxy.
pub trait AudioDspPluginStage: Send {
    /// Returns immutable metadata for diagnostics, UI status, and hook placement.
    fn descriptor(&self) -> AudioDspStageDescriptor;

    /// Negotiates stream format and allocates processing buffers on the control thread.
    /// Guaranteed to run *outside* the real-time audio path and slot mutex.
    fn activate(
        &mut self,
        sample_rate_hz: u32,
        max_frame_samples: usize,
    ) -> Result<(), AudioDspPluginError> {
        if sample_rate_hz != SAMPLE_RATE_HZ as u32 {
            return Err(AudioDspPluginError::UnsupportedSampleRate {
                actual_hz: sample_rate_hz,
                supported_min_hz: SAMPLE_RATE_HZ as u32,
                supported_max_hz: SAMPLE_RATE_HZ as u32,
            });
        }
        if max_frame_samples == 0 || max_frame_samples > FRAME_SAMPLES {
            return Err(AudioDspPluginError::UnsupportedFrameSize {
                actual: max_frame_samples,
                min_frames: 1,
                max_frames: FRAME_SAMPLES,
            });
        }
        Ok(())
    }

    /// Processes a single 48kHz 10ms (480-sample) mono PCM frame in-place.
    ///
    /// Implementations MUST be real-time safe: no blocking syscalls/locks, no unbounded
    /// allocations, and finite `[-1.0, 1.0]` output within the frame latency budget.
    fn process_frame(
        &mut self,
        frame: &mut [f32; FRAME_SAMPLES],
        ctx: AudioDspContext,
    ) -> Result<(), AudioDspPluginError>;

    /// Resets internal filter / delay-line state without deactivating.
    fn reset(&mut self) {}

    /// Releases processing resources prior to unload. Runs outside the slot mutex.
    fn deactivate(&mut self) {}
}

/// Tuning parameters for the automatic bypass circuit breaker in [`AudioDspPluginSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerConfig {
    /// Per-frame wall-clock processing budget in microseconds (default 5,000 us = 5ms).
    pub frame_budget_us: u64,
    /// Consecutive frames exceeding `frame_budget_us` before tripping into bypass (default 3).
    pub max_consecutive_overruns: u32,
    /// Consecutive errors or non-finite outputs before tripping into bypass (default 3).
    pub max_consecutive_errors: u32,
    /// Whether any panic inside `process_frame` immediately trips the breaker (default true).
    pub trip_on_panic: bool,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            frame_budget_us: DEFAULT_FRAME_BUDGET_US,
            max_consecutive_overruns: DEFAULT_MAX_CONSECUTIVE_OVERRUNS,
            max_consecutive_errors: DEFAULT_MAX_CONSECUTIVE_ERRORS,
            trip_on_panic: true,
        }
    }
}

/// High-level lifecycle/health state of an [`AudioDspPluginSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SlotState {
    Empty,
    Active,
    ManualBypass,
    Tripped,
}

impl SlotState {
    #[inline]
    fn to_u8(self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::Active => 1,
            Self::ManualBypass => 2,
            Self::Tripped => 3,
        }
    }

    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Empty,
            1 => Self::Active,
            2 => Self::ManualBypass,
            3 => Self::Tripped,
            _ => Self::Tripped,
        }
    }
}

/// Reason why the circuit breaker automatically transitioned the slot into [`SlotState::Tripped`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "camelCase")]
pub enum CircuitTripReason {
    Panicked {
        message: String,
    },
    ConsecutiveErrors {
        consecutive: u32,
        last_error: String,
    },
    LatencyBudgetExceeded {
        elapsed_us: u64,
        budget_us: u64,
        consecutive: u32,
    },
    LockPoisoned,
}

/// Outcome of a single [`AudioDspPluginSlot::process_frame`] invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageProcessOutcome {
    /// No plugin attached, manually bypassed, or already tripped — untouched frame passed through.
    Bypassed,
    /// Control thread held the slot mutex during hot-swap/unload — untouched frame passed through
    /// without blocking the audio thread.
    ContendedBypass,
    /// Plugin executed cleanly within budget (or single transient overrun below trip threshold).
    Processed { elapsed_us: u64 },
    /// Plugin returned an error or non-finite output; frame rolled back to pre-plugin audio.
    ErrorRollback,
    /// Circuit breaker tripped on this frame (panic, consecutive errors, or consecutive overruns);
    /// frame rolled back to pre-plugin audio and future frames bypass in O(1).
    TrippedBypass,
}

/// Diagnostic snapshot exposed to UI / telemetry without holding the audio path lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDspSlotSnapshot {
    pub state: SlotState,
    pub hook_point: DspHookPoint,
    pub manual_bypass: bool,
    pub active_descriptor: Option<AudioDspStageDescriptor>,
    pub trip_reason: Option<CircuitTripReason>,
    pub processed_frames: u64,
    pub bypassed_frames: u64,
    pub lock_contention_bypasses: u64,
    pub error_count: u64,
    pub panic_count: u64,
    pub overrun_count: u64,
    pub last_frame_us: u64,
    pub max_frame_us: u64,
    pub avg_frame_us: u64,
}

struct SlotInner {
    stage: Option<Box<dyn AudioDspPluginStage>>,
    descriptor: Option<AudioDspStageDescriptor>,
    manual_bypass: bool,
    trip_reason: Option<CircuitTripReason>,
    consecutive_overruns: u32,
    consecutive_errors: u32,
    frame_index: u64,
}

struct SlotAtomicCounters {
    processed_frames: AtomicU64,
    bypassed_frames: AtomicU64,
    lock_contention_bypasses: AtomicU64,
    error_count: AtomicU64,
    panic_count: AtomicU64,
    overrun_count: AtomicU64,
    total_process_us: AtomicU64,
    last_frame_us: AtomicU64,
    max_frame_us: AtomicU64,
}

impl SlotAtomicCounters {
    fn new() -> Self {
        Self {
            processed_frames: AtomicU64::new(0),
            bypassed_frames: AtomicU64::new(0),
            lock_contention_bypasses: AtomicU64::new(0),
            error_count: AtomicU64::new(0),
            panic_count: AtomicU64::new(0),
            overrun_count: AtomicU64::new(0),
            total_process_us: AtomicU64::new(0),
            last_frame_us: AtomicU64::new(0),
            max_frame_us: AtomicU64::new(0),
        }
    }

    #[inline]
    fn record_max_us(&self, elapsed_us: u64) {
        let mut current = self.max_frame_us.load(Ordering::Relaxed);
        while elapsed_us > current {
            match self.max_frame_us.compare_exchange_weak(
                current,
                elapsed_us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

/// Real-time safe, hot-swappable plugin slot mounted inside [`crate::audio_dsp::DspChain`].
///
/// The audio thread calls [`Self::process_frame`] (strictly non-blocking, lock-free atomic fast
/// path, `try_lock` on active frames). Control threads call [`Self::attach`], [`Self::detach`],
/// [`Self::set_manual_bypass`], [`Self::reset_circuit_breaker`], and [`Self::snapshot`].
pub struct AudioDspPluginSlot {
    config: CircuitBreakerConfig,
    atomic_state: AtomicU8,
    atomic_hook: AtomicU8,
    counters: SlotAtomicCounters,
    inner: Mutex<SlotInner>,
}

impl Default for AudioDspPluginSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDspPluginSlot {
    pub fn new() -> Self {
        Self::with_config(CircuitBreakerConfig::default())
    }

    pub fn with_config(mut config: CircuitBreakerConfig) -> Self {
        config.max_consecutive_overruns = config.max_consecutive_overruns.max(1);
        config.max_consecutive_errors = config.max_consecutive_errors.max(1);
        Self {
            config,
            atomic_state: AtomicU8::new(SlotState::Empty.to_u8()),
            atomic_hook: AtomicU8::new(DspHookPoint::default() as u8),
            counters: SlotAtomicCounters::new(),
            inner: Mutex::new(SlotInner {
                stage: None,
                descriptor: None,
                manual_bypass: false,
                trip_reason: None,
                consecutive_overruns: 0,
                consecutive_errors: 0,
                frame_index: 0,
            }),
        }
    }

    #[inline]
    pub fn state(&self) -> SlotState {
        SlotState::from_u8(self.atomic_state.load(Ordering::Acquire))
    }

    #[inline]
    pub fn hook_point(&self) -> DspHookPoint {
        DspHookPoint::from_u8(self.atomic_hook.load(Ordering::Acquire))
    }

    #[inline]
    pub fn config(&self) -> CircuitBreakerConfig {
        self.config
    }

    /// Hot-attaches (or hot-swaps) a new `audio-dsp` plugin stage.
    ///
    /// Activation of the incoming stage and deactivation/drop of any displaced stage occur
    /// strictly *outside* the slot mutex so the audio thread never stalls on initialization or
    /// resource teardown. Any panic inside `activate` or `descriptor` is caught and returned as
    /// [`AudioDspPluginError::Panicked`] without disturbing any currently active stage.
    pub fn attach(
        &self,
        mut stage: Box<dyn AudioDspPluginStage>,
    ) -> Result<AudioDspStageDescriptor, AudioDspPluginError> {
        let activate_res = catch_unwind(AssertUnwindSafe(|| {
            stage.activate(SAMPLE_RATE_HZ as u32, FRAME_SAMPLES)
        }));
        match activate_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(payload) => {
                let _ = catch_unwind(AssertUnwindSafe(|| drop(stage)));
                return Err(AudioDspPluginError::Panicked(panic_payload_to_string(
                    payload,
                )));
            }
        }

        let desc = match catch_unwind(AssertUnwindSafe(|| stage.descriptor())) {
            Ok(d) => d,
            Err(payload) => {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    stage.deactivate();
                    drop(stage);
                }));
                return Err(AudioDspPluginError::Panicked(panic_payload_to_string(
                    payload,
                )));
            }
        };

        if desc.latency_samples > DEFAULT_MAX_VOICE_LATENCY_SAMPLES {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                stage.deactivate();
                drop(stage);
            }));
            return Err(AudioDspPluginError::ExcessiveLatency {
                reported_samples: desc.latency_samples,
                max_allowed_samples: DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
            });
        }

        let old_stage = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let displaced = guard.stage.replace(stage);
            guard.descriptor = Some(desc.clone());
            guard.trip_reason = None;
            guard.consecutive_overruns = 0;
            guard.consecutive_errors = 0;
            guard.frame_index = 0;
            self.atomic_hook
                .store(desc.hook_point as u8, Ordering::Release);
            let next_state = if guard.manual_bypass {
                SlotState::ManualBypass
            } else {
                SlotState::Active
            };
            self.atomic_state
                .store(next_state.to_u8(), Ordering::Release);
            displaced
        };

        if let Some(mut old) = old_stage {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                old.deactivate();
                drop(old);
            }));
        }

        Ok(desc)
    }

    /// Hot-unloads the currently attached plugin stage, immediately returning to pass-through.
    /// State transition is serialized under the slot mutex while deactivation and drop execute
    /// strictly outside the mutex.
    pub fn detach(&self) -> Option<AudioDspStageDescriptor> {
        let (old_stage, old_desc) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let stage = guard.stage.take();
            let desc = guard.descriptor.take();
            guard.trip_reason = None;
            guard.consecutive_overruns = 0;
            guard.consecutive_errors = 0;
            self.atomic_state
                .store(SlotState::Empty.to_u8(), Ordering::Release);
            (stage, desc)
        };

        if let Some(mut old) = old_stage {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                old.deactivate();
                drop(old);
            }));
        }

        old_desc
    }

    /// Toggles user/operator manual bypass without unloading the plugin stage.
    pub fn set_manual_bypass(&self, bypass: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.manual_bypass = bypass;
        let next_state = if guard.stage.is_none() {
            SlotState::Empty
        } else if guard.trip_reason.is_some() {
            SlotState::Tripped
        } else if bypass {
            SlotState::ManualBypass
        } else {
            SlotState::Active
        };
        self.atomic_state
            .store(next_state.to_u8(), Ordering::Release);
    }

    /// Attempts to re-arm a tripped circuit breaker by resetting the attached plugin stage.
    /// Returns `true` if a stage is attached and was re-armed.
    pub fn reset_circuit_breaker(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stage) = guard.stage.as_mut() else {
            self.atomic_state
                .store(SlotState::Empty.to_u8(), Ordering::Release);
            return false;
        };
        let reset_ok = catch_unwind(AssertUnwindSafe(|| stage.reset())).is_ok();
        if !reset_ok {
            guard.trip_reason = Some(CircuitTripReason::Panicked {
                message: "plugin panicked during reset".to_string(),
            });
            self.atomic_state
                .store(SlotState::Tripped.to_u8(), Ordering::Release);
            return false;
        }
        guard.trip_reason = None;
        guard.consecutive_overruns = 0;
        guard.consecutive_errors = 0;
        let next_state = if guard.manual_bypass {
            SlotState::ManualBypass
        } else {
            SlotState::Active
        };
        self.atomic_state
            .store(next_state.to_u8(), Ordering::Release);
        true
    }

    /// Non-blocking reset invoked by [`crate::audio_dsp::DspChain::reset`].
    pub fn try_reset(&self) {
        if let Ok(mut guard) = self.inner.try_lock() {
            if let Some(stage) = guard.stage.as_mut() {
                if catch_unwind(AssertUnwindSafe(|| stage.reset())).is_err() {
                    self.counters.panic_count.fetch_add(1, Ordering::Relaxed);
                    guard.trip_reason = Some(CircuitTripReason::Panicked {
                        message: "plugin panicked during reset".to_string(),
                    });
                    self.atomic_state
                        .store(SlotState::Tripped.to_u8(), Ordering::Release);
                }
            }
        }
    }

    /// Executes the attached `audio-dsp` plugin on one 48kHz 10ms frame without ever blocking.
    ///
    /// Guarantees:
    /// - O(1) atomic bypass when empty, manually bypassed, or circuit-breaker tripped.
    /// - Non-blocking `try_lock`: hot-swap/unload contention passes the unmodified frame through.
    /// - Stack-only rollback backup: panics, errors, and non-finite (`NaN`/`Inf`) samples never
    ///   corrupt outgoing voice audio.
    pub fn process_frame(&self, frame: &mut [f32; FRAME_SAMPLES]) -> StageProcessOutcome {
        let state = SlotState::from_u8(self.atomic_state.load(Ordering::Acquire));
        if state != SlotState::Active {
            if state != SlotState::Empty {
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
            }
            return StageProcessOutcome::Bypassed;
        }

        let mut guard = match self.inner.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => {
                self.counters
                    .lock_contention_bypasses
                    .fetch_add(1, Ordering::Relaxed);
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
                return StageProcessOutcome::ContendedBypass;
            }
            Err(TryLockError::Poisoned(_)) => {
                self.atomic_state
                    .store(SlotState::Tripped.to_u8(), Ordering::Release);
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
                return StageProcessOutcome::TrippedBypass;
            }
        };

        if guard.manual_bypass || guard.trip_reason.is_some() || guard.stage.is_none() {
            if guard.stage.is_some() {
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
            }
            return StageProcessOutcome::Bypassed;
        }

        let ctx = AudioDspContext {
            sample_rate_hz: SAMPLE_RATE_HZ as u32,
            frame_samples: FRAME_SAMPLES,
            frame_index: guard.frame_index,
        };
        guard.frame_index = guard.frame_index.wrapping_add(1);

        // Stack-only rollback snapshot (1,920 bytes, zero heap allocation).
        let backup = *frame;
        let start = Instant::now();

        let call_result = {
            let stage = guard.stage.as_mut().expect("stage verified present");
            catch_unwind(AssertUnwindSafe(|| stage.process_frame(frame, ctx)))
        };

        let elapsed_us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;

        match call_result {
            Err(panic_payload) => {
                *frame = backup;
                self.counters.panic_count.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
                if self.config.trip_on_panic {
                    guard.trip_reason = Some(CircuitTripReason::Panicked {
                        message: panic_payload_to_string(panic_payload),
                    });
                    self.atomic_state
                        .store(SlotState::Tripped.to_u8(), Ordering::Release);
                    StageProcessOutcome::TrippedBypass
                } else {
                    guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
                    if guard.consecutive_errors >= self.config.max_consecutive_errors {
                        guard.trip_reason = Some(CircuitTripReason::Panicked {
                            message: panic_payload_to_string(panic_payload),
                        });
                        self.atomic_state
                            .store(SlotState::Tripped.to_u8(), Ordering::Release);
                        StageProcessOutcome::TrippedBypass
                    } else {
                        StageProcessOutcome::ErrorRollback
                    }
                }
            }
            Ok(Err(err)) => {
                *frame = backup;
                self.counters.error_count.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .bypassed_frames
                    .fetch_add(1, Ordering::Relaxed);
                guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
                if guard.consecutive_errors >= self.config.max_consecutive_errors {
                    guard.trip_reason = Some(CircuitTripReason::ConsecutiveErrors {
                        consecutive: guard.consecutive_errors,
                        last_error: err.to_string(),
                    });
                    self.atomic_state
                        .store(SlotState::Tripped.to_u8(), Ordering::Release);
                    StageProcessOutcome::TrippedBypass
                } else {
                    StageProcessOutcome::ErrorRollback
                }
            }
            Ok(Ok(())) => {
                let mut non_finite = false;
                for s in frame.iter_mut() {
                    if !s.is_finite() {
                        non_finite = true;
                        break;
                    }
                    *s = s.clamp(-1.0, 1.0);
                }

                if non_finite {
                    *frame = backup;
                    self.counters.error_count.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .bypassed_frames
                        .fetch_add(1, Ordering::Relaxed);
                    guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
                    if guard.consecutive_errors >= self.config.max_consecutive_errors {
                        guard.trip_reason = Some(CircuitTripReason::ConsecutiveErrors {
                            consecutive: guard.consecutive_errors,
                            last_error: AudioDspPluginError::NonFiniteOutput.to_string(),
                        });
                        self.atomic_state
                            .store(SlotState::Tripped.to_u8(), Ordering::Release);
                        return StageProcessOutcome::TrippedBypass;
                    }
                    return StageProcessOutcome::ErrorRollback;
                }

                self.counters
                    .last_frame_us
                    .store(elapsed_us, Ordering::Relaxed);
                self.counters.record_max_us(elapsed_us);
                guard.consecutive_errors = 0;

                if elapsed_us > self.config.frame_budget_us {
                    self.counters.overrun_count.fetch_add(1, Ordering::Relaxed);
                    guard.consecutive_overruns = guard.consecutive_overruns.saturating_add(1);
                    if guard.consecutive_overruns >= self.config.max_consecutive_overruns {
                        *frame = backup;
                        guard.trip_reason = Some(CircuitTripReason::LatencyBudgetExceeded {
                            elapsed_us,
                            budget_us: self.config.frame_budget_us,
                            consecutive: guard.consecutive_overruns,
                        });
                        self.atomic_state
                            .store(SlotState::Tripped.to_u8(), Ordering::Release);
                        self.counters
                            .bypassed_frames
                            .fetch_add(1, Ordering::Relaxed);
                        return StageProcessOutcome::TrippedBypass;
                    }
                } else {
                    guard.consecutive_overruns = 0;
                }

                self.counters
                    .processed_frames
                    .fetch_add(1, Ordering::Relaxed);
                self.counters
                    .total_process_us
                    .fetch_add(elapsed_us, Ordering::Relaxed);

                StageProcessOutcome::Processed { elapsed_us }
            }
        }
    }

    /// Returns a consistent telemetry snapshot for UI diagnostics and tests.
    pub fn snapshot(&self) -> AudioDspSlotSnapshot {
        let poisoned = self.inner.is_poisoned();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let processed = self.counters.processed_frames.load(Ordering::Relaxed);
        let total_us = self.counters.total_process_us.load(Ordering::Relaxed);
        let trip_reason = guard.trip_reason.clone().or_else(|| {
            if poisoned {
                Some(CircuitTripReason::LockPoisoned)
            } else {
                None
            }
        });
        AudioDspSlotSnapshot {
            state: self.state(),
            hook_point: self.hook_point(),
            manual_bypass: guard.manual_bypass,
            active_descriptor: guard.descriptor.clone(),
            trip_reason,
            processed_frames: processed,
            bypassed_frames: self.counters.bypassed_frames.load(Ordering::Relaxed),
            lock_contention_bypasses: self
                .counters
                .lock_contention_bypasses
                .load(Ordering::Relaxed),
            error_count: self.counters.error_count.load(Ordering::Relaxed),
            panic_count: self.counters.panic_count.load(Ordering::Relaxed),
            overrun_count: self.counters.overrun_count.load(Ordering::Relaxed),
            last_frame_us: self.counters.last_frame_us.load(Ordering::Relaxed),
            max_frame_us: self.counters.max_frame_us.load(Ordering::Relaxed),
            avg_frame_us: if processed > 0 {
                total_us / processed
            } else {
                0
            },
        }
    }
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

// ===========================================================================
// Built-in pure-Rust reference stages (zero deps, used for tests & benchmarks)
// ===========================================================================

/// Zero-op pass-through `audio-dsp` stage for measuring pure slot overhead.
pub struct PassThroughStage {
    hook_point: DspHookPoint,
}

impl PassThroughStage {
    pub fn new(hook_point: DspHookPoint) -> Self {
        Self { hook_point }
    }
}

impl AudioDspPluginStage for PassThroughStage {
    fn descriptor(&self) -> AudioDspStageDescriptor {
        AudioDspStageDescriptor {
            plugin_id: "rushhush.builtin.passthrough".to_string(),
            name: "Pass-Through Reference".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            vendor: "RushHush".to_string(),
            kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
            latency_samples: 0,
            hook_point: self.hook_point,
            isolation_mode: AudioDspIsolationMode::InProcessGuarded,
            supports_48k_mono_10ms: true,
        }
    }

    fn process_frame(
        &mut self,
        _frame: &mut [f32; FRAME_SAMPLES],
        _ctx: AudioDspContext,
    ) -> Result<(), AudioDspPluginError> {
        Ok(())
    }
}

/// Pure-Rust linear gain stage (reference / voice utility).
pub struct GainStage {
    gain: f32,
    hook_point: DspHookPoint,
}

impl GainStage {
    pub fn new(gain: f32, hook_point: DspHookPoint) -> Self {
        Self { gain, hook_point }
    }
}

impl AudioDspPluginStage for GainStage {
    fn descriptor(&self) -> AudioDspStageDescriptor {
        AudioDspStageDescriptor {
            plugin_id: "rushhush.builtin.gain".to_string(),
            name: "Linear Gain".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            vendor: "RushHush".to_string(),
            kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
            latency_samples: 0,
            hook_point: self.hook_point,
            isolation_mode: AudioDspIsolationMode::InProcessGuarded,
            supports_48k_mono_10ms: true,
        }
    }

    fn process_frame(
        &mut self,
        frame: &mut [f32; FRAME_SAMPLES],
        _ctx: AudioDspContext,
    ) -> Result<(), AudioDspPluginError> {
        for s in frame.iter_mut() {
            *s *= self.gain;
        }
        Ok(())
    }
}

/// 2nd-order RBJ Peaking Parametric EQ biquad stage (realistic voice EQ benchmark workload).
pub struct ParametricEqStage {
    hook_point: DspHookPoint,
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl ParametricEqStage {
    /// Creates a peaking EQ band at `center_hz` with quality factor `q` and gain `gain_db`.
    pub fn new(center_hz: f32, q: f32, gain_db: f32, hook_point: DspHookPoint) -> Self {
        let a = 10.0f32.powf(gain_db / 40.0);
        let omega = 2.0 * std::f32::consts::PI * center_hz.clamp(20.0, 20_000.0) / SAMPLE_RATE_HZ;
        let sin_w = omega.sin();
        let cos_w = omega.cos();
        let alpha = sin_w / (2.0 * q.max(0.1));

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w;
        let a2 = 1.0 - alpha / a;

        Self {
            hook_point,
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }
}

impl AudioDspPluginStage for ParametricEqStage {
    fn descriptor(&self) -> AudioDspStageDescriptor {
        AudioDspStageDescriptor {
            plugin_id: "rushhush.builtin.parametric-eq".to_string(),
            name: "Parametric Voice EQ".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            vendor: "RushHush".to_string(),
            kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
            latency_samples: 0,
            hook_point: self.hook_point,
            isolation_mode: AudioDspIsolationMode::InProcessGuarded,
            supports_48k_mono_10ms: true,
        }
    }

    fn process_frame(
        &mut self,
        frame: &mut [f32; FRAME_SAMPLES],
        _ctx: AudioDspContext,
    ) -> Result<(), AudioDspPluginError> {
        for sample in frame.iter_mut() {
            let x0 = *sample;
            let y0 = self.b0 * x0 + self.b1 * self.x1 + self.b2 * self.x2
                - self.a1 * self.y1
                - self.a2 * self.y2;
            self.x2 = self.x1;
            self.x1 = x0;
            self.y2 = self.y1;
            self.y1 = y0;
            *sample = y0;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.x1 = 0.0;
        self.x2 = 0.0;
        self.y1 = 0.0;
        self.y2 = 0.0;
    }
}

// ===========================================================================
// MIT-Licensed CLAP (CLever Audio Plug-in) ABI Boundary & Host Evaluation Layer
// ===========================================================================

/// Pure-Rust MIT CLAP 1.2.x ABI descriptors, cross-platform discovery rules, format/latency
/// negotiation, and trait-based host adapter (`ClapPluginBackend -> AudioDspPluginStage`).
///
/// This module deliberately has **zero C/C++ or `libloading` dependencies** so the default
/// RushHush build stays pure Rust. A future V2.5 feature flag (or out-of-process sidecar host
/// built on `clack-host` / `clap-sys`, both MIT/Apache-2.0) implements [`ClapPluginBackend`]
/// without altering [`crate::audio_dsp::DspChain`] or [`AudioDspPluginSlot`].
pub mod clap {
    use super::*;

    /// Exported C symbol name in every `.clap` shared library (`clap_plugin_entry_t`).
    pub const CLAP_ENTRY_SYMBOL: &str = "clap_entry";
    /// Factory ID for enumerating plugins inside a `.clap` binary.
    pub const CLAP_PLUGIN_FACTORY_ID: &str = "clap.plugin-factory";
    /// Standard CLAP extension IDs relevant to RushHush voice DSP hosting.
    pub const CLAP_EXT_AUDIO_PORTS: &str = "clap.audio-ports";
    pub const CLAP_EXT_LATENCY: &str = "clap.latency";
    pub const CLAP_EXT_PARAMS: &str = "clap.params";
    pub const CLAP_EXT_STATE: &str = "clap.state";
    pub const CLAP_EXT_GUI: &str = "clap.gui";
    pub const CLAP_EXT_THREAD_CHECK: &str = "clap.thread-check";

    /// Standard CLAP plugin feature tags (`clap/plugin-features.h`).
    pub const CLAP_FEATURE_AUDIO_EFFECT: &str = "audio-effect";
    pub const CLAP_FEATURE_INSTRUMENT: &str = "instrument";
    pub const CLAP_FEATURE_MONO: &str = "mono";
    pub const CLAP_FEATURE_STEREO: &str = "stereo";
    pub const CLAP_FEATURE_FILTER: &str = "filter";
    pub const CLAP_FEATURE_EQUALIZER: &str = "equalizer";
    pub const CLAP_FEATURE_UTILITY: &str = "utility";

    /// Host CLAP specification version targeted by RushHush (`1.2.2`).
    pub const HOST_CLAP_VERSION: ClapVersion = ClapVersion {
        major: 1,
        minor: 2,
        revision: 2,
    };

    /// Mirrors `clap_version_t` (MIT CLAP specification).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ClapVersion {
        pub major: u32,
        pub minor: u32,
        pub revision: u32,
    }

    impl ClapVersion {
        /// Official CLAP ABI compatibility rule (`clap_version_is_compatible`):
        /// all 1.x versions are ABI-compatible (`major >= 1`).
        #[inline]
        pub const fn is_compatible(self) -> bool {
            self.major >= 1
        }
    }

    /// Mirrors `clap_plugin_descriptor_t` exposed via `clap_plugin_factory_t`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClapPluginDescriptor {
        pub clap_version: ClapVersion,
        pub id: String,
        pub name: String,
        pub vendor: String,
        pub url: String,
        pub version: String,
        pub description: String,
        pub features: Vec<String>,
    }

    impl ClapPluginDescriptor {
        pub fn is_audio_effect(&self) -> bool {
            self.features
                .iter()
                .any(|f| f == CLAP_FEATURE_AUDIO_EFFECT)
        }
    }

    /// Mirrors `clap_audio_port_info_t` for negotiating voice audio routing.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClapAudioPortInfo {
        pub id: u32,
        pub name: String,
        pub channel_count: u32,
        pub is_main: bool,
        pub supports_in_place_64bit: bool,
        pub in_place_pair: Option<u32>,
    }

    /// Audio port layout reported by a CLAP plugin (`clap.audio-ports`).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClapAudioPortsConfig {
        pub inputs: Vec<ClapAudioPortInfo>,
        pub outputs: Vec<ClapAudioPortInfo>,
    }

    impl ClapAudioPortsConfig {
        pub fn mono_io() -> Self {
            Self {
                inputs: vec![ClapAudioPortInfo {
                    id: 0,
                    name: "Main In".to_string(),
                    channel_count: 1,
                    is_main: true,
                    supports_in_place_64bit: false,
                    in_place_pair: Some(0),
                }],
                outputs: vec![ClapAudioPortInfo {
                    id: 0,
                    name: "Main Out".to_string(),
                    channel_count: 1,
                    is_main: true,
                    supports_in_place_64bit: false,
                    in_place_pair: Some(0),
                }],
            }
        }

        pub fn stereo_io() -> Self {
            Self {
                inputs: vec![ClapAudioPortInfo {
                    id: 0,
                    name: "Main Stereo In".to_string(),
                    channel_count: 2,
                    is_main: true,
                    supports_in_place_64bit: false,
                    in_place_pair: Some(0),
                }],
                outputs: vec![ClapAudioPortInfo {
                    id: 0,
                    name: "Main Stereo Out".to_string(),
                    channel_count: 2,
                    is_main: true,
                    supports_in_place_64bit: false,
                    in_place_pair: Some(0),
                }],
            }
        }
    }

    /// Channel bridging strategy selected during CLAP audio-port negotiation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum ClapChannelRouting {
        /// Plugin exposes a 1-in / 1-out main mono port — direct pass without channel conversion.
        MonoDirect,
        /// Plugin exposes a 2-in / 2-out main stereo port — host upmixes mono to `(L, R)` and
        /// downmixes `0.5 * (L + R)` back to mono.
        StereoDualMono,
    }

    /// Result of validating a CLAP plugin against RushHush's 48kHz mono 10ms voice constraints.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClapNegotiatedFormat {
        pub sample_rate_hz: u32,
        pub frame_samples: usize,
        pub routing: ClapChannelRouting,
        pub latency_samples: u32,
    }

    /// Mirrors `clap_process_status` returned by `clap_plugin_t::process`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(i32)]
    pub enum ClapProcessStatus {
        Error = 0,
        Continue = 1,
        ContinueIfNotQuiet = 2,
        Tail = 3,
        Sleep = 4,
    }

    /// Explicit CLAP plugin activation state machine (`Created -> Activated -> Processing`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ClapLifecycleState {
        Created,
        Activated,
        Processing,
    }

    /// Validates descriptor, audio port layout, and latency ceiling for RushHush voice calls.
    pub fn negotiate_voice_format(
        desc: &ClapPluginDescriptor,
        ports: &ClapAudioPortsConfig,
        latency_samples: u32,
        max_latency_samples: u32,
        sample_rate_hz: u32,
        frame_samples: usize,
    ) -> Result<ClapNegotiatedFormat, AudioDspPluginError> {
        if !desc.clap_version.is_compatible() {
            return Err(AudioDspPluginError::AbiIncompatible {
                reason: format!(
                    "CLAP version {}.{}.{} is incompatible (requires >= 1.0.0)",
                    desc.clap_version.major, desc.clap_version.minor, desc.clap_version.revision
                ),
            });
        }
        if desc.id.trim().is_empty() {
            return Err(AudioDspPluginError::AbiIncompatible {
                reason: "CLAP plugin descriptor id must not be empty".to_string(),
            });
        }
        if !desc.is_audio_effect() {
            return Err(AudioDspPluginError::AbiIncompatible {
                reason: format!(
                    "CLAP plugin '{}' does not declare '{}' feature",
                    desc.id, CLAP_FEATURE_AUDIO_EFFECT
                ),
            });
        }
        if sample_rate_hz != SAMPLE_RATE_HZ as u32 {
            return Err(AudioDspPluginError::UnsupportedSampleRate {
                actual_hz: sample_rate_hz,
                supported_min_hz: SAMPLE_RATE_HZ as u32,
                supported_max_hz: SAMPLE_RATE_HZ as u32,
            });
        }
        if frame_samples == 0 || frame_samples > FRAME_SAMPLES {
            return Err(AudioDspPluginError::UnsupportedFrameSize {
                actual: frame_samples,
                min_frames: 1,
                max_frames: FRAME_SAMPLES,
            });
        }
        if latency_samples > max_latency_samples {
            return Err(AudioDspPluginError::ExcessiveLatency {
                reported_samples: latency_samples,
                max_allowed_samples: max_latency_samples,
            });
        }

        let main_in = ports
            .inputs
            .iter()
            .find(|p| p.is_main)
            .or_else(|| ports.inputs.first())
            .ok_or_else(|| AudioDspPluginError::AbiIncompatible {
                reason: "CLAP plugin exposes no audio input ports".to_string(),
            })?;
        let main_out = ports
            .outputs
            .iter()
            .find(|p| p.is_main)
            .or_else(|| ports.outputs.first())
            .ok_or_else(|| AudioDspPluginError::AbiIncompatible {
                reason: "CLAP plugin exposes no audio output ports".to_string(),
            })?;

        let routing = match (main_in.channel_count, main_out.channel_count) {
            (1, 1) => ClapChannelRouting::MonoDirect,
            (2, 2) => ClapChannelRouting::StereoDualMono,
            (in_ch, out_ch) => {
                return Err(AudioDspPluginError::AbiIncompatible {
                    reason: format!(
                        "unsupported main audio port layout {in_ch}-in / {out_ch}-out (voice pipeline requires 1x1 mono or 2x2 stereo)"
                    ),
                });
            }
        };

        Ok(ClapNegotiatedFormat {
            sample_rate_hz,
            frame_samples,
            routing,
            latency_samples,
        })
    }

    fn push_unique_path(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
        if !candidate.as_os_str().is_empty() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }

    /// Standard OS discovery paths defined by the MIT CLAP specification (`entry.h`),
    /// plus `CLAP_PATH` environment overrides (deduplicated).
    pub fn standard_clap_search_paths() -> Vec<PathBuf> {
        let mut dirs = Vec::new();

        if let Some(env_paths) = std::env::var_os("CLAP_PATH") {
            for p in std::env::split_paths(&env_paths) {
                push_unique_path(&mut dirs, p);
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Some(common) = std::env::var_os("COMMONPROGRAMFILES") {
                push_unique_path(&mut dirs, PathBuf::from(common).join("CLAP"));
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                push_unique_path(
                    &mut dirs,
                    PathBuf::from(local).join("Programs").join("Common").join("CLAP"),
                );
            }
        }

        #[cfg(target_os = "macos")]
        {
            push_unique_path(&mut dirs, PathBuf::from("/Library/Audio/Plug-Ins/CLAP"));
            if let Some(home) = std::env::var_os("HOME") {
                push_unique_path(
                    &mut dirs,
                    PathBuf::from(home).join("Library/Audio/Plug-Ins/CLAP"),
                );
            }
        }

        #[cfg(target_os = "linux")]
        {
            push_unique_path(&mut dirs, PathBuf::from("/usr/lib/clap"));
            if let Some(home) = std::env::var_os("HOME") {
                push_unique_path(&mut dirs, PathBuf::from(home).join(".clap"));
            }
        }

        dirs
    }

    /// Discovers `.clap` plugin binaries/bundles under `search_dirs` (sorted, deduplicated).
    ///
    /// On Windows and Linux `.clap` plugins are shared library files; on macOS `.clap` plugins
    /// are CFBundle directories ending in `.clap`. Both shapes are recognized cleanly.
    pub fn discover_clap_bundles_in(search_dirs: &[PathBuf]) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for dir in search_dirs {
            scan_clap_dir(dir, 0, &mut found);
        }
        found.sort();
        found.dedup();
        found
    }

    fn scan_clap_dir(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        // Bound recursion depth to avoid symlink loops or huge trees.
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_clap_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("clap"))
                .unwrap_or(false);
            if is_clap_ext {
                // On macOS a `.clap` bundle is a directory; on Windows/Linux it is a file.
                if path.is_file() || path.is_dir() {
                    out.push(path);
                }
            } else if path.is_dir() {
                // Skip symlinks during recursive scan for safety.
                let is_symlink = std::fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(true);
                if !is_symlink {
                    scan_clap_dir(&path, depth + 1, out);
                }
            }
        }
    }

    /// Low-level CLAP plugin backend boundary.
    ///
    /// Concrete V2.5 implementations include:
    /// - Out-of-process sidecar proxy (recommended for untrusted native C/C++ `.clap` binaries)
    /// - In-process `clack-host` / `clap-sys` adapter (for trusted/first-party Rust CLAP plugins)
    /// - In-memory mock plugins for deterministic unit testing and real-time benchmarking
    pub trait ClapPluginBackend: Send {
        fn descriptor(&self) -> ClapPluginDescriptor;
        fn audio_ports(&self) -> ClapAudioPortsConfig;
        fn latency_samples(&self) -> u32 {
            0
        }
        fn isolation_mode(&self) -> AudioDspIsolationMode {
            AudioDspIsolationMode::OutOfProcessSidecar
        }

        /// Mirrors `clap_plugin_t::activate(sample_rate, min_frames_count, max_frames_count)`.
        fn activate(
            &mut self,
            sample_rate_hz: f64,
            min_frames_count: u32,
            max_frames_count: u32,
        ) -> Result<(), AudioDspPluginError>;

        /// Mirrors `clap_plugin_t::start_processing()`.
        fn start_processing(&mut self) -> Result<(), AudioDspPluginError>;

        /// Mirrors `clap_plugin_t::process()`.
        /// `inputs` and `outputs` slices match the negotiated channel count (1 for mono, 2 for stereo),
        /// each slice having length `frame_samples`.
        fn process(
            &mut self,
            inputs: &[&[f32]],
            outputs: &mut [&mut [f32]],
            frame_index: u64,
        ) -> ClapProcessStatus;

        /// Mirrors `clap_plugin_t::stop_processing()`.
        fn stop_processing(&mut self);

        /// Mirrors `clap_plugin_t::deactivate()`.
        fn deactivate(&mut self);

        /// Mirrors `clap_plugin_t::reset()`.
        fn reset(&mut self) {}
    }

    /// Adapts any [`ClapPluginBackend`] into a real-time safe [`AudioDspPluginStage`].
    ///
    /// Pre-allocates fixed 480-sample channel scratch buffers so `process_frame` performs
    /// **zero heap allocations**, enforces the CLAP activation state machine, and guarantees
    /// `stop_processing()` -> `deactivate()` ordering on unload or drop.
    pub struct ClapHostStageAdapter<B: ClapPluginBackend> {
        backend: B,
        hook_point: DspHookPoint,
        max_latency_samples: u32,
        lifecycle: ClapLifecycleState,
        negotiated: Option<ClapNegotiatedFormat>,
        in_l: [f32; FRAME_SAMPLES],
        in_r: [f32; FRAME_SAMPLES],
        out_l: [f32; FRAME_SAMPLES],
        out_r: [f32; FRAME_SAMPLES],
    }

    impl<B: ClapPluginBackend> ClapHostStageAdapter<B> {
        pub fn new(backend: B, hook_point: DspHookPoint) -> Self {
            Self {
                backend,
                hook_point,
                max_latency_samples: DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
                lifecycle: ClapLifecycleState::Created,
                negotiated: None,
                in_l: [0.0; FRAME_SAMPLES],
                in_r: [0.0; FRAME_SAMPLES],
                out_l: [0.0; FRAME_SAMPLES],
                out_r: [0.0; FRAME_SAMPLES],
            }
        }

        pub fn with_max_latency_samples(mut self, max_samples: u32) -> Self {
            self.max_latency_samples = max_samples;
            self
        }

        pub fn lifecycle_state(&self) -> ClapLifecycleState {
            self.lifecycle
        }

        pub fn negotiated_format(&self) -> Option<&ClapNegotiatedFormat> {
            self.negotiated.as_ref()
        }

        pub fn backend(&self) -> &B {
            &self.backend
        }
    }

    impl<B: ClapPluginBackend> AudioDspPluginStage for ClapHostStageAdapter<B> {
        fn descriptor(&self) -> AudioDspStageDescriptor {
            let d = self.backend.descriptor();
            AudioDspStageDescriptor {
                plugin_id: d.id,
                name: d.name,
                version: d.version,
                vendor: d.vendor,
                kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                latency_samples: self.backend.latency_samples(),
                hook_point: self.hook_point,
                isolation_mode: self.backend.isolation_mode(),
                supports_48k_mono_10ms: true,
            }
        }

        fn activate(
            &mut self,
            sample_rate_hz: u32,
            max_frame_samples: usize,
        ) -> Result<(), AudioDspPluginError> {
            if self.lifecycle != ClapLifecycleState::Created {
                self.deactivate();
            }

            let desc = self.backend.descriptor();
            let ports = self.backend.audio_ports();
            let latency = self.backend.latency_samples();
            let format = negotiate_voice_format(
                &desc,
                &ports,
                latency,
                self.max_latency_samples,
                sample_rate_hz,
                max_frame_samples,
            )?;

            self.backend.activate(
                sample_rate_hz as f64,
                max_frame_samples as u32,
                max_frame_samples as u32,
            )?;
            self.lifecycle = ClapLifecycleState::Activated;

            if let Err(err) = self.backend.start_processing() {
                self.backend.deactivate();
                self.lifecycle = ClapLifecycleState::Created;
                return Err(err);
            }

            self.lifecycle = ClapLifecycleState::Processing;
            self.negotiated = Some(format);
            Ok(())
        }

        fn process_frame(
            &mut self,
            frame: &mut [f32; FRAME_SAMPLES],
            ctx: AudioDspContext,
        ) -> Result<(), AudioDspPluginError> {
            if self.lifecycle != ClapLifecycleState::Processing {
                return Err(AudioDspPluginError::Unloaded);
            }
            let Some(format) = self.negotiated.as_ref() else {
                return Err(AudioDspPluginError::Unloaded);
            };

            let status = match format.routing {
                ClapChannelRouting::MonoDirect => {
                    self.in_l.copy_from_slice(frame);
                    // Zero output buffer before plugin invocation so a silent/sleeping plugin
                    // that skips writing outputs can never replay stale PCM from prior frames.
                    self.out_l.fill(0.0);
                    let inputs: [&[f32]; 1] = [&self.in_l[..]];
                    let mut outputs: [&mut [f32]; 1] = [&mut self.out_l[..]];
                    self.backend.process(&inputs, &mut outputs, ctx.frame_index)
                }
                ClapChannelRouting::StereoDualMono => {
                    self.in_l.copy_from_slice(frame);
                    self.in_r.copy_from_slice(frame);
                    self.out_l.fill(0.0);
                    self.out_r.fill(0.0);
                    let inputs: [&[f32]; 2] = [&self.in_l[..], &self.in_r[..]];
                    let mut outputs: [&mut [f32]; 2] = [&mut self.out_l[..], &mut self.out_r[..]];
                    self.backend.process(&inputs, &mut outputs, ctx.frame_index)
                }
            };

            match status {
                ClapProcessStatus::Error => Err(AudioDspPluginError::ProcessingFailed(
                    "CLAP plugin returned CLAP_PROCESS_ERROR".to_string(),
                )),
                ClapProcessStatus::Continue
                | ClapProcessStatus::ContinueIfNotQuiet
                | ClapProcessStatus::Tail
                | ClapProcessStatus::Sleep => {
                    match format.routing {
                        ClapChannelRouting::MonoDirect => {
                            frame.copy_from_slice(&self.out_l);
                        }
                        ClapChannelRouting::StereoDualMono => {
                            for (dst, (&l, &r)) in frame
                                .iter_mut()
                                .zip(self.out_l.iter().zip(self.out_r.iter()))
                            {
                                *dst = 0.5 * (l + r);
                            }
                        }
                    }
                    Ok(())
                }
            }
        }

        fn reset(&mut self) {
            if self.lifecycle != ClapLifecycleState::Created {
                self.backend.reset();
            }
            self.in_l.fill(0.0);
            self.in_r.fill(0.0);
            self.out_l.fill(0.0);
            self.out_r.fill(0.0);
        }

        fn deactivate(&mut self) {
            if self.lifecycle == ClapLifecycleState::Processing {
                self.backend.stop_processing();
                self.lifecycle = ClapLifecycleState::Activated;
            }
            if self.lifecycle == ClapLifecycleState::Activated {
                self.backend.deactivate();
                self.lifecycle = ClapLifecycleState::Created;
            }
            self.negotiated = None;
        }
    }

    impl<B: ClapPluginBackend> Drop for ClapHostStageAdapter<B> {
        fn drop(&mut self) {
            self.deactivate();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use super::clap::*;
    use super::*;
    use crate::audio_dsp::{BypassSuppressor, DspChain, DspConfig, NoiseMode, RnnoiseSuppressor};

    fn sine_frame(freq_hz: f32, amp: f32, frame_idx: usize) -> [f32; FRAME_SAMPLES] {
        let mut out = [0.0f32; FRAME_SAMPLES];
        for (i, s) in out.iter_mut().enumerate() {
            let t = (frame_idx * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE_HZ;
            *s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
        }
        out
    }

    fn rms(frame: &[f32; FRAME_SAMPLES]) -> f32 {
        (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt()
    }

    struct PanickingStage;
    impl AudioDspPluginStage for PanickingStage {
        fn descriptor(&self) -> AudioDspStageDescriptor {
            AudioDspStageDescriptor {
                plugin_id: "test.panicker".to_string(),
                name: "Panicking Plugin".to_string(),
                version: "0.1.0".to_string(),
                vendor: "Test".to_string(),
                kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                latency_samples: 0,
                hook_point: DspHookPoint::PostSuppressor,
                isolation_mode: AudioDspIsolationMode::InProcessGuarded,
                supports_48k_mono_10ms: true,
            }
        }

        fn process_frame(
            &mut self,
            frame: &mut [f32; FRAME_SAMPLES],
            _ctx: AudioDspContext,
        ) -> Result<(), AudioDspPluginError> {
            // Partially corrupt buffer before panicking to verify stack rollback.
            frame[0] = f32::NAN;
            frame[1] = 999.0;
            panic!("simulated plugin crash");
        }
    }

    struct FailingStage {
        fail_remaining: u32,
        emit_nan: bool,
    }
    impl AudioDspPluginStage for FailingStage {
        fn descriptor(&self) -> AudioDspStageDescriptor {
            AudioDspStageDescriptor {
                plugin_id: "test.failing".to_string(),
                name: "Failing Plugin".to_string(),
                version: "0.1.0".to_string(),
                vendor: "Test".to_string(),
                kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                latency_samples: 0,
                hook_point: DspHookPoint::PostSuppressor,
                isolation_mode: AudioDspIsolationMode::InProcessGuarded,
                supports_48k_mono_10ms: true,
            }
        }

        fn process_frame(
            &mut self,
            frame: &mut [f32; FRAME_SAMPLES],
            _ctx: AudioDspContext,
        ) -> Result<(), AudioDspPluginError> {
            if self.fail_remaining > 0 {
                self.fail_remaining -= 1;
                if self.emit_nan {
                    frame[42] = f32::NAN;
                    return Ok(());
                }
                frame[0] = -0.999;
                return Err(AudioDspPluginError::ProcessingFailed("dsp fault".to_string()));
            }
            for s in frame.iter_mut() {
                *s *= 0.5;
            }
            Ok(())
        }
    }

    struct SlowStage {
        sleep: Duration,
    }
    impl AudioDspPluginStage for SlowStage {
        fn descriptor(&self) -> AudioDspStageDescriptor {
            AudioDspStageDescriptor {
                plugin_id: "test.slow".to_string(),
                name: "Slow Plugin".to_string(),
                version: "0.1.0".to_string(),
                vendor: "Test".to_string(),
                kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                latency_samples: 0,
                hook_point: DspHookPoint::PostSuppressor,
                isolation_mode: AudioDspIsolationMode::InProcessGuarded,
                supports_48k_mono_10ms: true,
            }
        }

        fn process_frame(
            &mut self,
            frame: &mut [f32; FRAME_SAMPLES],
            _ctx: AudioDspContext,
        ) -> Result<(), AudioDspPluginError> {
            thread::sleep(self.sleep);
            for s in frame.iter_mut() {
                *s *= 0.8;
            }
            Ok(())
        }
    }

    struct LifecycleTrackingStage {
        activated: Arc<AtomicU32>,
        deactivated: Arc<AtomicU32>,
        gain: f32,
        hook_point: DspHookPoint,
    }
    impl AudioDspPluginStage for LifecycleTrackingStage {
        fn descriptor(&self) -> AudioDspStageDescriptor {
            AudioDspStageDescriptor {
                plugin_id: "test.lifecycle".to_string(),
                name: "Lifecycle Stage".to_string(),
                version: "1.0.0".to_string(),
                vendor: "Test".to_string(),
                kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                latency_samples: 0,
                hook_point: self.hook_point,
                isolation_mode: AudioDspIsolationMode::InProcessGuarded,
                supports_48k_mono_10ms: true,
            }
        }

        fn activate(
            &mut self,
            _sample_rate_hz: u32,
            _max_frame_samples: usize,
        ) -> Result<(), AudioDspPluginError> {
            self.activated.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn process_frame(
            &mut self,
            frame: &mut [f32; FRAME_SAMPLES],
            _ctx: AudioDspContext,
        ) -> Result<(), AudioDspPluginError> {
            for s in frame.iter_mut() {
                *s *= self.gain;
            }
            Ok(())
        }

        fn deactivate(&mut self) {
            self.deactivated.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct MockClapPlugin {
        desc: ClapPluginDescriptor,
        ports: ClapAudioPortsConfig,
        latency: u32,
        gain_l: f32,
        gain_r: f32,
        return_error: bool,
        activated: bool,
        processing: bool,
        stop_before_deactivate_ok: Arc<AtomicBool>,
    }

    impl MockClapPlugin {
        fn new(ports: ClapAudioPortsConfig, gain_l: f32, gain_r: f32) -> Self {
            Self {
                desc: ClapPluginDescriptor {
                    clap_version: HOST_CLAP_VERSION,
                    id: "org.rushhush.mock-clap-eq".to_string(),
                    name: "Mock CLAP Voice Processor".to_string(),
                    vendor: "RushHush Eval".to_string(),
                    url: "https://github.com/RushHush/rushhush-desktop".to_string(),
                    version: "0.1.0".to_string(),
                    description: "In-memory mock CLAP plugin for evaluation".to_string(),
                    features: vec![
                        CLAP_FEATURE_AUDIO_EFFECT.to_string(),
                        CLAP_FEATURE_EQUALIZER.to_string(),
                    ],
                },
                ports,
                latency: 0,
                gain_l,
                gain_r,
                return_error: false,
                activated: false,
                processing: false,
                stop_before_deactivate_ok: Arc::new(AtomicBool::new(true)),
            }
        }
    }

    impl ClapPluginBackend for MockClapPlugin {
        fn descriptor(&self) -> ClapPluginDescriptor {
            self.desc.clone()
        }

        fn audio_ports(&self) -> ClapAudioPortsConfig {
            self.ports.clone()
        }

        fn latency_samples(&self) -> u32 {
            self.latency
        }

        fn activate(
            &mut self,
            _sample_rate_hz: f64,
            _min_frames_count: u32,
            _max_frames_count: u32,
        ) -> Result<(), AudioDspPluginError> {
            self.activated = true;
            Ok(())
        }

        fn start_processing(&mut self) -> Result<(), AudioDspPluginError> {
            self.processing = true;
            Ok(())
        }

        fn process(
            &mut self,
            inputs: &[&[f32]],
            outputs: &mut [&mut [f32]],
            _frame_index: u64,
        ) -> ClapProcessStatus {
            if self.return_error {
                return ClapProcessStatus::Error;
            }
            if inputs.len() == 1 && outputs.len() == 1 {
                for (o, &i) in outputs[0].iter_mut().zip(inputs[0].iter()) {
                    *o = i * self.gain_l;
                }
            } else if inputs.len() == 2 && outputs.len() == 2 {
                for (o, &i) in outputs[0].iter_mut().zip(inputs[0].iter()) {
                    *o = i * self.gain_l;
                }
                for (o, &i) in outputs[1].iter_mut().zip(inputs[1].iter()) {
                    *o = i * self.gain_r;
                }
            }
            ClapProcessStatus::Continue
        }

        fn stop_processing(&mut self) {
            self.processing = false;
        }

        fn deactivate(&mut self) {
            if self.processing {
                self.stop_before_deactivate_ok
                    .store(false, Ordering::SeqCst);
            }
            self.activated = false;
        }
    }

    #[test]
    fn normal_passthrough_and_gain_stage_process_cleanly() {
        let slot = AudioDspPluginSlot::new();
        assert_eq!(slot.state(), SlotState::Empty);

        let original = sine_frame(1000.0, 0.4, 0);
        let mut frame = original;
        assert_eq!(slot.process_frame(&mut frame), StageProcessOutcome::Bypassed);
        assert_eq!(frame, original);

        slot.attach(Box::new(PassThroughStage::new(DspHookPoint::PostSuppressor)))
            .expect("attach passthrough");
        assert_eq!(slot.state(), SlotState::Active);
        let outcome = slot.process_frame(&mut frame);
        assert!(matches!(outcome, StageProcessOutcome::Processed { .. }));
        assert_eq!(frame, original);

        slot.attach(Box::new(GainStage::new(0.5, DspHookPoint::PostSuppressor)))
            .expect("attach gain");
        let mut gained = original;
        let outcome = slot.process_frame(&mut gained);
        assert!(matches!(outcome, StageProcessOutcome::Processed { .. }));
        assert!((rms(&gained) - rms(&original) * 0.5).abs() < 1e-4);

        let snap = slot.snapshot();
        assert_eq!(snap.processed_frames, 2);
        assert_eq!(snap.error_count, 0);
        assert_eq!(snap.panic_count, 0);
    }

    #[test]
    fn panic_auto_bypass_rolls_back_frame_and_keeps_voice_flowing() {
        let slot = Arc::new(AudioDspPluginSlot::new());
        slot.attach(Box::new(PanickingStage))
            .expect("attach panicking stage");

        let cfg = DspConfig {
            noise_mode: NoiseMode::Off,
            high_pass_hz: 0.0,
            gate_enabled: false,
            ..DspConfig::default()
        };
        let mut chain = DspChain::with_plugin_slot(cfg, Box::new(BypassSuppressor), Arc::clone(&slot));

        let original = sine_frame(440.0, 0.3, 0);
        let mut frame1 = original;
        let (vad1, open1) = chain.process_frame(&mut frame1);
        assert!(open1);
        assert!(vad1 > 0.5);
        assert_eq!(
            frame1, original,
            "corrupted samples before panic MUST be rolled back to clean audio"
        );
        assert_eq!(slot.state(), SlotState::Tripped);

        // Subsequent frames bypass immediately in O(1) without re-invoking the broken plugin.
        let mut frame2 = original;
        let (vad2, open2) = chain.process_frame(&mut frame2);
        assert!(open2);
        assert!(vad2 > 0.5);
        assert_eq!(frame2, original);

        let snap = slot.snapshot();
        assert_eq!(snap.panic_count, 1);
        assert_eq!(snap.bypassed_frames, 2);
        assert!(matches!(
            snap.trip_reason,
            Some(CircuitTripReason::Panicked { .. })
        ));
    }

    #[test]
    fn error_and_nan_circuit_breaker_trips_and_recovers() {
        let slot = AudioDspPluginSlot::with_config(CircuitBreakerConfig {
            max_consecutive_errors: 3,
            ..CircuitBreakerConfig::default()
        });
        slot.attach(Box::new(FailingStage {
            fail_remaining: 10,
            emit_nan: false,
        }))
        .expect("attach failing stage");

        let original = sine_frame(880.0, 0.25, 0);
        for expected in [
            StageProcessOutcome::ErrorRollback,
            StageProcessOutcome::ErrorRollback,
            StageProcessOutcome::TrippedBypass,
            StageProcessOutcome::Bypassed,
        ] {
            let mut f = original;
            assert_eq!(slot.process_frame(&mut f), expected);
            assert_eq!(f, original, "voice audio must remain clean on every error");
        }
        assert_eq!(slot.state(), SlotState::Tripped);
        assert!(matches!(
            slot.snapshot().trip_reason,
            Some(CircuitTripReason::ConsecutiveErrors { consecutive: 3, .. })
        ));

        // NaN output must also be caught, rolled back, and tripped.
        slot.attach(Box::new(FailingStage {
            fail_remaining: 5,
            emit_nan: true,
        }))
        .expect("attach nan stage");
        for i in 0..3 {
            let mut f = original;
            let outcome = slot.process_frame(&mut f);
            assert!(f.iter().all(|s| s.is_finite()));
            assert_eq!(f, original);
            if i < 2 {
                assert_eq!(outcome, StageProcessOutcome::ErrorRollback);
            } else {
                assert_eq!(outcome, StageProcessOutcome::TrippedBypass);
            }
        }
        assert_eq!(slot.state(), SlotState::Tripped);
    }

    #[test]
    fn consecutive_overrun_auto_bypass_trips_circuit_breaker() {
        let slot = AudioDspPluginSlot::with_config(CircuitBreakerConfig {
            frame_budget_us: 1_000, // 1ms budget for fast deterministic test
            max_consecutive_overruns: 3,
            ..CircuitBreakerConfig::default()
        });
        slot.attach(Box::new(SlowStage {
            sleep: Duration::from_millis(4),
        }))
        .expect("attach slow stage");

        let original = sine_frame(500.0, 0.4, 0);
        let mut f1 = original;
        assert!(matches!(
            slot.process_frame(&mut f1),
            StageProcessOutcome::Processed { .. }
        ));
        let mut f2 = original;
        assert!(matches!(
            slot.process_frame(&mut f2),
            StageProcessOutcome::Processed { .. }
        ));
        let mut f3 = original;
        assert_eq!(slot.process_frame(&mut f3), StageProcessOutcome::TrippedBypass);
        assert_eq!(f3, original, "tripping frame rolled back to clean audio");
        assert_eq!(slot.state(), SlotState::Tripped);

        // Next frame bypasses without sleeping at all (< 1ms).
        let start = Instant::now();
        let mut f4 = original;
        assert_eq!(slot.process_frame(&mut f4), StageProcessOutcome::Bypassed);
        assert!(start.elapsed() < Duration::from_millis(2));
        assert_eq!(f4, original);

        let snap = slot.snapshot();
        assert_eq!(snap.overrun_count, 3);
        assert_eq!(snap.processed_frames, 2);
        assert_eq!(snap.bypassed_frames, 2);
        assert!(matches!(
            snap.trip_reason,
            Some(CircuitTripReason::LatencyBudgetExceeded { consecutive: 3, .. })
        ));

        // Re-arming resets the breaker cleanly.
        assert!(slot.reset_circuit_breaker());
        assert_eq!(slot.state(), SlotState::Active);
    }

    #[test]
    fn hot_swap_unload_and_manual_bypass_work_without_blocking() {
        let activated = Arc::new(AtomicU32::new(0));
        let deactivated = Arc::new(AtomicU32::new(0));
        let slot = Arc::new(AudioDspPluginSlot::new());

        slot.attach(Box::new(LifecycleTrackingStage {
            activated: Arc::clone(&activated),
            deactivated: Arc::clone(&deactivated),
            gain: 0.5,
            hook_point: DspHookPoint::PostSuppressor,
        }))
        .expect("attach v1");
        assert_eq!(activated.load(Ordering::SeqCst), 1);
        assert_eq!(deactivated.load(Ordering::SeqCst), 0);

        let original = sine_frame(600.0, 0.4, 0);
        let mut f = original;
        assert!(matches!(
            slot.process_frame(&mut f),
            StageProcessOutcome::Processed { .. }
        ));
        assert!((rms(&f) - rms(&original) * 0.5).abs() < 1e-4);

        // Manual bypass preserves plugin without unloading.
        slot.set_manual_bypass(true);
        assert_eq!(slot.state(), SlotState::ManualBypass);
        let mut bypassed = original;
        assert_eq!(slot.process_frame(&mut bypassed), StageProcessOutcome::Bypassed);
        assert_eq!(bypassed, original);
        slot.set_manual_bypass(false);
        assert_eq!(slot.state(), SlotState::Active);

        // Hot-swap displaces v1 (deactivating it) and activates v2 at PostGate.
        slot.attach(Box::new(LifecycleTrackingStage {
            activated: Arc::clone(&activated),
            deactivated: Arc::clone(&deactivated),
            gain: 0.25,
            hook_point: DspHookPoint::PostGate,
        }))
        .expect("hot-swap v2");
        assert_eq!(activated.load(Ordering::SeqCst), 2);
        assert_eq!(deactivated.load(Ordering::SeqCst), 1);
        assert_eq!(slot.hook_point(), DspHookPoint::PostGate);

        let mut f2 = original;
        assert!(matches!(
            slot.process_frame(&mut f2),
            StageProcessOutcome::Processed { .. }
        ));
        assert!((rms(&f2) - rms(&original) * 0.25).abs() < 1e-4);

        // Detach cleanly deactivates v2 and returns to Empty.
        let removed = slot.detach();
        assert!(removed.is_some());
        assert_eq!(deactivated.load(Ordering::SeqCst), 2);
        assert_eq!(slot.state(), SlotState::Empty);
    }

    #[test]
    fn audio_thread_never_blocks_during_concurrent_hot_swap() {
        let slot = Arc::new(AudioDspPluginSlot::new());
        slot.attach(Box::new(GainStage::new(0.5, DspHookPoint::PostSuppressor)))
            .expect("attach initial");

        let barrier = Arc::new(Barrier::new(2));
        let stop = Arc::new(AtomicBool::new(false));
        let slot_ctrl = Arc::clone(&slot);
        let barrier_ctrl = Arc::clone(&barrier);
        let stop_ctrl = Arc::clone(&stop);

        let control = thread::spawn(move || {
            barrier_ctrl.wait();
            for i in 0..40 {
                let gain = if i % 2 == 0 { 0.5 } else { 0.75 };
                let _ = slot_ctrl.attach(Box::new(GainStage::new(
                    gain,
                    DspHookPoint::PostSuppressor,
                )));
            }
            stop_ctrl.store(true, Ordering::Release);
        });

        barrier.wait();
        let original = sine_frame(440.0, 0.3, 0);
        let mut frames = 0u64;
        while !stop.load(Ordering::Acquire) || frames < 50 {
            let mut f = original;
            let outcome = slot.process_frame(&mut f);
            assert!(
                matches!(
                    outcome,
                    StageProcessOutcome::Processed { .. }
                        | StageProcessOutcome::ContendedBypass
                        | StageProcessOutcome::Bypassed
                ),
                "unexpected outcome during concurrent hot-swap: {outcome:?}"
            );
            assert!(f.iter().all(|s| s.is_finite()));
            frames += 1;
        }
        control.join().expect("control thread joined");
    }

    #[test]
    fn zero_impact_when_no_plugin_slot_attached_to_dsp_chain() {
        let cfg = DspConfig {
            noise_mode: NoiseMode::Rnnoise,
            high_pass_hz: 80.0,
            gate_enabled: true,
            ..DspConfig::default()
        };
        let mut plain = DspChain::new(cfg.clone(), Box::new(RnnoiseSuppressor::new()));
        let mut with_empty_slot = DspChain::with_plugin_slot(
            cfg,
            Box::new(RnnoiseSuppressor::new()),
            Arc::new(AudioDspPluginSlot::new()),
        );

        for idx in 0..8 {
            let mut a = sine_frame(440.0, 0.25, idx);
            let mut b = a;
            let res_a = plain.process_frame(&mut a);
            let res_b = with_empty_slot.process_frame(&mut b);
            assert_eq!(res_a, res_b);
            assert_eq!(a, b);
        }
    }

    #[test]
    fn clap_negotiation_handles_mono_stereo_and_rejects_incompatible() {
        let mono_plugin = MockClapPlugin::new(ClapAudioPortsConfig::mono_io(), 0.5, 0.5);
        let mono_fmt = negotiate_voice_format(
            &mono_plugin.descriptor(),
            &mono_plugin.audio_ports(),
            0,
            DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
            SAMPLE_RATE_HZ as u32,
            FRAME_SAMPLES,
        )
        .expect("mono negotiation");
        assert_eq!(mono_fmt.routing, ClapChannelRouting::MonoDirect);

        let stereo_plugin = MockClapPlugin::new(ClapAudioPortsConfig::stereo_io(), 0.6, 0.4);
        let stereo_fmt = negotiate_voice_format(
            &stereo_plugin.descriptor(),
            &stereo_plugin.audio_ports(),
            128,
            DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
            SAMPLE_RATE_HZ as u32,
            FRAME_SAMPLES,
        )
        .expect("stereo dual-mono negotiation");
        assert_eq!(stereo_fmt.routing, ClapChannelRouting::StereoDualMono);
        assert_eq!(stereo_fmt.latency_samples, 128);

        // Rejects non-audio-effect (instrument).
        let mut synth = mono_plugin.descriptor();
        synth.features = vec![CLAP_FEATURE_INSTRUMENT.to_string()];
        assert!(matches!(
            negotiate_voice_format(
                &synth,
                &ClapAudioPortsConfig::mono_io(),
                0,
                DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
                SAMPLE_RATE_HZ as u32,
                FRAME_SAMPLES,
            ),
            Err(AudioDspPluginError::AbiIncompatible { .. })
        ));

        // Rejects excessive lookahead latency (> 50ms voice ceiling).
        assert!(matches!(
            negotiate_voice_format(
                &mono_plugin.descriptor(),
                &ClapAudioPortsConfig::mono_io(),
                4800,
                DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
                SAMPLE_RATE_HZ as u32,
                FRAME_SAMPLES,
            ),
            Err(AudioDspPluginError::ExcessiveLatency { .. })
        ));

        // Rejects incompatible CLAP 0.x ABI version.
        let mut old_abi = mono_plugin.descriptor();
        old_abi.clap_version = ClapVersion {
            major: 0,
            minor: 26,
            revision: 0,
        };
        assert!(matches!(
            negotiate_voice_format(
                &old_abi,
                &ClapAudioPortsConfig::mono_io(),
                0,
                DEFAULT_MAX_VOICE_LATENCY_SAMPLES,
                SAMPLE_RATE_HZ as u32,
                FRAME_SAMPLES,
            ),
            Err(AudioDspPluginError::AbiIncompatible { .. })
        ));
    }

    #[test]
    fn clap_host_stage_adapter_mono_stereo_error_and_safe_unload() {
        let slot = AudioDspPluginSlot::new();
        let stereo_plugin = MockClapPlugin::new(ClapAudioPortsConfig::stereo_io(), 0.6, 0.2);
        let order_ok = Arc::clone(&stereo_plugin.stop_before_deactivate_ok);

        let adapter = ClapHostStageAdapter::new(stereo_plugin, DspHookPoint::PostSuppressor);
        let desc = slot.attach(Box::new(adapter)).expect("attach stereo CLAP adapter");
        assert_eq!(desc.kind, AUDIO_DSP_PLUGIN_KIND);
        assert_eq!(desc.isolation_mode, AudioDspIsolationMode::OutOfProcessSidecar);

        // Stereo dual-mono downmixes 0.5 * (0.6x + 0.2x) = 0.4x.
        let original = sine_frame(1000.0, 0.5, 0);
        let mut processed = original;
        assert!(matches!(
            slot.process_frame(&mut processed),
            StageProcessOutcome::Processed { .. }
        ));
        assert!((rms(&processed) - rms(&original) * 0.4).abs() < 1e-4);

        // Unload calls stop_processing() strictly before deactivate().
        slot.detach();
        assert!(
            order_ok.load(Ordering::SeqCst),
            "CLAP stop_processing must precede deactivate"
        );

        // CLAP_PROCESS_ERROR triggers rollback and trips breaker after 3 frames.
        let mut broken = MockClapPlugin::new(ClapAudioPortsConfig::mono_io(), 1.0, 1.0);
        broken.return_error = true;
        slot.attach(Box::new(ClapHostStageAdapter::new(
            broken,
            DspHookPoint::PostSuppressor,
        )))
        .expect("attach broken CLAP");
        for i in 0..3 {
            let mut f = original;
            let outcome = slot.process_frame(&mut f);
            assert_eq!(f, original);
            if i < 2 {
                assert_eq!(outcome, StageProcessOutcome::ErrorRollback);
            } else {
                assert_eq!(outcome, StageProcessOutcome::TrippedBypass);
            }
        }
        assert_eq!(slot.state(), SlotState::Tripped);
    }

    #[test]
    fn clap_bundle_discovery_finds_files_and_mac_style_bundles() {
        let root = std::env::temp_dir().join(format!(
            "rushhush-clap-discovery-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("VendorA");
        let bundle_dir = root.join("VoiceEQ.clap");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        std::fs::create_dir_all(&bundle_dir).expect("mkdir mac bundle");
        let win_lin_file = nested.join("NoiseGate.clap");
        let ignored_file = nested.join("readme.txt");
        std::fs::write(&win_lin_file, b"mock-clap").expect("write mock clap");
        std::fs::write(&ignored_file, b"ignore").expect("write txt");

        let found = discover_clap_bundles_in(&[root.clone()]);
        assert_eq!(found.len(), 2);
        assert!(found.contains(&bundle_dir));
        assert!(found.contains(&win_lin_file));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parametric_eq_stage_processes_within_budget_and_resets() {
        let slot = AudioDspPluginSlot::new();
        slot.attach(Box::new(ParametricEqStage::new(
            2500.0,
            1.2,
            3.0,
            DspHookPoint::PostSuppressor,
        )))
        .expect("attach EQ");

        for idx in 0..10 {
            let mut f = sine_frame(2500.0, 0.2, idx);
            let outcome = slot.process_frame(&mut f);
            assert!(matches!(outcome, StageProcessOutcome::Processed { .. }));
            assert!(f.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        }
        slot.try_reset();
    }

    #[test]
    fn hook_points_execute_in_expected_dsp_chain_order_and_respect_music_bypass() {
        // 1. PreSuppressor silencing frame causes BypassSuppressor VAD to drop to 0.0 and gate to close.
        let pre_slot = Arc::new(AudioDspPluginSlot::new());
        pre_slot
            .attach(Box::new(GainStage::new(0.0, DspHookPoint::PreSuppressor)))
            .expect("attach pre-suppressor zero gain");
        let cfg = DspConfig {
            noise_mode: NoiseMode::Off,
            high_pass_hz: 0.0,
            gate_enabled: true,
            vad_threshold: 0.3,
            hangover_ms: 0,
            music_bypass: false,
        };
        let mut chain = DspChain::with_plugin_slot(
            cfg.clone(),
            Box::new(BypassSuppressor),
            Arc::clone(&pre_slot),
        );
        let mut frame = sine_frame(800.0, 0.4, 0);
        let (vad, open) = chain.process_frame(&mut frame);
        assert_eq!(vad, 0.0);
        assert!(!open);
        assert_eq!(rms(&frame), 0.0);

        // 2. PostGate runs after VadGate: gate opens on speech, then PostGate scales gated signal.
        let post_gate_slot = Arc::new(AudioDspPluginSlot::new());
        post_gate_slot
            .attach(Box::new(GainStage::new(0.25, DspHookPoint::PostGate)))
            .expect("attach post-gate gain");
        chain.set_plugin_slot(Some(Arc::clone(&post_gate_slot)));
        chain.reset();
        let original = sine_frame(800.0, 0.4, 0);
        let mut f_open = original;
        let (vad_open, is_open) = chain.process_frame(&mut f_open);
        assert!(vad_open > 0.5);
        assert!(is_open);
        // After open gate ramp (0 -> 1) and 0.25x post-gate gain, tail samples are ~0.25x original.
        assert!(rms(&f_open) > 0.01 && rms(&f_open) < rms(&original) * 0.30);

        // 3. music_bypass skips plugin stage completely.
        let music_cfg = DspConfig {
            music_bypass: true,
            ..cfg
        };
        let mut music_chain = DspChain::with_plugin_slot(
            music_cfg,
            Box::new(BypassSuppressor),
            Arc::clone(&pre_slot),
        );
        let mut music_frame = original;
        let (m_vad, m_open) = music_chain.process_frame(&mut music_frame);
        assert_eq!(m_vad, 1.0);
        assert!(m_open);
        assert_eq!(music_frame, original);
    }

    #[test]
    fn attach_rejects_excessive_latency_and_deactivates_without_disturbing_active_stage() {
        struct HighLatencyStage {
            deactivated: Arc<AtomicBool>,
        }
        impl AudioDspPluginStage for HighLatencyStage {
            fn descriptor(&self) -> AudioDspStageDescriptor {
                AudioDspStageDescriptor {
                    plugin_id: "test.high-latency".to_string(),
                    name: "Mastering Lookahead Limiter".to_string(),
                    version: "1.0.0".to_string(),
                    vendor: "Test".to_string(),
                    kind: AUDIO_DSP_PLUGIN_KIND.to_string(),
                    latency_samples: DEFAULT_MAX_VOICE_LATENCY_SAMPLES + 1,
                    hook_point: DspHookPoint::PostSuppressor,
                    isolation_mode: AudioDspIsolationMode::OutOfProcessSidecar,
                    supports_48k_mono_10ms: true,
                }
            }
            fn process_frame(
                &mut self,
                _frame: &mut [f32; FRAME_SAMPLES],
                _ctx: AudioDspContext,
            ) -> Result<(), AudioDspPluginError> {
                Ok(())
            }
            fn deactivate(&mut self) {
                self.deactivated.store(true, Ordering::SeqCst);
            }
        }

        let slot = AudioDspPluginSlot::new();
        slot.attach(Box::new(GainStage::new(0.5, DspHookPoint::PostSuppressor)))
            .expect("attach good stage");
        let deactivated = Arc::new(AtomicBool::new(false));
        let err = slot
            .attach(Box::new(HighLatencyStage {
                deactivated: Arc::clone(&deactivated),
            }))
            .unwrap_err();
        assert!(matches!(err, AudioDspPluginError::ExcessiveLatency { .. }));
        assert!(
            deactivated.load(Ordering::SeqCst),
            "rejected high-latency stage must be deactivated cleanly"
        );
        // Previously active stage remains intact and operational.
        assert_eq!(slot.state(), SlotState::Active);
        assert_eq!(
            slot.snapshot()
                .active_descriptor
                .as_ref()
                .map(|d| d.plugin_id.as_str()),
            Some("rushhush.builtin.gain")
        );
    }

    #[test]
    fn clap_adapter_rolls_back_activate_if_start_processing_fails() {
        struct FailStartClap {
            deactivated: Arc<AtomicBool>,
        }
        impl ClapPluginBackend for FailStartClap {
            fn descriptor(&self) -> ClapPluginDescriptor {
                MockClapPlugin::new(ClapAudioPortsConfig::mono_io(), 1.0, 1.0).descriptor()
            }
            fn audio_ports(&self) -> ClapAudioPortsConfig {
                ClapAudioPortsConfig::mono_io()
            }
            fn activate(
                &mut self,
                _sample_rate_hz: f64,
                _min_frames_count: u32,
                _max_frames_count: u32,
            ) -> Result<(), AudioDspPluginError> {
                Ok(())
            }
            fn start_processing(&mut self) -> Result<(), AudioDspPluginError> {
                Err(AudioDspPluginError::ProcessingFailed(
                    "audio thread init failed".to_string(),
                ))
            }
            fn process(
                &mut self,
                _inputs: &[&[f32]],
                _outputs: &mut [&mut [f32]],
                _frame_index: u64,
            ) -> ClapProcessStatus {
                ClapProcessStatus::Error
            }
            fn stop_processing(&mut self) {}
            fn deactivate(&mut self) {
                self.deactivated.store(true, Ordering::SeqCst);
            }
        }

        let deactivated = Arc::new(AtomicBool::new(false));
        let mut adapter = ClapHostStageAdapter::new(
            FailStartClap {
                deactivated: Arc::clone(&deactivated),
            },
            DspHookPoint::PostSuppressor,
        );
        assert!(adapter
            .activate(SAMPLE_RATE_HZ as u32, FRAME_SAMPLES)
            .is_err());
        assert!(deactivated.load(Ordering::SeqCst));
        assert_eq!(adapter.lifecycle_state(), ClapLifecycleState::Created);
        assert!(!standard_clap_search_paths().is_empty());
    }

    #[test]
    fn attach_catches_panicking_activate_without_disturbing_active_stage() {
        struct PanicOnActivate;
        impl AudioDspPluginStage for PanicOnActivate {
            fn descriptor(&self) -> AudioDspStageDescriptor {
                PassThroughStage::new(DspHookPoint::PostSuppressor).descriptor()
            }
            fn activate(
                &mut self,
                _sample_rate_hz: u32,
                _max_frame_samples: usize,
            ) -> Result<(), AudioDspPluginError> {
                panic!("boom inside activate");
            }
            fn process_frame(
                &mut self,
                _frame: &mut [f32; FRAME_SAMPLES],
                _ctx: AudioDspContext,
            ) -> Result<(), AudioDspPluginError> {
                Ok(())
            }
        }

        let slot = AudioDspPluginSlot::new();
        slot.attach(Box::new(GainStage::new(0.5, DspHookPoint::PostSuppressor)))
            .expect("attach baseline");
        let err = slot.attach(Box::new(PanicOnActivate)).unwrap_err();
        assert!(matches!(err, AudioDspPluginError::Panicked(ref m) if m.contains("boom inside activate")));
        assert_eq!(slot.state(), SlotState::Active);
        assert_eq!(
            slot.snapshot()
                .active_descriptor
                .as_ref()
                .map(|d| d.plugin_id.as_str()),
            Some("rushhush.builtin.gain")
        );
    }

    #[test]
    fn clap_adapter_zeros_output_buffers_so_sleeping_plugin_never_replays_stale_audio() {
        struct SleepOnSecondFrameClap {
            calls: u32,
        }
        impl ClapPluginBackend for SleepOnSecondFrameClap {
            fn descriptor(&self) -> ClapPluginDescriptor {
                MockClapPlugin::new(ClapAudioPortsConfig::mono_io(), 1.0, 1.0).descriptor()
            }
            fn audio_ports(&self) -> ClapAudioPortsConfig {
                ClapAudioPortsConfig::mono_io()
            }
            fn activate(
                &mut self,
                _sample_rate_hz: f64,
                _min_frames_count: u32,
                _max_frames_count: u32,
            ) -> Result<(), AudioDspPluginError> {
                Ok(())
            }
            fn start_processing(&mut self) -> Result<(), AudioDspPluginError> {
                Ok(())
            }
            fn process(
                &mut self,
                inputs: &[&[f32]],
                outputs: &mut [&mut [f32]],
                _frame_index: u64,
            ) -> ClapProcessStatus {
                self.calls += 1;
                if self.calls == 1 {
                    outputs[0].copy_from_slice(inputs[0]);
                    ClapProcessStatus::Continue
                } else {
                    // Deliberately skip writing outputs[0] on Sleep.
                    ClapProcessStatus::Sleep
                }
            }
            fn stop_processing(&mut self) {}
            fn deactivate(&mut self) {}
        }

        let slot = AudioDspPluginSlot::new();
        slot.attach(Box::new(ClapHostStageAdapter::new(
            SleepOnSecondFrameClap { calls: 0 },
            DspHookPoint::PostSuppressor,
        )))
        .expect("attach sleeping CLAP");

        let mut frame1 = sine_frame(440.0, 0.5, 0);
        assert!(matches!(
            slot.process_frame(&mut frame1),
            StageProcessOutcome::Processed { .. }
        ));
        assert!(rms(&frame1) > 0.3);

        let mut frame2 = sine_frame(440.0, 0.5, 1);
        assert!(matches!(
            slot.process_frame(&mut frame2),
            StageProcessOutcome::Processed { .. }
        ));
        assert_eq!(
            rms(&frame2),
            0.0,
            "sleeping CLAP plugin that skips writing output must produce silence, never stale prior-frame PCM"
        );
    }

    /// Reproducible real-time latency & CPU benchmark (run in `--release` mode):
    /// `cargo test -p rushhush-core --release -- --ignored --nocapture benchmark_audio_dsp_plugin_overhead`
    #[test]
    #[ignore = "run manually with --release -- --ignored --nocapture to collect benchmark report"]
    fn benchmark_audio_dsp_plugin_overhead() {
        const WARMUP_FRAMES: usize = 200;
        const BENCH_FRAMES: usize = 10_000; // 100 seconds of 48kHz 10ms real-time audio

        fn measure_chain(label: &str, mut chain: DspChain, frames: usize) {
            let mut samples_ns = Vec::with_capacity(frames);
            for idx in 0..WARMUP_FRAMES {
                let mut f = sine_frame(440.0, 0.25, idx);
                let _ = chain.process_frame(&mut f);
            }
            for idx in 0..frames {
                let mut f = sine_frame(440.0, 0.25, idx + WARMUP_FRAMES);
                let t0 = Instant::now();
                let _ = chain.process_frame(&mut f);
                samples_ns.push(t0.elapsed().as_nanos() as u64);
            }
            samples_ns.sort_unstable();
            let sum_ns: u128 = samples_ns.iter().map(|&v| v as u128).sum();
            let mean_us = (sum_ns as f64 / frames as f64) / 1000.0;
            let p50_us = samples_ns[frames / 2] as f64 / 1000.0;
            let p95_us = samples_ns[(frames * 95) / 100] as f64 / 1000.0;
            let p99_us = samples_ns[(frames * 99) / 100] as f64 / 1000.0;
            let max_us = samples_ns[frames - 1] as f64 / 1000.0;
            let cpu_pct = (mean_us / 10_000.0) * 100.0;
            println!(
                "[BENCH] {label:<44} | n={frames:<5} | mean={mean_us:7.2}us | p50={p50_us:7.2}us | p95={p95_us:7.2}us | p99={p99_us:7.2}us | max={max_us:7.2}us | rt_cpu={cpu_pct:5.2}%"
            );
        }

        let rnnoise_cfg = DspConfig {
            noise_mode: NoiseMode::Rnnoise,
            high_pass_hz: 80.0,
            gate_enabled: true,
            ..DspConfig::default()
        };

        // 1. Baseline built-in RNNoise chain (no plugin slot)
        measure_chain(
            "1. Baseline HPF+RNNoise+Gate (slot=None)",
            DspChain::new(rnnoise_cfg.clone(), Box::new(RnnoiseSuppressor::new())),
            BENCH_FRAMES,
        );

        // 2. Empty AudioDspPluginSlot attached
        measure_chain(
            "2. HPF+RNNoise+Gate + Empty Slot",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                Arc::new(AudioDspPluginSlot::new()),
            ),
            BENCH_FRAMES,
        );

        // 3. PassThroughStage attached (pure framework overhead)
        let slot_pt = Arc::new(AudioDspPluginSlot::new());
        slot_pt
            .attach(Box::new(PassThroughStage::new(DspHookPoint::PostSuppressor)))
            .unwrap();
        measure_chain(
            "3. HPF+RNNoise+Gate + PassThroughStage",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                slot_pt,
            ),
            BENCH_FRAMES,
        );

        // 4. ParametricEqStage attached (realistic voice EQ)
        let slot_eq = Arc::new(AudioDspPluginSlot::new());
        slot_eq
            .attach(Box::new(ParametricEqStage::new(
                2500.0,
                1.2,
                3.0,
                DspHookPoint::PostSuppressor,
            )))
            .unwrap();
        measure_chain(
            "4. HPF+RNNoise+Gate + ParametricEqStage",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                slot_eq,
            ),
            BENCH_FRAMES,
        );

        // 5. CLAP Host Adapter (MonoDirect)
        let slot_clap_mono = Arc::new(AudioDspPluginSlot::new());
        slot_clap_mono
            .attach(Box::new(ClapHostStageAdapter::new(
                MockClapPlugin::new(ClapAudioPortsConfig::mono_io(), 0.9, 0.9),
                DspHookPoint::PostSuppressor,
            )))
            .unwrap();
        measure_chain(
            "5. HPF+RNNoise+Gate + CLAP MonoDirect",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                slot_clap_mono,
            ),
            BENCH_FRAMES,
        );

        // 6. CLAP Host Adapter (StereoDualMono)
        let slot_clap_stereo = Arc::new(AudioDspPluginSlot::new());
        slot_clap_stereo
            .attach(Box::new(ClapHostStageAdapter::new(
                MockClapPlugin::new(ClapAudioPortsConfig::stereo_io(), 0.9, 0.9),
                DspHookPoint::PostSuppressor,
            )))
            .unwrap();
        measure_chain(
            "6. HPF+RNNoise+Gate + CLAP StereoDualMono",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                slot_clap_stereo,
            ),
            BENCH_FRAMES,
        );

        // 7. Tripped circuit breaker O(1) bypass path
        let slot_tripped = Arc::new(AudioDspPluginSlot::new());
        slot_tripped.attach(Box::new(PanickingStage)).unwrap();
        let mut trigger_frame = sine_frame(440.0, 0.25, 0);
        let _ = slot_tripped.process_frame(&mut trigger_frame);
        assert_eq!(slot_tripped.state(), SlotState::Tripped);
        measure_chain(
            "7. HPF+RNNoise+Gate + Tripped Bypass",
            DspChain::with_plugin_slot(
                rnnoise_cfg.clone(),
                Box::new(RnnoiseSuppressor::new()),
                slot_tripped,
            ),
            BENCH_FRAMES,
        );

        // 8. Pure plugin slot overhead isolated (BypassSuppressor, no HPF/Gate)
        let raw_cfg = DspConfig {
            noise_mode: NoiseMode::Off,
            high_pass_hz: 0.0,
            gate_enabled: false,
            ..DspConfig::default()
        };
        let slot_iso_pt = Arc::new(AudioDspPluginSlot::new());
        slot_iso_pt
            .attach(Box::new(PassThroughStage::new(DspHookPoint::PostSuppressor)))
            .unwrap();
        measure_chain(
            "8. Isolated PassThroughStage (slot only)",
            DspChain::with_plugin_slot(raw_cfg.clone(), Box::new(BypassSuppressor), slot_iso_pt),
            BENCH_FRAMES,
        );

        let slot_iso_eq = Arc::new(AudioDspPluginSlot::new());
        slot_iso_eq
            .attach(Box::new(ParametricEqStage::new(
                2500.0,
                1.2,
                3.0,
                DspHookPoint::PostSuppressor,
            )))
            .unwrap();
        measure_chain(
            "9. Isolated ParametricEqStage (slot only)",
            DspChain::with_plugin_slot(raw_cfg.clone(), Box::new(BypassSuppressor), slot_iso_eq),
            BENCH_FRAMES,
        );

        let slot_iso_clap = Arc::new(AudioDspPluginSlot::new());
        slot_iso_clap
            .attach(Box::new(ClapHostStageAdapter::new(
                MockClapPlugin::new(ClapAudioPortsConfig::stereo_io(), 0.9, 0.9),
                DspHookPoint::PostSuppressor,
            )))
            .unwrap();
        measure_chain(
            "10. Isolated CLAP StereoDualMono (adapter)",
            DspChain::with_plugin_slot(raw_cfg, Box::new(BypassSuppressor), slot_iso_clap),
            BENCH_FRAMES,
        );

        // 11. DeepFilterNet3 headroom benchmark (if compiled with default `deepfilternet` feature)
        #[cfg(feature = "deepfilternet")]
        {
            let df_cfg = DspConfig {
                noise_mode: NoiseMode::DeepFilterNet,
                high_pass_hz: 80.0,
                gate_enabled: true,
                ..DspConfig::default()
            };
            measure_chain(
                "11. Baseline HPF+DeepFilterNet3+Gate",
                DspChain::new(
                    df_cfg.clone(),
                    crate::audio_dsp::create_suppressor(NoiseMode::DeepFilterNet),
                ),
                500,
            );
            let slot_df_eq = Arc::new(AudioDspPluginSlot::new());
            slot_df_eq
                .attach(Box::new(ParametricEqStage::new(
                    2500.0,
                    1.2,
                    3.0,
                    DspHookPoint::PostSuppressor,
                )))
                .unwrap();
            measure_chain(
                "12. HPF+DeepFilterNet3+Gate + ParametricEQ",
                DspChain::with_plugin_slot(
                    df_cfg,
                    crate::audio_dsp::create_suppressor(NoiseMode::DeepFilterNet),
                    slot_df_eq,
                ),
                500,
            );
        }
    }
}
