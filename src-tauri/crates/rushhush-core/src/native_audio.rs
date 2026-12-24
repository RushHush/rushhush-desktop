//! Native OS audio capture, multi-peer playback mixer, and DSP engine built on `cpal 0.18`.
//!
//! Runs RushHush's Rust `DspChain` (`80Hz HPF -> RNNoise / DeepFilterNet3 -> VAD Gate`)
//! on a dedicated worker thread so heavy neural inference never blocks the OS audio callback.
//! Supports both standalone microphone loopback tests AND live SFU voice calls (feeding
//! denoised 48kHz 10ms frames to Opus/WebRTC and mixing decoded remote peers at 0–200% volume).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::audio_dsp::{
    create_suppressor, DspChain, DspConfig, NoiseMode, FRAME_SAMPLES, SAMPLE_RATE_HZ,
};

pub const MAX_PLUGIN_CLIP_BYTES: usize = 524_288; // 512 KiB
pub const MAX_PLUGIN_CLIP_DURATION_MS: u32 = 5_000;
pub const MAX_PLUGIN_CLIP_SAMPLES: usize =
    (SAMPLE_RATE_HZ as usize * MAX_PLUGIN_CLIP_DURATION_MS as usize) / 1000; // 240,000 samples (5s @ 48kHz)
pub const DEFAULT_PLUGIN_AUDIO_GAIN: f32 = 0.7;
pub const PLUGIN_CLIP_COOLDOWN_MS: u64 = 1_500;

/// Decodes little-endian signed 16-bit PCM (`PCM16LE`, 1 or 2 channels) to
/// mono `f32` samples at 48 kHz, downmixing interleaved stereo via `(L + R) * 0.5`.
pub fn decode_pcm16_le_to_mono(pcm16_le: &[u8], channels: u8) -> Result<Vec<f32>, String> {
    if channels != 1 && channels != 2 {
        return Err(format!("unsupported channel count {channels}; expected 1 or 2"));
    }
    if pcm16_le.len() > MAX_PLUGIN_CLIP_BYTES {
        return Err(format!(
            "decoded PCM size {} exceeds {} byte limit",
            pcm16_le.len(),
            MAX_PLUGIN_CLIP_BYTES
        ));
    }
    let frame_bytes = (channels as usize) * 2;
    if pcm16_le.len() % frame_bytes != 0 {
        return Err(format!(
            "decoded PCM size {} is not aligned to {frame_bytes}-byte frames",
            pcm16_le.len()
        ));
    }
    let frames = pcm16_le.len() / frame_bytes;
    if frames > MAX_PLUGIN_CLIP_SAMPLES {
        return Err(format!(
            "clip duration exceeds {MAX_PLUGIN_CLIP_DURATION_MS}ms ({frames} frames > {MAX_PLUGIN_CLIP_SAMPLES})"
        ));
    }
    let mut out = Vec::with_capacity(frames);
    if channels == 1 {
        for chunk in pcm16_le.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32_768.0;
            out.push(s.clamp(-1.0, 1.0));
        }
    } else {
        for chunk in pcm16_le.chunks_exact(4) {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32_768.0;
            let r = i16::from_le_bytes([chunk[2], chunk[3]]) as f32 / 32_768.0;
            out.push(((l + r) * 0.5).clamp(-1.0, 1.0));
        }
    }
    Ok(out)
}

/// Bounded, non-blocking uplink mixer for short plugin soundboard clips (`voice.playClip`).
///
/// Mixed strictly **after** mic DSP / DeepFilterNet3 / RNNoise / VAD noise gate so
/// injected clips are never filtered out as noise and never falsely trigger mic
/// speaking metrics. Uses `try_lock` on the audio path so the real-time worker/callback
/// never blocks.
pub struct AudioClipMixer {
    enabled: AtomicBool,
    gain_bits: AtomicU32,
    capacity: usize,
    queue: Mutex<VecDeque<f32>>,
}

impl Default for AudioClipMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioClipMixer {
    pub fn new() -> Self {
        Self::with_capacity(MAX_PLUGIN_CLIP_SAMPLES)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            enabled: AtomicBool::new(false),
            gain_bits: AtomicU32::new(DEFAULT_PLUGIN_AUDIO_GAIN.to_bits()),
            capacity: cap,
            queue: Mutex::new(VecDeque::with_capacity(cap.min(MAX_PLUGIN_CLIP_SAMPLES))),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.clear();
        }
    }

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_gain(&self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            DEFAULT_PLUGIN_AUDIO_GAIN
        };
        self.gain_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub fn clear(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
    }

    pub fn queued_samples(&self) -> usize {
        self.queue.lock().map(|q| q.len()).unwrap_or(0)
    }

    /// Enqueues mono 48 kHz `f32` samples scaled by `clip_gain` (`0.0..=1.0`).
    /// Drops oldest samples if adding exceeds `self.capacity`.
    /// Returns number of enqueued samples (`0` if disabled or empty).
    pub fn enqueue_mono_f32(&self, samples: &[f32], clip_gain: f32) -> usize {
        if !self.is_enabled() || samples.is_empty() {
            return 0;
        }
        let g = if clip_gain.is_finite() {
            clip_gain.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let Ok(mut q) = self.queue.lock() else {
            return 0;
        };
        let start = samples.len().saturating_sub(self.capacity);
        let slice = &samples[start..];
        let overflow = (q.len() + slice.len()).saturating_sub(self.capacity);
        for _ in 0..overflow {
            q.pop_front();
        }
        for &s in slice {
            let scaled = if s.is_finite() {
                (s * g).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            q.push_back(scaled);
        }
        slice.len()
    }

    /// Validates, decodes `PCM16LE` (mono or interleaved stereo), and queues it.
    /// Returns `Ok(true)` if queued, `Ok(false)` if disabled-by-default opt-in is off,
    /// or `Err` on invalid PCM format/bounds.
    pub fn enqueue_pcm16_le(
        &self,
        pcm16_le: &[u8],
        channels: u8,
        clip_gain: f32,
    ) -> Result<bool, String> {
        let mono = decode_pcm16_le_to_mono(pcm16_le, channels)?;
        if !self.is_enabled() {
            return Ok(false);
        }
        self.enqueue_mono_f32(&mono, clip_gain);
        Ok(true)
    }

    /// Non-blocking mix of queued plugin clip samples into a post-DSP/VAD uplink frame.
    /// Hard-clamps every output sample to `[-1.0, 1.0]`.
    /// Returns `true` if at least one clip sample was mixed into `frame`.
    pub fn mix_into_frame(&self, frame: &mut [f32]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let Ok(mut q) = self.queue.try_lock() else {
            return false;
        };
        if q.is_empty() {
            return false;
        }
        let master_gain = self.gain();
        let mut mixed = false;
        for dst in frame.iter_mut() {
            if let Some(src) = q.pop_front() {
                mixed = true;
                *dst = (*dst + src * master_gain).clamp(-1.0, 1.0);
            } else {
                break;
            }
        }
        mixed
    }
}

/// Mixes injected plugin audio into an uplink frame strictly AFTER mic DSP/VAD/mute.
/// When `mic_muted` is `true`, mic samples are zeroed before mixing so muted mics
/// never leak while soundboard clips still pass through cleanly.
/// Returns `(should_send, clip_mixed)`.
pub fn apply_post_dsp_clip_mix(
    frame: &mut [f32; FRAME_SAMPLES],
    mic_muted: bool,
    clip_mixer: &AudioClipMixer,
) -> (bool, bool) {
    if mic_muted {
        frame.fill(0.0);
    }
    let clip_mixed = clip_mixer.mix_into_frame(frame);
    (!mic_muted || clip_mixed, clip_mixed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCue {
    Join,
    Leave,
    Mute,
    Unmute,
    Deafen,
}

/// Synthesizes a short, soft PCM cue chime at `out_rate` Hz (mono `f32`, bounded within `[-1, 1]`).
pub fn synthesize_cue_pcm(cue: AudioCue, out_rate: u32) -> Vec<f32> {
    let rate = out_rate.max(8000) as f32;
    let segments: &[(f32, f32)] = match cue {
        AudioCue::Join => &[(523.25, 0.065), (783.99, 0.090)],   // C5 -> G5
        AudioCue::Leave => &[(783.99, 0.060), (523.25, 0.095)],  // G5 -> C5
        AudioCue::Mute => &[(420.0, 0.045), (300.0, 0.060)],     // short down tick
        AudioCue::Unmute => &[(380.0, 0.045), (560.0, 0.060)],   // short up tick
        AudioCue::Deafen => &[(320.0, 0.055), (240.0, 0.075)],   // muted double low tone
    };
    let mut out = Vec::new();
    let amp = 0.16f32;
    for &(freq, dur_s) in segments {
        let len = (rate * dur_s).round() as usize;
        let fade = (len / 5).max(1);
        for i in 0..len {
            let t = i as f32 / rate;
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i + fade >= len {
                (len - i) as f32 / fade as f32
            } else {
                1.0
            };
            let s = (2.0 * std::f32::consts::PI * freq * t).sin() * amp * env;
            out.push(s.clamp(-1.0, 1.0));
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAudioDeviceInfo {
    pub id: String,
    pub label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAudioDevices {
    pub inputs: Vec<NativeAudioDeviceInfo>,
    pub outputs: Vec<NativeAudioDeviceInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAudioConfig {
    #[serde(default = "default_mode")]
    pub noise_mode: NoiseMode,
    #[serde(default = "default_hpf")]
    pub high_pass_hz: f32,
    #[serde(default)]
    pub gate_enabled: bool,
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    #[serde(default = "default_hangover_ms")]
    pub hangover_ms: u32,
    #[serde(default)]
    pub music_bypass: bool,
    #[serde(default = "default_true")]
    pub loopback: bool,
    #[serde(default)]
    pub input_device_id: String,
    #[serde(default)]
    pub output_device_id: String,
}

fn default_mode() -> NoiseMode {
    NoiseMode::DeepFilterNet
}
fn default_hpf() -> f32 {
    80.0
}
fn default_vad_threshold() -> f32 {
    0.35
}
fn default_hangover_ms() -> u32 {
    250
}
fn default_true() -> bool {
    true
}

impl Default for NativeAudioConfig {
    fn default() -> Self {
        Self {
            noise_mode: NoiseMode::DeepFilterNet,
            high_pass_hz: 80.0,
            gate_enabled: false,
            vad_threshold: 0.35,
            hangover_ms: 250,
            music_bypass: false,
            loopback: true,
            input_device_id: String::new(),
            output_device_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAudioMetrics {
    pub active: bool,
    pub noise_mode: NoiseMode,
    pub rms_level: f32,
    pub vad_prob: f32,
    pub gate_open: bool,
    pub sample_rate_hz: u32,
    pub input_device: String,
    pub output_device: String,
    pub last_error: Option<String>,
}

/// C¹-smooth soft limiter that stays strictly linear up to `KNEE = 0.85` and smoothly
/// approaches `±1.0` via `tanh` above it — eliminating the hard `0.95 -> 0.74` discontinuity
/// cliff that causes harsh crackling and tearing on loud speech or multi-peer mixing.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.85;
    const HEADROOM: f32 = 0.15;
    let abs_x = x.abs();
    if abs_x <= KNEE {
        x
    } else {
        x.signum() * (KNEE + HEADROOM * ((abs_x - KNEE) / HEADROOM).tanh())
    }
}

/// Gentle peak-protective limiter for uplink microphone audio.
/// Only attenuates loud peaks above `ceiling`; never boosts quiet background noise.
#[derive(Debug, Clone)]
pub struct PeakLimiter {
    env: f32,
    ceiling: f32,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for PeakLimiter {
    fn default() -> Self {
        Self::new(0.88, SAMPLE_RATE_HZ)
    }
}

impl PeakLimiter {
    pub fn new(ceiling: f32, sample_rate_hz: f32) -> Self {
        let sr = sample_rate_hz.max(8_000.0);
        Self {
            env: 0.0,
            ceiling: ceiling.clamp(0.1, 0.99),
            attack_coeff: (-1.0 / (0.001 * sr)).exp(),
            release_coeff: (-1.0 / (0.080 * sr)).exp(),
        }
    }

    pub fn process_frame(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            let x = if s.is_finite() { *s } else { 0.0 };
            let abs_x = x.abs();
            if abs_x > self.env {
                self.env = self.attack_coeff * self.env + (1.0 - self.attack_coeff) * abs_x;
            } else {
                self.env = self.release_coeff * self.env + (1.0 - self.release_coeff) * abs_x;
            }
            let gain = if self.env > self.ceiling {
                self.ceiling / self.env
            } else {
                1.0
            };
            *s = soft_limit(x * gain);
        }
    }
}

/// Stateful phase-continuous Catmull-Rom cubic resampler.
/// Preserves the trailing 4 input samples and fractional phase across arbitrary chunk
/// boundaries so non-48 kHz devices (44.1 kHz / 16 kHz Bluetooth headsets, USB mics)
/// never suffer periodic click/zipper artifacts at callback edges.
#[derive(Debug, Clone)]
pub struct StreamingResampler {
    from_hz: u32,
    to_hz: u32,
    phase: f64,
    prev: [f32; 4],
    initialized: bool,
}

impl StreamingResampler {
    pub fn new(from_hz: u32, to_hz: u32) -> Self {
        Self {
            from_hz,
            to_hz,
            phase: 4.0,
            prev: [0.0; 4],
            initialized: false,
        }
    }

    pub fn set_rates(&mut self, from_hz: u32, to_hz: u32) {
        if self.from_hz != from_hz || self.to_hz != to_hz {
            self.from_hz = from_hz;
            self.to_hz = to_hz;
            self.phase = 4.0;
            self.prev = [0.0; 4];
            self.initialized = false;
        }
    }

    pub fn reset(&mut self) {
        self.phase = 4.0;
        self.prev = [0.0; 4];
        self.initialized = false;
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.from_hz == self.to_hz || self.from_hz == 0 || self.to_hz == 0 {
            return input
                .iter()
                .map(|&s| if s.is_finite() { s } else { 0.0 })
                .collect();
        }

        if !self.initialized {
            let first = if input[0].is_finite() { input[0] } else { 0.0 };
            self.prev = [first; 4];
            self.phase = 4.0;
            self.initialized = true;
        }

        let mut buf = Vec::with_capacity(4 + input.len());
        buf.extend_from_slice(&self.prev);
        for &s in input {
            buf.push(if s.is_finite() { s } else { 0.0 });
        }

        let step = self.from_hz as f64 / self.to_hz as f64;
        let est_out = ((input.len() as f64) / step).ceil() as usize + 2;
        let mut out = Vec::with_capacity(est_out);

        while self.phase >= 1.0 {
            let idx = self.phase.floor() as usize;
            if idx + 2 >= buf.len() {
                break;
            }
            let t = (self.phase - idx as f64) as f32;
            let p0 = buf[idx - 1];
            let p1 = buf[idx];
            let p2 = buf[idx + 1];
            let p3 = buf[idx + 2];
            let t2 = t * t;
            let t3 = t2 * t;
            let val = 0.5
                * ((2.0 * p1)
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            out.push(soft_limit(val));
            self.phase += step;
        }

        self.phase -= input.len() as f64;
        let start = buf.len() - 4;
        self.prev.copy_from_slice(&buf[start..]);
        out
    }
}

struct PeerStreamState {
    queue: VecDeque<f32>,
    resampler: StreamingResampler,
    primed: bool,
    last_sample: f32,
}

impl PeerStreamState {
    fn new(out_rate: u32, capacity: usize) -> Self {
        Self {
            queue: VecDeque::with_capacity(capacity),
            resampler: StreamingResampler::new(SAMPLE_RATE_HZ as u32, out_rate),
            primed: false,
            last_sample: 0.0,
        }
    }
}

/// Multi-peer playback mixer holding per-user jitter queues (at output device rate),
/// phase-continuous resamplers, prebuffering, smooth underrun fade, and local gains (0.0..=2.0).
pub struct PeerMixer {
    out_rate: u32,
    prebuffer_ms: u32,
    peers: HashMap<String, PeerStreamState>,
    gains: HashMap<String, f32>,
}

impl PeerMixer {
    pub fn new(out_rate: u32) -> Self {
        Self {
            out_rate: out_rate.max(8000),
            prebuffer_ms: 60,
            peers: HashMap::new(),
            gains: HashMap::new(),
        }
    }

    pub fn set_output_rate(&mut self, out_rate: u32) {
        self.out_rate = out_rate.max(8000);
        for peer in self.peers.values_mut() {
            peer.resampler.set_rates(SAMPLE_RATE_HZ as u32, self.out_rate);
        }
    }

    pub fn set_prebuffer_ms(&mut self, ms: u32) {
        self.prebuffer_ms = ms.min(200);
    }

    pub fn set_gain(&mut self, user_id: String, gain: f32) {
        self.gains.insert(user_id, gain.clamp(0.0, 2.0));
    }

    pub fn remove_peer(&mut self, user_id: &str) {
        self.peers.remove(user_id);
    }

    /// Pushes decoded 48kHz mono PCM samples from a remote track into this peer's playback queue.
    pub fn push_peer_pcm_48k(&mut self, user_id: &str, pcm_48k: &[f32]) {
        if pcm_48k.is_empty() {
            return;
        }
        let max_samples = (self.out_rate as usize * 240) / 1000;
        let target_trim = (self.out_rate as usize * 100) / 1000;
        let prebuffer_samples = (self.out_rate as usize * self.prebuffer_ms as usize) / 1000;
        let out_rate = self.out_rate;

        let peer = self
            .peers
            .entry(user_id.to_string())
            .or_insert_with(|| PeerStreamState::new(out_rate, max_samples));

        let sanitized: Vec<f32> = pcm_48k
            .iter()
            .map(|&s| if s.is_finite() { s } else { 0.0 })
            .collect();
        let resampled = peer.resampler.process(&sanitized);
        if resampled.is_empty() {
            return;
        }

        peer.queue.extend(resampled);
        if peer.queue.len() > max_samples {
            let drop_count = peer.queue.len().saturating_sub(target_trim);
            for _ in 0..drop_count {
                peer.queue.pop_front();
            }
            let fade_len = 48.min(peer.queue.len());
            for i in 0..fade_len {
                if let Some(s) = peer.queue.get_mut(i) {
                    *s *= (i + 1) as f32 / fade_len as f32;
                }
            }
        }

        if !peer.primed && peer.queue.len() >= prebuffer_samples.max(1) {
            peer.primed = true;
            if peer.last_sample.abs() < 1e-4 && self.prebuffer_ms > 0 {
                let fade_len = ((out_rate as usize * 3) / 1000).max(1).min(peer.queue.len());
                for i in 0..fade_len {
                    if let Some(s) = peer.queue.get_mut(i) {
                        *s *= (i + 1) as f32 / fade_len as f32;
                    }
                }
            }
        }
    }

    /// Pops one mixed sample across all active remote peers with smooth C¹ soft limiting.
    pub fn next_mixed_sample(&mut self) -> f32 {
        let mut sum = 0.0f32;
        for (uid, peer) in self.peers.iter_mut() {
            let g = *self.gains.get(uid).unwrap_or(&1.0);
            if peer.primed {
                if let Some(s) = peer.queue.pop_front() {
                    peer.last_sample = s;
                    sum += s * g;
                } else {
                    // Temporary underrun: decay smoothly instead of snapping straight to 0.0.
                    peer.last_sample *= 0.96;
                    sum += peer.last_sample * g;
                    if peer.last_sample.abs() < 1e-4 {
                        peer.last_sample = 0.0;
                        peer.primed = false;
                    }
                }
            } else if peer.last_sample.abs() >= 1e-4 {
                peer.last_sample *= 0.96;
                sum += peer.last_sample * g;
            }
        }
        soft_limit(sum)
    }

    pub fn clear_queues(&mut self) {
        self.peers.clear();
    }
}

struct SharedMetrics {
    rms_bits: AtomicU32,
    vad_bits: AtomicU32,
    gate_open: AtomicBool,
    active: AtomicBool,
    loopback: AtomicBool,
    muted: AtomicBool,
    deafened: AtomicBool,
    input_gain_pct: AtomicU32,
    output_volume_pct: AtomicU32,
}

impl SharedMetrics {
    fn new(loopback: bool) -> Self {
        Self {
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            vad_bits: AtomicU32::new(0.0f32.to_bits()),
            gate_open: AtomicBool::new(false),
            active: AtomicBool::new(false),
            loopback: AtomicBool::new(loopback),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            input_gain_pct: AtomicU32::new(100),
            output_volume_pct: AtomicU32::new(100),
        }
    }
}

struct ActiveSession {
    stop_flag: Arc<AtomicBool>,
    pending_cfg: Arc<Mutex<Option<NativeAudioConfig>>>,
    metrics: Arc<SharedMetrics>,
    in_queue_notify: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
    mode: Arc<Mutex<NoiseMode>>,
    mixer: Arc<Mutex<PeerMixer>>,
    cue_queue: Arc<Mutex<VecDeque<f32>>>,
    out_rate: Arc<AtomicU32>,
    input_name: String,
    output_name: String,
    last_error: Arc<Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl ActiveSession {
    fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.in_queue_notify.1.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.metrics.active.store(false, Ordering::SeqCst);
    }
}

pub struct NativeAudioEngine {
    session: Option<ActiveSession>,
    last_config: NativeAudioConfig,
    saved_gains: HashMap<String, f32>,
    clip_mixer: Arc<AudioClipMixer>,
    muted: bool,
    deafened: bool,
    cues_enabled: bool,
    input_gain_pct: u32,
    output_volume_pct: u32,
}

impl Default for NativeAudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeAudioEngine {
    pub fn new() -> Self {
        Self {
            session: None,
            last_config: NativeAudioConfig::default(),
            saved_gains: HashMap::new(),
            clip_mixer: Arc::new(AudioClipMixer::new()),
            muted: false,
            deafened: false,
            cues_enabled: true,
            input_gain_pct: 100,
            output_volume_pct: 100,
        }
    }

    pub fn clip_mixer(&self) -> Arc<AudioClipMixer> {
        Arc::clone(&self.clip_mixer)
    }

    pub fn set_plugin_audio_inject_enabled(&mut self, enabled: bool) {
        self.clip_mixer.set_enabled(enabled);
    }

    pub fn set_plugin_audio_gain(&mut self, gain: f32) {
        self.clip_mixer.set_gain(gain);
    }

    pub fn clear_plugin_audio(&self) {
        self.clip_mixer.clear();
    }

    pub fn list_devices() -> NativeAudioDevices {
        let host = cpal::default_host();
        let default_in = host
            .default_input_device()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());
        let default_out = host
            .default_output_device()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());

        let mut inputs = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for d in devs {
                if let Ok(id) = d.id() {
                    let id_str = id.to_string();
                    let label = d
                        .description()
                        .map(|desc| desc.name().to_string())
                        .unwrap_or_else(|_| id_str.clone());
                    inputs.push(NativeAudioDeviceInfo {
                        is_default: default_in.as_deref() == Some(id_str.as_str()),
                        id: id_str,
                        label,
                    });
                }
            }
        }

        let mut outputs = Vec::new();
        if let Ok(devs) = host.output_devices() {
            for d in devs {
                if let Ok(id) = d.id() {
                    let id_str = id.to_string();
                    let label = d
                        .description()
                        .map(|desc| desc.name().to_string())
                        .unwrap_or_else(|_| id_str.clone());
                    outputs.push(NativeAudioDeviceInfo {
                        is_default: default_out.as_deref() == Some(id_str.as_str()),
                        id: id_str,
                        label,
                    });
                }
            }
        }

        NativeAudioDevices { inputs, outputs }
    }

    pub fn start(&mut self, cfg: NativeAudioConfig) -> Result<NativeAudioMetrics, String> {
        let (metrics, _, _) = self.start_internal(cfg, false)?;
        Ok(metrics)
    }

    /// Starts native audio capture & playback in live call mode, returning the outbound
    /// denoised 48kHz 10ms frame stream and the shared multi-peer playback mixer.
    pub fn start_call(
        &mut self,
        cfg: NativeAudioConfig,
    ) -> Result<
        (
            NativeAudioMetrics,
            mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>,
            Arc<Mutex<PeerMixer>>,
        ),
        String,
    > {
        let (metrics, rx_opt, mixer) = self.start_internal(cfg, true)?;
        let rx = rx_opt.ok_or_else(|| "missing outbound audio channel".to_string())?;
        Ok((metrics, rx, mixer))
    }

    fn start_internal(
        &mut self,
        cfg: NativeAudioConfig,
        with_outbound: bool,
    ) -> Result<
        (
            NativeAudioMetrics,
            Option<mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>>,
            Arc<Mutex<PeerMixer>>,
        ),
        String,
    > {
        self.stop();
        self.last_config = cfg.clone();

        let host = cpal::default_host();
        let in_dev = find_device(&host, &cfg.input_device_id, true)
            .ok_or_else(|| "未找到可用的麦克风输入设备".to_string())?;
        let out_dev = find_device(&host, &cfg.output_device_id, false)
            .ok_or_else(|| "未找到可用的扬声器输出设备".to_string())?;

        let input_name = in_dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default Input".to_string());
        let output_name = out_dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default Output".to_string());

        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_cfg = Arc::new(Mutex::new(None));
        let metrics = Arc::new(SharedMetrics::new(cfg.loopback));
        metrics.muted.store(self.muted, Ordering::Relaxed);
        metrics.deafened.store(self.deafened, Ordering::Relaxed);
        metrics
            .input_gain_pct
            .store(self.input_gain_pct, Ordering::Relaxed);
        metrics
            .output_volume_pct
            .store(self.output_volume_pct, Ordering::Relaxed);

        let in_queue_notify =
            Arc::new((Mutex::new(VecDeque::<f32>::with_capacity(9600)), Condvar::new()));
        let mode = Arc::new(Mutex::new(cfg.noise_mode));
        let last_error = Arc::new(Mutex::new(None));

        let mut mixer_inner = PeerMixer::new(SAMPLE_RATE_HZ as u32);
        for (uid, g) in &self.saved_gains {
            mixer_inner.set_gain(uid.clone(), *g);
        }
        let mixer = Arc::new(Mutex::new(mixer_inner));
        let cue_queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(16384)));
        let out_rate = Arc::new(AtomicU32::new(SAMPLE_RATE_HZ as u32));

        let (tx, rx) = if with_outbound {
            let (t, r) = mpsc::unbounded_channel();
            (Some(t), Some(r))
        } else {
            (None, None)
        };

        let worker = spawn_audio_worker(
            in_dev,
            out_dev,
            cfg.clone(),
            Arc::clone(&stop_flag),
            Arc::clone(&pending_cfg),
            Arc::clone(&metrics),
            Arc::clone(&in_queue_notify),
            Arc::clone(&mode),
            Arc::clone(&mixer),
            Arc::clone(&self.clip_mixer),
            Arc::clone(&cue_queue),
            Arc::clone(&out_rate),
            tx,
            Arc::clone(&last_error),
        );

        self.session = Some(ActiveSession {
            stop_flag,
            pending_cfg,
            metrics,
            in_queue_notify,
            mode,
            mixer: Arc::clone(&mixer),
            cue_queue,
            out_rate,
            input_name,
            output_name,
            last_error,
            worker: Some(worker),
        });

        Ok((self.metrics(), rx, mixer))
    }

    pub fn update_config(&mut self, cfg: NativeAudioConfig) -> NativeAudioMetrics {
        self.last_config = cfg.clone();
        if let Some(sess) = self.session.as_ref() {
            sess.metrics.loopback.store(cfg.loopback, Ordering::Relaxed);
            if let Ok(mut guard) = sess.pending_cfg.lock() {
                *guard = Some(cfg);
            }
            sess.in_queue_notify.1.notify_all();
        }
        self.metrics()
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(sess) = self.session.as_ref() {
            sess.metrics.muted.store(muted, Ordering::Relaxed);
        }
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        if let Some(sess) = self.session.as_ref() {
            sess.metrics.deafened.store(deafened, Ordering::Relaxed);
        }
    }

    pub fn set_cues_enabled(&mut self, enabled: bool) {
        self.cues_enabled = enabled;
    }

    pub fn play_cue(&self, cue: AudioCue) {
        if !self.cues_enabled {
            return;
        }
        if let Some(sess) = self.session.as_ref() {
            let rate = sess.out_rate.load(Ordering::Relaxed);
            let samples = synthesize_cue_pcm(cue, rate);
            if let Ok(mut q) = sess.cue_queue.lock() {
                let max_len = (rate as usize) / 2;
                while q.len() + samples.len() > max_len {
                    q.pop_front();
                }
                q.extend(samples);
            }
        }
    }

    pub fn set_input_gain(&mut self, pct: u32) {
        let clamped = pct.min(150);
        self.input_gain_pct = clamped;
        if let Some(sess) = self.session.as_ref() {
            sess.metrics
                .input_gain_pct
                .store(clamped, Ordering::Relaxed);
        }
    }

    pub fn set_output_volume(&mut self, pct: u32) {
        let clamped = pct.min(100);
        self.output_volume_pct = clamped;
        if let Some(sess) = self.session.as_ref() {
            sess.metrics
                .output_volume_pct
                .store(clamped, Ordering::Relaxed);
        }
    }

    pub fn set_peer_gain(&mut self, user_id: String, gain: f32) {
        let clamped = gain.clamp(0.0, 2.0);
        self.saved_gains.insert(user_id.clone(), clamped);
        if let Some(sess) = self.session.as_ref() {
            if let Ok(mut m) = sess.mixer.lock() {
                m.set_gain(user_id, clamped);
            }
        }
    }

    pub fn remove_peer(&mut self, user_id: &str) {
        if let Some(sess) = self.session.as_ref() {
            if let Ok(mut m) = sess.mixer.lock() {
                m.remove_peer(user_id);
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(sess) = self.session.take() {
            sess.stop();
        }
    }

    pub fn metrics(&self) -> NativeAudioMetrics {
        if let Some(sess) = self.session.as_ref() {
            let mode = sess
                .mode
                .lock()
                .map(|m| *m)
                .unwrap_or(self.last_config.noise_mode);
            let err = sess.last_error.lock().ok().and_then(|e| e.clone());
            NativeAudioMetrics {
                active: sess.metrics.active.load(Ordering::Relaxed),
                noise_mode: mode,
                rms_level: f32::from_bits(sess.metrics.rms_bits.load(Ordering::Relaxed)),
                vad_prob: f32::from_bits(sess.metrics.vad_bits.load(Ordering::Relaxed)),
                gate_open: sess.metrics.gate_open.load(Ordering::Relaxed),
                sample_rate_hz: SAMPLE_RATE_HZ as u32,
                input_device: sess.input_name.clone(),
                output_device: sess.output_name.clone(),
                last_error: err,
            }
        } else {
            NativeAudioMetrics {
                active: false,
                noise_mode: self.last_config.noise_mode,
                rms_level: 0.0,
                vad_prob: 0.0,
                gate_open: false,
                sample_rate_hz: SAMPLE_RATE_HZ as u32,
                input_device: String::new(),
                output_device: String::new(),
                last_error: None,
            }
        }
    }
}

impl Drop for NativeAudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn find_device(host: &cpal::Host, id_str: &str, is_input: bool) -> Option<Device> {
    if !id_str.is_empty() {
        if let Ok(id) = id_str.parse() {
            if let Some(dev) = host.device_by_id(&id) {
                return Some(dev);
            }
        }
    }
    if is_input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
}

fn to_dsp_config(cfg: &NativeAudioConfig) -> DspConfig {
    DspConfig {
        noise_mode: cfg.noise_mode,
        high_pass_hz: cfg.high_pass_hz,
        gate_enabled: cfg.gate_enabled,
        vad_threshold: cfg.vad_threshold,
        hangover_ms: cfg.hangover_ms,
        music_bypass: cfg.music_bypass,
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_worker(
    in_dev: Device,
    out_dev: Device,
    initial_cfg: NativeAudioConfig,
    stop_flag: Arc<AtomicBool>,
    pending_cfg: Arc<Mutex<Option<NativeAudioConfig>>>,
    metrics: Arc<SharedMetrics>,
    in_queue_notify: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
    mode_state: Arc<Mutex<NoiseMode>>,
    mixer: Arc<Mutex<PeerMixer>>,
    clip_mixer: Arc<AudioClipMixer>,
    cue_queue: Arc<Mutex<VecDeque<f32>>>,
    out_rate_slot: Arc<AtomicU32>,
    outbound_tx: Option<mpsc::UnboundedSender<[f32; FRAME_SAMPLES]>>,
    last_error: Arc<Mutex<Option<String>>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let in_sup = match in_dev.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                *last_error.lock().unwrap() = Some(format!("读取麦克风配置失败: {e}"));
                return;
            }
        };
        let out_sup = match out_dev.default_output_config() {
            Ok(c) => c,
            Err(e) => {
                *last_error.lock().unwrap() = Some(format!("读取扬声器配置失败: {e}"));
                return;
            }
        };

        let in_fmt = in_sup.sample_format();
        let out_fmt = out_sup.sample_format();
        let in_cfg: StreamConfig = in_sup.into();
        let out_cfg: StreamConfig = out_sup.into();
        let in_rate = in_cfg.sample_rate;
        let out_rate = out_cfg.sample_rate;
        let in_ch = in_cfg.channels as usize;
        let out_ch = out_cfg.channels as usize;

        out_rate_slot.store(out_rate, Ordering::Relaxed);
        if let Ok(mut m) = mixer.lock() {
            m.set_output_rate(out_rate);
        }

        let loopback_queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(19200)));

        let in_stream = build_input_stream(
            &in_dev,
            &in_cfg,
            in_fmt,
            in_ch,
            in_rate,
            Arc::clone(&in_queue_notify),
        );
        let out_stream = build_output_stream(
            &out_dev,
            &out_cfg,
            out_fmt,
            out_ch,
            Arc::clone(&loopback_queue),
            Arc::clone(&mixer),
            Arc::clone(&cue_queue),
            Arc::clone(&metrics),
        );

        let (in_stream, out_stream) = match (in_stream, out_stream) {
            (Ok(i), Ok(o)) => (i, o),
            (Err(e), _) | (_, Err(e)) => {
                *last_error.lock().unwrap() = Some(format!("打开系统音频流失败: {e}"));
                return;
            }
        };

        if let Err(e) = in_stream.play() {
            *last_error.lock().unwrap() = Some(format!("启动麦克风采集失败: {e}"));
            return;
        }
        if let Err(e) = out_stream.play() {
            *last_error.lock().unwrap() = Some(format!("启动扬声器播放失败: {e}"));
            return;
        }

        let mut cur_cfg = initial_cfg;
        let mut chain = DspChain::new(to_dsp_config(&cur_cfg), create_suppressor(cur_cfg.noise_mode));
        let mut uplink_limiter = PeakLimiter::default();
        let mut loopback_resampler = StreamingResampler::new(SAMPLE_RATE_HZ as u32, out_rate);
        metrics.active.store(true, Ordering::SeqCst);

        let mut frame = [0.0f32; FRAME_SAMPLES];
        while !stop_flag.load(Ordering::Relaxed) {
            if let Some(next) = pending_cfg.lock().ok().and_then(|mut g| g.take()) {
                cur_cfg = next;
                if let Ok(mut m) = mode_state.lock() {
                    *m = cur_cfg.noise_mode;
                }
                chain = DspChain::new(to_dsp_config(&cur_cfg), create_suppressor(cur_cfg.noise_mode));
            }

            let got_frame = {
                let (lock, cvar) = &*in_queue_notify;
                let mut q = lock.lock().unwrap();
                while q.len() < FRAME_SAMPLES && !stop_flag.load(Ordering::Relaxed) {
                    let (next_q, _) = cvar
                        .wait_timeout(q, std::time::Duration::from_millis(25))
                        .unwrap();
                    q = next_q;
                }
                if q.len() >= FRAME_SAMPLES {
                    for s in frame.iter_mut() {
                        *s = q.pop_front().unwrap_or(0.0);
                    }
                    true
                } else {
                    false
                }
            };

            if !got_frame {
                continue;
            }

            let is_muted = metrics.muted.load(Ordering::Relaxed);
            if is_muted && !metrics.loopback.load(Ordering::Relaxed) {
                metrics.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                metrics.vad_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                metrics.gate_open.store(false, Ordering::Relaxed);
                if let Some(tx) = &outbound_tx {
                    let (should_send, _) = apply_post_dsp_clip_mix(&mut frame, true, &clip_mixer);
                    if should_send {
                        let _ = tx.send(frame);
                    }
                }
                continue;
            }

            let in_gain = metrics.input_gain_pct.load(Ordering::Relaxed) as f32 / 100.0;
            if (in_gain - 1.0).abs() > 0.001 {
                for s in frame.iter_mut() {
                    *s = soft_limit(*s * in_gain);
                }
            }

            let (vad, open) = chain.process_frame(&mut frame);
            uplink_limiter.process_frame(&mut frame);
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
            let norm_rms = (rms * 3.5).clamp(0.0, 1.0);
            metrics.rms_bits.store(norm_rms.to_bits(), Ordering::Relaxed);
            metrics.vad_bits.store(vad.to_bits(), Ordering::Relaxed);
            metrics.gate_open.store(open, Ordering::Relaxed);

            if metrics.loopback.load(Ordering::Relaxed) {
                let resampled = loopback_resampler.process(&frame);
                if let Ok(mut oq) = loopback_queue.lock() {
                    let max_samples = (out_rate as usize * 160) / 1000;
                    while oq.len() + resampled.len() > max_samples {
                        oq.pop_front();
                    }
                    oq.extend(resampled);
                }
            }

            if let Some(tx) = &outbound_tx {
                let (should_send, _) = apply_post_dsp_clip_mix(&mut frame, is_muted, &clip_mixer);
                if should_send {
                    let _ = tx.send(frame);
                }
            }
        }

        drop(in_stream);
        drop(out_stream);
        if let Ok(mut m) = mixer.lock() {
            m.clear_queues();
        }
        metrics.active.store(false, Ordering::SeqCst);
        metrics.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        metrics.vad_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        metrics.gate_open.store(false, Ordering::Relaxed);
    })
}

fn build_input_stream(
    dev: &Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    channels: usize,
    in_rate: u32,
    queue_notify: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
) -> Result<cpal::Stream, cpal::Error> {
    match fmt {
        SampleFormat::F32 => build_in_typed::<f32>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::F64 => build_in_typed::<f64>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::I8 => build_in_typed::<i8>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::I16 => build_in_typed::<i16>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::I24 => build_in_typed::<cpal::I24>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::I32 => build_in_typed::<i32>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::U8 => build_in_typed::<u8>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::U16 => build_in_typed::<u16>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::U24 => build_in_typed::<cpal::U24>(dev, cfg, channels, in_rate, queue_notify),
        _ => build_in_typed::<f32>(dev, cfg, channels, in_rate, queue_notify),
    }
}

fn build_in_typed<T>(
    dev: &Device,
    cfg: &StreamConfig,
    channels: usize,
    in_rate: u32,
    queue_notify: Arc<(Mutex<VecDeque<f32>>, Condvar)>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + Sample,
    f32: FromSample<T>,
{
    let ch = channels.max(1);
    let mut resampler = StreamingResampler::new(in_rate, SAMPLE_RATE_HZ as u32);
    dev.build_input_stream(
        cfg.clone(),
        move |data: &[T], _| {
            let mut mono = Vec::with_capacity(data.len() / ch + 1);
            for frame in data.chunks(ch) {
                let mut sum = 0.0f32;
                for s in frame {
                    let v = f32::from_sample(*s);
                    sum += if v.is_finite() { v } else { 0.0 };
                }
                mono.push(sum / frame.len() as f32);
            }
            let at_48k = resampler.process(&mono);
            let (lock, cvar) = &*queue_notify;
            if let Ok(mut q) = lock.lock() {
                while q.len() + at_48k.len() > 9600 {
                    q.pop_front();
                }
                q.extend(at_48k);
                if q.len() >= FRAME_SAMPLES {
                    cvar.notify_one();
                }
            }
        },
        |_err| {},
        None,
    )
}

fn build_output_stream(
    dev: &Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    channels: usize,
    loopback_queue: Arc<Mutex<VecDeque<f32>>>,
    mixer: Arc<Mutex<PeerMixer>>,
    cue_queue: Arc<Mutex<VecDeque<f32>>>,
    metrics: Arc<SharedMetrics>,
) -> Result<cpal::Stream, cpal::Error> {
    macro_rules! build_out {
        ($t:ty) => {
            build_out_typed::<$t>(
                dev,
                cfg,
                channels,
                loopback_queue,
                mixer,
                cue_queue,
                metrics,
            )
        };
    }
    match fmt {
        SampleFormat::F32 => build_out!(f32),
        SampleFormat::F64 => build_out!(f64),
        SampleFormat::I8 => build_out!(i8),
        SampleFormat::I16 => build_out!(i16),
        SampleFormat::I24 => build_out!(cpal::I24),
        SampleFormat::I32 => build_out!(i32),
        SampleFormat::U8 => build_out!(u8),
        SampleFormat::U16 => build_out!(u16),
        SampleFormat::U24 => build_out!(cpal::U24),
        _ => build_out!(f32),
    }
}

fn build_out_typed<T>(
    dev: &Device,
    cfg: &StreamConfig,
    channels: usize,
    loopback_queue: Arc<Mutex<VecDeque<f32>>>,
    mixer: Arc<Mutex<PeerMixer>>,
    cue_queue: Arc<Mutex<VecDeque<f32>>>,
    metrics: Arc<SharedMetrics>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + Sample + FromSample<f32>,
{
    let ch = channels.max(1);
    let mut last_mixed = 0.0f32;
    dev.build_output_stream(
        cfg.clone(),
        move |data: &mut [T], _| {
            let deafened = metrics.deafened.load(Ordering::Relaxed);
            let loopback = metrics.loopback.load(Ordering::Relaxed);
            let out_vol = metrics.output_volume_pct.load(Ordering::Relaxed) as f32 / 100.0;
            let mut lb_q = loopback_queue.try_lock().ok();
            let mut mx = mixer.try_lock().ok();
            let mut cq = cue_queue.try_lock().ok();
            for frame in data.chunks_mut(ch) {
                let mut sample = 0.0f32;
                if loopback {
                    if let Some(q) = lb_q.as_deref_mut() {
                        sample += q.pop_front().unwrap_or(0.0) * 0.85;
                    }
                }
                if !deafened {
                    if let Some(m) = mx.as_deref_mut() {
                        last_mixed = m.next_mixed_sample();
                    } else {
                        last_mixed *= 0.96;
                    }
                    sample += last_mixed * out_vol;
                } else {
                    last_mixed = 0.0;
                }
                if let Some(q) = cq.as_deref_mut() {
                    if let Some(c) = q.pop_front() {
                        sample += c * out_vol.max(0.25);
                    }
                }
                let converted = T::from_sample(soft_limit(sample));
                for s in frame.iter_mut() {
                    *s = converted;
                }
            }
        },
        |_err| {},
        None,
    )
}

#[cfg(test)]
fn resample_linear(input: &[f32], from_hz: u32, to_hz: u32) -> Vec<f32> {
    if input.is_empty() || from_hz == to_hz || from_hz == 0 || to_hz == 0 {
        return input.to_vec();
    }
    let ratio = from_hz as f64 / to_hz as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_identity_and_ratio() {
        let src = vec![0.0, 0.5, 1.0, 0.5];
        assert_eq!(resample_linear(&src, 48000, 48000), src);
        let up = resample_linear(&vec![0.25; 441], 44100, 48000);
        assert_eq!(up.len(), 480);
        assert!((up[240] - 0.25).abs() < 1e-4);
    }

    #[test]
    fn peer_mixer_applies_gain_and_limits() {
        let mut mixer = PeerMixer::new(48000);
        mixer.set_prebuffer_ms(0);
        mixer.set_gain("u_a".to_string(), 1.5);
        mixer.push_peer_pcm_48k("u_a", &[0.2, 0.4]);
        let s1 = mixer.next_mixed_sample();
        let s2 = mixer.next_mixed_sample();
        assert!((s1 - 0.3).abs() < 1e-4);
        assert!((s2 - 0.6).abs() < 1e-4);
    }

    #[test]
    fn soft_limit_is_continuous_and_bounded() {
        assert!((soft_limit(0.85) - 0.85).abs() < 1e-6);
        assert!((soft_limit(-0.85) + 0.85).abs() < 1e-6);
        assert_eq!(soft_limit(f32::NAN), 0.0);
        assert_eq!(soft_limit(f32::INFINITY), 0.0);
        assert_eq!(soft_limit(f32::NEG_INFINITY), 0.0);

        // No discontinuous jump near 0.95 (previously dropped 0.95 -> 0.74).
        let diff = (soft_limit(0.95) - soft_limit(0.949)).abs();
        assert!(diff < 0.002, "discontinuity near 0.95: diff={diff}");

        let mut prev = -1.0f32;
        for i in -300..=300 {
            let x = i as f32 / 100.0;
            let y = soft_limit(x);
            assert!(y.is_finite() && y >= -1.0 && y <= 1.0, "out of range at {x}: {y}");
            assert!(y >= prev - 1e-6, "non-monotonic at {x}: {y} < {prev}");
            prev = y;
        }
        assert!(soft_limit(10.0) <= 1.0);
        assert!(soft_limit(-10.0) >= -1.0);
    }

    #[test]
    fn streaming_resampler_preserves_phase_across_chunks() {
        for (from_hz, to_hz) in [(44100u32, 48000u32), (48000u32, 44100u32)] {
            let mut r = StreamingResampler::new(from_hz, to_hz);
            let chunk_len = (from_hz / 100) as usize; // 10ms chunks
            let freq = 440.0f64;
            let mut all_out = Vec::new();
            let mut sample_idx = 0usize;
            for _ in 0..20 {
                let mut chunk = Vec::with_capacity(chunk_len);
                for _ in 0..chunk_len {
                    let t = sample_idx as f64 / from_hz as f64;
                    chunk.push((2.0 * std::f64::consts::PI * freq * t).sin() as f32 * 0.5);
                    sample_idx += 1;
                }
                all_out.extend(r.process(&chunk));
            }
            assert!(all_out.len() > 1000);
            // Theoretical max adjacent step for 0.5 * sin(2*pi*440*t) at to_hz:
            let theoretical_max =
                0.5 * (2.0 * std::f64::consts::PI * freq / to_hz as f64) as f32;
            let mut max_step = 0.0f32;
            for w in all_out.windows(2).skip(20) {
                max_step = max_step.max((w[1] - w[0]).abs());
            }
            assert!(
                max_step < theoretical_max * 1.35,
                "phase discontinuity detected {from_hz}->{to_hz}: max_step={max_step} vs theoretical={theoretical_max}"
            );
        }
    }

    #[test]
    fn peak_limiter_tames_hot_peaks_without_boosting_silence() {
        let mut lim = PeakLimiter::default();
        let mut silent = [0.001f32; FRAME_SAMPLES];
        lim.process_frame(&mut silent);
        assert!(silent.iter().all(|&s| (s - 0.001).abs() < 1e-5));

        let mut hot = [1.8f32; FRAME_SAMPLES];
        lim.process_frame(&mut hot);
        assert!(hot.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(hot[FRAME_SAMPLES - 1] < 0.96, "tail not attenuated: {}", hot[FRAME_SAMPLES - 1]);
    }

    #[test]
    fn peer_mixer_prebuffers_and_fades_smoothly_on_underrun() {
        let mut mixer = PeerMixer::new(48000);
        mixer.set_prebuffer_ms(60); // 2880 samples
        // First 20ms packet should stay buffered (not emitted yet).
        mixer.push_peer_pcm_48k("u_a", &vec![0.5f32; 960]);
        assert_eq!(mixer.next_mixed_sample(), 0.0);
        // Push 2 more 20ms packets (total 60ms) -> primes playback with fade-in.
        mixer.push_peer_pcm_48k("u_a", &vec![0.5f32; 960]);
        mixer.push_peer_pcm_48k("u_a", &vec![0.5f32; 960]);
        let first = mixer.next_mixed_sample();
        assert!(first > 0.0 && first < 0.1, "expected smooth fade-in, got {first}");
        // Drain to steady state
        let mut last = first;
        for _ in 0..2879 {
            last = mixer.next_mixed_sample();
        }
        assert!((last - 0.5).abs() < 0.02, "expected steady 0.5, got {last}");
        // Next sample is underrun: should decay smoothly instead of jumping to 0.0.
        let underrun = mixer.next_mixed_sample();
        assert!(underrun > 0.4 && underrun < last, "expected smooth decay, got {underrun}");
    }

    #[test]
    fn cue_synthesis_produces_bounded_pcm() {
        for cue in [
            AudioCue::Join,
            AudioCue::Leave,
            AudioCue::Mute,
            AudioCue::Unmute,
            AudioCue::Deafen,
        ] {
            let pcm = synthesize_cue_pcm(cue, 48000);
            assert!(pcm.len() > 2000, "cue {:?} too short", cue);
            assert!(pcm.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        }
    }

    #[test]
    fn audio_clip_mixer_downmix_gain_clamp_and_capacity() {
        let mixer = AudioClipMixer::with_capacity(8);
        assert!(!mixer.is_enabled());
        assert!((mixer.gain() - DEFAULT_PLUGIN_AUDIO_GAIN).abs() < 1e-6);

        // Disabled by default: PCM enqueue returns Ok(false) and queues nothing.
        let mono_i16 = [16384i16, -16384i16];
        let mono_bytes: Vec<u8> = mono_i16.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(mixer.enqueue_pcm16_le(&mono_bytes, 1, 1.0).unwrap(), false);
        assert_eq!(mixer.queued_samples(), 0);

        // Stereo downmix: (L + R) * 0.5
        mixer.set_enabled(true);
        let stereo_i16 = [32767i16, 0i16, -32768i16, 32767i16];
        let stereo_bytes: Vec<u8> = stereo_i16.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(mixer.enqueue_pcm16_le(&stereo_bytes, 2, 1.0).unwrap(), true);
        let mut frame = [0.0f32; 4];
        assert!(mixer.mix_into_frame(&mut frame));
        // Frame 0: (32767/32768 + 0) * 0.5 * 0.7 ≈ 0.35
        assert!((frame[0] - 0.35).abs() < 1e-3, "got {}", frame[0]);
        // Frame 1: (-1 + 1) * 0.5 * 0.7 ≈ 0.0
        assert!(frame[1].abs() < 1e-3, "got {}", frame[1]);
        assert_eq!(frame[2], 0.0);

        // Gain clamping & hard output clamp to [-1.0, 1.0]
        mixer.set_gain(5.0);
        assert_eq!(mixer.gain(), 1.0);
        mixer.set_gain(-2.0);
        assert_eq!(mixer.gain(), 0.0);
        mixer.set_gain(f32::NAN);
        assert!((mixer.gain() - DEFAULT_PLUGIN_AUDIO_GAIN).abs() < 1e-6);
        mixer.set_gain(1.0);
        mixer.enqueue_mono_f32(&[0.9, -0.9], 1.0);
        let mut hot = [0.8f32, -0.8f32];
        assert!(mixer.mix_into_frame(&mut hot));
        assert_eq!(hot[0], 1.0);
        assert_eq!(hot[1], -1.0);

        // Bounded capacity: enqueueing more than capacity keeps latest samples within cap.
        let overflow: Vec<f32> = (0..12).map(|i| i as f32 * 0.05).collect();
        assert_eq!(mixer.enqueue_mono_f32(&overflow, 1.0), 8);
        assert_eq!(mixer.queued_samples(), 8);
        let mut drained = [0.0f32; 8];
        assert!(mixer.mix_into_frame(&mut drained));
        assert!((drained[0] - 0.20).abs() < 1e-5);
        assert!((drained[7] - 0.55).abs() < 1e-5);

        // Post-DSP/VAD bypass: muted/gated mic frame stays zeroed, clip audio still sends.
        let full_mixer = AudioClipMixer::new();
        full_mixer.set_enabled(true);
        full_mixer.set_gain(0.5);
        full_mixer.enqueue_mono_f32(&[0.8; FRAME_SAMPLES], 1.0);
        let mut mic_frame = [0.99f32; FRAME_SAMPLES];
        let (should_send, clip_mixed) = apply_post_dsp_clip_mix(&mut mic_frame, true, &full_mixer);
        assert!(should_send);
        assert!(clip_mixed);
        assert!(mic_frame.iter().all(|s| (*s - 0.4).abs() < 1e-5));

        // Once clip finishes while muted, silence is not sent.
        let (should_send_after, clip_mixed_after) =
            apply_post_dsp_clip_mix(&mut mic_frame, true, &full_mixer);
        assert!(!should_send_after);
        assert!(!clip_mixed_after);
        assert!(mic_frame.iter().all(|&s| s == 0.0));

        // Disabling clears queued samples immediately.
        mixer.enqueue_mono_f32(&[0.5; 4], 1.0);
        mixer.set_enabled(false);
        assert_eq!(mixer.queued_samples(), 0);
        assert!(!mixer.mix_into_frame(&mut frame));

        // Misaligned / wrong channels / oversized PCM16LE rejected.
        assert!(decode_pcm16_le_to_mono(&[0u8; 3], 2).is_err());
        assert!(decode_pcm16_le_to_mono(&[0u8; 2], 3).is_err());
        assert!(decode_pcm16_le_to_mono(&vec![0u8; MAX_PLUGIN_CLIP_BYTES + 2], 1).is_err());
        assert!(decode_pcm16_le_to_mono(&vec![0u8; (MAX_PLUGIN_CLIP_SAMPLES + 1) * 2], 1).is_err());
    }

    #[test]
    fn audio_clip_mixer_non_blocking_when_locked() {
        let mixer = AudioClipMixer::new();
        mixer.set_enabled(true);
        mixer.enqueue_mono_f32(&[0.5; 4], 1.0);
        let _guard = mixer.queue.lock().unwrap();
        let mut frame = [0.25f32; 4];
        // Must return immediately without deadlocking when queue mutex is held.
        assert!(!mixer.mix_into_frame(&mut frame));
        assert!(frame.iter().all(|&s| s == 0.25));
    }
}
