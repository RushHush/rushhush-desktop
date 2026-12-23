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

/// Multi-peer playback mixer holding per-user jitter queues (at output device rate) and local gains (0.0..=2.0).
pub struct PeerMixer {
    out_rate: u32,
    peers: HashMap<String, VecDeque<f32>>,
    gains: HashMap<String, f32>,
}

impl PeerMixer {
    pub fn new(out_rate: u32) -> Self {
        Self {
            out_rate: out_rate.max(8000),
            peers: HashMap::new(),
            gains: HashMap::new(),
        }
    }

    pub fn set_output_rate(&mut self, out_rate: u32) {
        self.out_rate = out_rate.max(8000);
    }

    pub fn set_gain(&mut self, user_id: String, gain: f32) {
        self.gains.insert(user_id, gain.clamp(0.0, 2.0));
    }

    pub fn remove_peer(&mut self, user_id: &str) {
        self.peers.remove(user_id);
    }

    /// Pushes decoded 48kHz mono PCM samples from a remote SFU track into this peer's playback queue.
    pub fn push_peer_pcm_48k(&mut self, user_id: &str, pcm_48k: &[f32]) {
        if pcm_48k.is_empty() {
            return;
        }
        let resampled = resample_linear(pcm_48k, SAMPLE_RATE_HZ as u32, self.out_rate);
        let max_samples = (self.out_rate as usize * 180) / 1000;
        let q = self
            .peers
            .entry(user_id.to_string())
            .or_insert_with(|| VecDeque::with_capacity(max_samples));
        while q.len() + resampled.len() > max_samples {
            q.pop_front();
        }
        q.extend(resampled);
    }

    /// Pops one mixed sample across all active remote peers with soft limiting.
    pub fn next_mixed_sample(&mut self) -> f32 {
        let mut sum = 0.0f32;
        for (uid, q) in self.peers.iter_mut() {
            if let Some(s) = q.pop_front() {
                let g = *self.gains.get(uid).unwrap_or(&1.0);
                sum += s * g;
            }
        }
        if sum.abs() > 0.95 {
            sum.tanh()
        } else {
            sum
        }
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
            muted: false,
            deafened: false,
            cues_enabled: true,
            input_gain_pct: 100,
            output_volume_pct: 100,
        }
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
                continue;
            }

            let in_gain = metrics.input_gain_pct.load(Ordering::Relaxed) as f32 / 100.0;
            if (in_gain - 1.0).abs() > 0.001 {
                for s in frame.iter_mut() {
                    *s = (*s * in_gain).clamp(-1.0, 1.0);
                }
            }

            let (vad, open) = chain.process_frame(&mut frame);
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
            let norm_rms = (rms * 3.5).clamp(0.0, 1.0);
            metrics.rms_bits.store(norm_rms.to_bits(), Ordering::Relaxed);
            metrics.vad_bits.store(vad.to_bits(), Ordering::Relaxed);
            metrics.gate_open.store(open, Ordering::Relaxed);

            if !is_muted {
                if let Some(tx) = &outbound_tx {
                    let _ = tx.send(frame);
                }
            }

            if metrics.loopback.load(Ordering::Relaxed) {
                let resampled = resample_linear(&frame, SAMPLE_RATE_HZ as u32, out_rate);
                if let Ok(mut oq) = loopback_queue.lock() {
                    let max_samples = (out_rate as usize * 160) / 1000;
                    while oq.len() + resampled.len() > max_samples {
                        oq.pop_front();
                    }
                    oq.extend(resampled);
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
        SampleFormat::I16 => build_in_typed::<i16>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::I32 => build_in_typed::<i32>(dev, cfg, channels, in_rate, queue_notify),
        SampleFormat::U16 => build_in_typed::<u16>(dev, cfg, channels, in_rate, queue_notify),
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
    dev.build_input_stream(
        cfg.clone(),
        move |data: &[T], _| {
            let mut mono = Vec::with_capacity(data.len() / ch + 1);
            for frame in data.chunks(ch) {
                let mut sum = 0.0f32;
                for s in frame {
                    sum += f32::from_sample(*s);
                }
                mono.push(sum / frame.len() as f32);
            }
            let at_48k = resample_linear(&mono, in_rate, SAMPLE_RATE_HZ as u32);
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
    match fmt {
        SampleFormat::F32 => build_out_typed::<f32>(
            dev,
            cfg,
            channels,
            loopback_queue,
            mixer,
            cue_queue,
            metrics,
        ),
        SampleFormat::I16 => build_out_typed::<i16>(
            dev,
            cfg,
            channels,
            loopback_queue,
            mixer,
            cue_queue,
            metrics,
        ),
        SampleFormat::I32 => build_out_typed::<i32>(
            dev,
            cfg,
            channels,
            loopback_queue,
            mixer,
            cue_queue,
            metrics,
        ),
        SampleFormat::U16 => build_out_typed::<u16>(
            dev,
            cfg,
            channels,
            loopback_queue,
            mixer,
            cue_queue,
            metrics,
        ),
        _ => build_out_typed::<f32>(
            dev,
            cfg,
            channels,
            loopback_queue,
            mixer,
            cue_queue,
            metrics,
        ),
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
    dev.build_output_stream(
        cfg.clone(),
        move |data: &mut [T], _| {
            let deafened = metrics.deafened.load(Ordering::Relaxed);
            let loopback = metrics.loopback.load(Ordering::Relaxed);
            let out_vol = metrics.output_volume_pct.load(Ordering::Relaxed) as f32 / 100.0;
            let mut lb_q = loopback_queue.lock().ok();
            let mut mx = mixer.lock().ok();
            let mut cq = cue_queue.lock().ok();
            for frame in data.chunks_mut(ch) {
                let mut sample = 0.0f32;
                if loopback {
                    if let Some(q) = lb_q.as_deref_mut() {
                        sample += q.pop_front().unwrap_or(0.0) * 0.85;
                    }
                }
                if !deafened {
                    if let Some(m) = mx.as_deref_mut() {
                        sample += m.next_mixed_sample() * out_vol;
                    }
                }
                if let Some(q) = cq.as_deref_mut() {
                    if let Some(c) = q.pop_front() {
                        sample += c * out_vol.max(0.25);
                    }
                }
                let converted = T::from_sample(sample.clamp(-1.0, 1.0));
                for s in frame.iter_mut() {
                    *s = converted;
                }
            }
        },
        |_err| {},
        None,
    )
}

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
        mixer.set_gain("u_a".to_string(), 1.5);
        mixer.push_peer_pcm_48k("u_a", &[0.2, 0.4]);
        let s1 = mixer.next_mixed_sample();
        let s2 = mixer.next_mixed_sample();
        assert!((s1 - 0.3).abs() < 1e-4);
        assert!((s2 - 0.6).abs() < 1e-4);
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
}
