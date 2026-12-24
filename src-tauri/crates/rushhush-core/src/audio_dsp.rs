//! Client-side audio DSP chain for RushHush Desktop (48kHz mono, 10ms / 480-sample frames).
//!
//! Recommended stage order (matching `rushhush-web/src/lib/audioPipeline.ts`):
//!   `AEC -> HighPassFilter (80Hz) -> NoiseSuppressor (RNNoise / DeepFilterNet3) -> VadGate -> AGC/Opus`
//!
//! Backends:
//!   - `nnnoiseless` (pure Rust RNNoise, BSD-3, low CPU default)
//!   - `deep-filter-rt` (pure Rust DeepFilterNet3 with embedded model, MIT/Apache-2.0, strong mode)

use std::f32::consts::PI;
use std::sync::Arc;

#[cfg(feature = "deepfilternet")]
use deep_filter_rt::tract::DfTract;
#[cfg(feature = "deepfilternet")]
use ndarray::Array2;
use serde::{Deserialize, Serialize};

use crate::audio_dsp_plugin::{AudioDspPluginSlot, DspHookPoint};

pub const SAMPLE_RATE_HZ: f32 = 48_000.0;
pub const FRAME_SAMPLES: usize = 480; // 10ms @ 48kHz (exact RNNoise & half-Opus frame size)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoiseMode {
    Off,
    Rnnoise,
    DeepFilterNet,
}

#[derive(Debug, Clone)]
pub struct DspConfig {
    pub noise_mode: NoiseMode,
    pub high_pass_hz: f32,      // 0.0 disables HPF; default 80.0
    pub gate_enabled: bool,
    pub vad_threshold: f32,     // 0.0..=1.0; default 0.35
    pub hangover_ms: u32,       // default 250ms (25 frames)
    pub music_bypass: bool,     // automatically true in `music` channels
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            noise_mode: NoiseMode::Rnnoise,
            high_pass_hz: 80.0,
            gate_enabled: true,
            vad_threshold: 0.35,
            hangover_ms: 250,
            music_bypass: false,
        }
    }
}

/// Pluggable 48kHz 10ms noise suppressor backend (`nnnoiseless` / `DeepFilterNet`).
pub trait NoiseSuppressor: Send {
    /// Denoises a 480-sample frame in-place and returns estimated VAD probability (`0.0..=1.0`).
    fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) -> f32;
    fn reset(&mut self);
}

/// Pure-Rust RNNoise backend powered by `nnnoiseless` (BSD-3, zero C/CMake dependencies).
/// Expects 48kHz mono 480-sample frames normalized to `-1.0..=1.0`, scaling internally to i16 range.
pub struct RnnoiseSuppressor {
    state: Box<nnnoiseless::DenoiseState<'static>>,
    scratch_in: [f32; FRAME_SAMPLES],
    scratch_out: [f32; FRAME_SAMPLES],
}

impl RnnoiseSuppressor {
    pub fn new() -> Self {
        Self {
            state: nnnoiseless::DenoiseState::new(),
            scratch_in: [0.0; FRAME_SAMPLES],
            scratch_out: [0.0; FRAME_SAMPLES],
        }
    }
}

impl Default for RnnoiseSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseSuppressor for RnnoiseSuppressor {
    fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) -> f32 {
        for (dst, src) in self.scratch_in.iter_mut().zip(frame.iter()) {
            *dst = (src * 32_767.0).clamp(-32_768.0, 32_767.0);
        }
        let vad = self.state.process_frame(&mut self.scratch_out, &self.scratch_in);
        for (dst, src) in frame.iter_mut().zip(self.scratch_out.iter()) {
            *dst = (*src / 32_767.0).clamp(-1.0, 1.0);
        }
        vad.clamp(0.0, 1.0)
    }

    fn reset(&mut self) {
        self.state = nnnoiseless::DenoiseState::new();
    }
}

#[cfg(feature = "deepfilternet")]
/// Pure-Rust DeepFilterNet3 backend powered by `deep-filter-rt` (MIT/Apache-2.0).
/// Runs the embedded DeepFilterNet3 model on 48kHz 480-sample (10ms) mono frames.
pub struct DeepFilterNetSuppressor {
    df: DfTract,
    noisy: Array2<f32>,
    enhanced: Array2<f32>,
}

#[cfg(feature = "deepfilternet")]
impl DeepFilterNetSuppressor {
    pub fn new() -> Self {
        let df = DfTract::default();
        let noisy = Array2::<f32>::zeros((df.ch, df.hop_size));
        let enhanced = Array2::<f32>::zeros((df.ch, df.hop_size));
        Self { df, noisy, enhanced }
    }
}

#[cfg(feature = "deepfilternet")]
impl Default for DeepFilterNetSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "deepfilternet")]
impl NoiseSuppressor for DeepFilterNetSuppressor {
    fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) -> f32 {
        if let Some(in_slice) = self.noisy.as_slice_mut() {
            in_slice[..FRAME_SAMPLES].copy_from_slice(frame);
        }
        let lsnr = self
            .df
            .process(self.noisy.view(), self.enhanced.view_mut())
            .unwrap_or(-15.0);
        if let Some(out_slice) = self.enhanced.as_slice() {
            for (dst, &src) in frame.iter_mut().zip(out_slice[..FRAME_SAMPLES].iter()) {
                *dst = if src.is_finite() {
                    crate::native_audio::soft_limit(src)
                } else {
                    0.0
                };
            }
        }
        // Map DeepFilterNet local SNR (roughly -15dB silence .. +25dB clean speech) to 0..1 VAD prob.
        ((lsnr + 5.0) / 25.0).clamp(0.0, 1.0)
    }

    fn reset(&mut self) {
        self.df = DfTract::default();
    }
}

/// Constructs the concrete `NoiseSuppressor` backend for a given `NoiseMode`.
pub fn create_suppressor(mode: NoiseMode) -> Box<dyn NoiseSuppressor> {
    match mode {
        NoiseMode::Off => Box::new(BypassSuppressor),
        NoiseMode::Rnnoise => Box::new(RnnoiseSuppressor::new()),
        NoiseMode::DeepFilterNet => {
            #[cfg(feature = "deepfilternet")]
            {
                Box::new(DeepFilterNetSuppressor::new())
            }
            #[cfg(not(feature = "deepfilternet"))]
            {
                Box::new(RnnoiseSuppressor::new())
            }
        }
    }
}

/// Zero-dependency pass-through suppressor returning an RMS-based speech probability estimate.
#[derive(Debug, Default)]
pub struct BypassSuppressor;

impl NoiseSuppressor for BypassSuppressor {
    fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) -> f32 {
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        // Map typical voice RMS (~0.01..0.2) into 0..1 smoothly.
        ((rms - 0.004) / 0.05).clamp(0.0, 1.0)
    }

    fn reset(&mut self) {}
}

/// 2nd-order Butterworth high-pass biquad filter (RBJ Audio EQ Cookbook).
#[derive(Debug, Clone)]
pub struct HighPassFilter {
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

impl HighPassFilter {
    pub fn new(sample_rate: f32, cutoff_hz: f32) -> Self {
        let omega = 2.0 * PI * cutoff_hz / sample_rate;
        let cos_w = omega.cos();
        let alpha = omega.sin() / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w) * 0.5) / a0,
            b1: -(1.0 + cos_w) / a0,
            b2: ((1.0 + cos_w) * 0.5) / a0,
            a1: (-2.0 * cos_w) / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    pub fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) {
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
    }

    pub fn reset(&mut self) {
        self.x1 = 0.0;
        self.x2 = 0.0;
        self.y1 = 0.0;
        self.y2 = 0.0;
    }
}

/// VAD-driven noise gate with hangover window and per-sample linear fade to avoid clicks.
#[derive(Debug, Clone)]
pub struct VadGate {
    threshold: f32,
    hangover_frames: u32,
    remaining_hold: u32,
    gain: f32,
}

impl VadGate {
    pub fn new(threshold: f32, hangover_ms: u32) -> Self {
        Self {
            threshold: threshold.clamp(0.0, 1.0),
            hangover_frames: (hangover_ms + 9) / 10,
            remaining_hold: 0,
            gain: 0.0,
        }
    }

    /// Applies gating to `frame` and returns whether the gate is currently open.
    pub fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES], vad_prob: f32) -> bool {
        let open = if vad_prob >= self.threshold {
            self.remaining_hold = self.hangover_frames;
            true
        } else if self.remaining_hold > 0 {
            self.remaining_hold -= 1;
            true
        } else {
            false
        };

        let target = if open { 1.0 } else { 0.0 };
        let step = (target - self.gain) / FRAME_SAMPLES as f32;
        for sample in frame.iter_mut() {
            self.gain = (self.gain + step).clamp(0.0, 1.0);
            *sample *= self.gain;
        }
        open
    }

    pub fn reset(&mut self) {
        self.remaining_hold = 0;
        self.gain = 0.0;
    }
}

/// Complete desktop capture DSP chain (`HPF -> NoiseSuppressor -> VadGate`) with an optional
/// real-time safe `audio-dsp` plugin extension slot ([`AudioDspPluginSlot`]).
pub struct DspChain {
    cfg: DspConfig,
    hpf: Option<HighPassFilter>,
    suppressor: Box<dyn NoiseSuppressor>,
    gate: VadGate,
    plugin_slot: Option<Arc<AudioDspPluginSlot>>,
}

impl DspChain {
    pub fn new(cfg: DspConfig, suppressor: Box<dyn NoiseSuppressor>) -> Self {
        let hpf = if cfg.high_pass_hz > 0.0 {
            Some(HighPassFilter::new(SAMPLE_RATE_HZ, cfg.high_pass_hz))
        } else {
            None
        };
        let gate = VadGate::new(cfg.vad_threshold, cfg.hangover_ms);
        Self {
            cfg,
            hpf,
            suppressor,
            gate,
            plugin_slot: None,
        }
    }

    /// Creates a [`DspChain`] with an attached `audio-dsp` plugin slot.
    pub fn with_plugin_slot(
        cfg: DspConfig,
        suppressor: Box<dyn NoiseSuppressor>,
        plugin_slot: Arc<AudioDspPluginSlot>,
    ) -> Self {
        let mut chain = Self::new(cfg, suppressor);
        chain.plugin_slot = Some(plugin_slot);
        chain
    }

    /// Attaches or detaches an `audio-dsp` plugin slot on this chain.
    pub fn set_plugin_slot(&mut self, plugin_slot: Option<Arc<AudioDspPluginSlot>>) {
        self.plugin_slot = plugin_slot;
    }

    /// Returns a reference to the attached `audio-dsp` plugin slot, if any.
    pub fn plugin_slot(&self) -> Option<&Arc<AudioDspPluginSlot>> {
        self.plugin_slot.as_ref()
    }

    /// Processes a single 10ms frame in-place, returning `(vad_prob, gate_open)`.
    pub fn process_frame(&mut self, frame: &mut [f32; FRAME_SAMPLES]) -> (f32, bool) {
        if self.cfg.music_bypass {
            return (1.0, true);
        }
        let hook = self.plugin_slot.as_ref().map(|slot| slot.hook_point());
        if let Some(hpf) = self.hpf.as_mut() {
            hpf.process_frame(frame);
        }
        if hook == Some(DspHookPoint::PreSuppressor) {
            if let Some(slot) = self.plugin_slot.as_ref() {
                let _ = slot.process_frame(frame);
            }
        }
        let vad = if self.cfg.noise_mode == NoiseMode::Off {
            BypassSuppressor.process_frame(frame)
        } else {
            self.suppressor.process_frame(frame)
        };
        if hook == Some(DspHookPoint::PostSuppressor) {
            if let Some(slot) = self.plugin_slot.as_ref() {
                let _ = slot.process_frame(frame);
            }
        }
        let open = if self.cfg.gate_enabled {
            self.gate.process_frame(frame, vad)
        } else {
            true
        };
        if hook == Some(DspHookPoint::PostGate) {
            if let Some(slot) = self.plugin_slot.as_ref() {
                let _ = slot.process_frame(frame);
            }
        }
        (vad, open)
    }

    pub fn reset(&mut self) {
        if let Some(hpf) = self.hpf.as_mut() {
            hpf.reset();
        }
        self.suppressor.reset();
        self.gate.reset();
        if let Some(slot) = self.plugin_slot.as_ref() {
            slot.try_reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_frame(freq_hz: f32, amp: f32, frame_idx: usize) -> [f32; FRAME_SAMPLES] {
        let mut out = [0.0f32; FRAME_SAMPLES];
        for (i, s) in out.iter_mut().enumerate() {
            let t = (frame_idx * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE_HZ;
            *s = (2.0 * PI * freq_hz * t).sin() * amp;
        }
        out
    }

    fn rms(frame: &[f32; FRAME_SAMPLES]) -> f32 {
        (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt()
    }

    #[test]
    fn high_pass_attenuates_rumble_and_passes_voice() {
        let mut hpf_low = HighPassFilter::new(SAMPLE_RATE_HZ, 80.0);
        let mut hpf_voice = HighPassFilter::new(SAMPLE_RATE_HZ, 80.0);
        let mut low = [0.0; FRAME_SAMPLES];
        let mut voice = [0.0; FRAME_SAMPLES];
        for idx in 0..20 {
            low = sine_frame(25.0, 0.5, idx);
            voice = sine_frame(1000.0, 0.5, idx);
            hpf_low.process_frame(&mut low);
            hpf_voice.process_frame(&mut voice);
        }
        assert!(rms(&low) < 0.08, "expected 25Hz rumble attenuated, got {}", rms(&low));
        assert!(rms(&voice) > 0.30, "expected 1kHz voice preserved, got {}", rms(&voice));
    }

    #[test]
    fn vad_gate_respects_hangover_then_closes() {
        let mut gate = VadGate::new(0.5, 30); // 3 frames hangover
        let mut f = [0.5; FRAME_SAMPLES];
        assert!(gate.process_frame(&mut f, 0.8)); // open
        assert!(gate.process_frame(&mut f, 0.1)); // hold 1
        assert!(gate.process_frame(&mut f, 0.1)); // hold 2
        assert!(gate.process_frame(&mut f, 0.1)); // hold 3
        assert!(!gate.process_frame(&mut f, 0.1)); // closed
        assert!(f[FRAME_SAMPLES - 1].abs() < 0.01, "expected smooth fade to near zero");
    }

    #[test]
    fn music_bypass_leaves_audio_untouched() {
        let cfg = DspConfig {
            music_bypass: true,
            ..DspConfig::default()
        };
        let mut chain = DspChain::new(cfg, Box::new(BypassSuppressor));
        let original = sine_frame(25.0, 0.4, 0);
        let mut buf = original;
        let (vad, open) = chain.process_frame(&mut buf);
        assert_eq!(vad, 1.0);
        assert!(open);
        assert_eq!(buf, original);
    }

    #[test]
    fn rnnoise_suppressor_processes_frame_and_returns_valid_vad() {
        let mut ns = RnnoiseSuppressor::new();
        let mut frame = sine_frame(440.0, 0.25, 0);
        let vad = ns.process_frame(&mut frame);
        assert!((0.0..=1.0).contains(&vad), "vad out of range: {vad}");
        assert!(frame.iter().all(|s| s.is_finite()));
        assert!(rms(&frame) > 0.0);

        let mut silence = [0.0f32; FRAME_SAMPLES];
        let vad_silence = ns.process_frame(&mut silence);
        assert!(vad_silence <= 1.0 && vad_silence >= 0.0);
    }

    #[cfg(feature = "deepfilternet")]
    #[test]
    fn deepfilternet_suppressor_processes_frame_and_returns_valid_vad() {
        let mut df = DeepFilterNetSuppressor::new();
        for idx in 0..4 {
            let mut frame = sine_frame(440.0, 0.25, idx);
            let vad = df.process_frame(&mut frame);
            assert!((0.0..=1.0).contains(&vad), "df vad out of range: {vad}");
            assert!(frame.iter().all(|s| s.is_finite()));
        }
    }
}
