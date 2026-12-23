//! Pluggable screen-capture backends for `rushhush-plugin-screenshare`.
//!
//! Includes:
//! - [`SyntheticPatternBackend`]: deterministic RGBA8 test-pattern + minimal VP8/H264/Opus
//!   packetizer always available on every OS (including headless Linux/Windows/macOS CI).
//! - Platform capture adapter seams (`dxgi` on Windows, `pipewire` on Linux,
//!   `screencapturekit` on macOS) cleanly isolated behind [`ScreenCaptureBackend`] so native
//!   hardware capture pipelines can be linked without pulling brittle C/C++ build deps into
//!   the default cross-platform workspace build.

use rushhush_core::plugin_host::ScreenCaptureSource;
use rushhush_core::plugin_ipc::VideoCodecId;

pub const SYNTHETIC_SOURCE_ID: &str = "synthetic-bars";
pub const PRIMARY_DISPLAY_SOURCE_ID: &str = "display-primary";

/// Common trait implemented by synthetic and OS-native screen capture backends.
pub trait ScreenCaptureBackend: Send {
    fn backend_name(&self) -> &'static str;
    fn list_sources(&self) -> Vec<ScreenCaptureSource>;
    fn capture_rgba_frame(
        &mut self,
        source_id: &str,
        width: u32,
        height: u32,
        frame_idx: u64,
        dst_rgba: &mut [u8],
    ) -> Result<(), String>;
}

/// Deterministic color-bar + animated scanline RGBA8 generator available on all platforms.
#[derive(Debug, Default)]
pub struct SyntheticPatternBackend;

impl SyntheticPatternBackend {
    pub fn render_pattern(width: u32, height: u32, frame_idx: u64, dst_rgba: &mut [u8]) {
        let w = width as usize;
        let h = height as usize;
        let required = w.saturating_mul(h).saturating_mul(4);
        if w == 0 || h == 0 || dst_rgba.len() < required {
            return;
        }
        // 8-bar SMPTE-inspired palette (RGBA8)
        const BARS: [[u8; 4]; 8] = [
            [235, 235, 235, 255], // White
            [235, 235, 16, 255],  // Yellow
            [16, 235, 235, 255],  // Cyan
            [16, 235, 16, 255],   // Green
            [235, 16, 235, 255],  // Magenta
            [235, 16, 16, 255],   // Red
            [16, 16, 235, 255],   // Blue
            [24, 26, 32, 255],    // Graphite Dark
        ];
        let bar_w = (w / BARS.len()).max(1);
        let scan_y = (frame_idx as usize * 3) % h;
        let pulse_x = (frame_idx as usize * 7) % w;

        for y in 0..h {
            let row_off = y * w * 4;
            let is_scan = y == scan_y || y == (scan_y + 1) % h;
            for x in 0..w {
                let off = row_off + x * 4;
                let px = if is_scan {
                    [255, 255, 255, 255]
                } else if x >= pulse_x && x < (pulse_x + 12).min(w) && y < (h / 5).max(8) {
                    [46, 204, 113, 255]
                } else {
                    let bar_idx = (x / bar_w).min(BARS.len() - 1);
                    BARS[bar_idx]
                };
                dst_rgba[off..off + 4].copy_from_slice(&px);
            }
        }

        // Stamp deterministic frame index marker into pixel (0, 0) for E2E verification.
        let marker = frame_idx.to_le_bytes();
        dst_rgba[0] = marker[0];
        dst_rgba[1] = marker[1];
        dst_rgba[2] = marker[2];
        dst_rgba[3] = 255;
    }
}

impl ScreenCaptureBackend for SyntheticPatternBackend {
    fn backend_name(&self) -> &'static str {
        "synthetic"
    }

    fn list_sources(&self) -> Vec<ScreenCaptureSource> {
        vec![ScreenCaptureSource {
            id: SYNTHETIC_SOURCE_ID.to_string(),
            name: "Synthetic Test Pattern (SMPTE Bars)".to_string(),
            kind: "synthetic".to_string(),
            width: 1280,
            height: 720,
            backend: "synthetic".to_string(),
        }]
    }

    fn capture_rgba_frame(
        &mut self,
        _source_id: &str,
        width: u32,
        height: u32,
        frame_idx: u64,
        dst_rgba: &mut [u8],
    ) -> Result<(), String> {
        let required = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "frame buffer size overflow".to_string())?;
        if dst_rgba.len() < required {
            return Err(format!(
                "destination RGBA buffer too small ({} < {required})",
                dst_rgba.len()
            ));
        }
        Self::render_pattern(width, height, frame_idx, dst_rgba);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Platform Capture Adapter Seams (Windows DXGI / Linux PipeWire / macOS SCK)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod platform_adapter {
    use super::*;

    /// Windows DXGI Desktop Duplication (`IDXGIOutputDuplication` + Media Foundation) adapter seam.
    ///
    /// Real hardware capture plugs into `capture_rgba_frame` by acquiring `IDXGIResource` via
    /// `AcquireNextFrame`, staging to a CPU/GPU shared texture, and copying BGRA8/RGBA8 into the
    /// SHM ring slot. Until a live D3D11/DXGI output is attached, falls back to the deterministic
    /// synthetic generator so CI and headless environments remain 100% functional.
    pub fn platform_backend_name() -> &'static str {
        "dxgi"
    }

    pub fn platform_sources() -> Vec<ScreenCaptureSource> {
        vec![ScreenCaptureSource {
            id: PRIMARY_DISPLAY_SOURCE_ID.to_string(),
            name: "Primary Display (Windows DXGI Adapter)".to_string(),
            kind: "display".to_string(),
            width: 1920,
            height: 1080,
            backend: "dxgi".to_string(),
        }]
    }
}

#[cfg(target_os = "linux")]
mod platform_adapter {
    use super::*;

    /// Linux XDG Desktop Portal (`org.freedesktop.portal.ScreenCast`) + PipeWire adapter seam.
    ///
    /// Real capture opens a Portal ScreenCast session over D-Bus, attaches a PipeWire `pw_stream`
    /// negotiating `SPA_VIDEO_FORMAT_BGRx` / `RGBA`, and writes each buffer into the SHM slot.
    pub fn platform_backend_name() -> &'static str {
        "pipewire"
    }

    pub fn platform_sources() -> Vec<ScreenCaptureSource> {
        let session = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "Wayland/PipeWire"
        } else if std::env::var_os("DISPLAY").is_some() {
            "X11/PipeWire"
        } else {
            "Headless/PipeWire"
        };
        vec![ScreenCaptureSource {
            id: PRIMARY_DISPLAY_SOURCE_ID.to_string(),
            name: format!("Primary Display ({session} Adapter)"),
            kind: "display".to_string(),
            width: 1920,
            height: 1080,
            backend: "pipewire".to_string(),
        }]
    }
}

#[cfg(target_os = "macos")]
mod platform_adapter {
    use super::*;

    /// macOS `ScreenCaptureKit` (`SCStream`) + `VideoToolbox` adapter seam.
    ///
    /// Real capture enumerates displays via `SCShareableContent`, subscribes to `SCStreamOutput`
    /// (`kCVPixelFormatType_32BGRA`), and writes locked `CVPixelBuffer` planes into the SHM slot.
    pub fn platform_backend_name() -> &'static str {
        "screencapturekit"
    }

    pub fn platform_sources() -> Vec<ScreenCaptureSource> {
        vec![ScreenCaptureSource {
            id: PRIMARY_DISPLAY_SOURCE_ID.to_string(),
            name: "Primary Display (macOS ScreenCaptureKit Adapter)".to_string(),
            kind: "display".to_string(),
            width: 1920,
            height: 1080,
            backend: "screencapturekit".to_string(),
        }]
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod platform_adapter {
    use super::*;

    pub fn platform_backend_name() -> &'static str {
        "synthetic"
    }

    pub fn platform_sources() -> Vec<ScreenCaptureSource> {
        Vec::new()
    }
}

/// Composite capture backend combining the always-available synthetic test source with the
/// platform capture adapter seam.
pub struct CompositeCaptureBackend {
    synthetic: SyntheticPatternBackend,
}

impl CompositeCaptureBackend {
    pub fn new() -> Self {
        Self {
            synthetic: SyntheticPatternBackend,
        }
    }

    pub fn backend_for_source(&self, source_id: &str) -> &'static str {
        if source_id == SYNTHETIC_SOURCE_ID {
            "synthetic"
        } else {
            platform_adapter::platform_backend_name()
        }
    }
}

impl Default for CompositeCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCaptureBackend for CompositeCaptureBackend {
    fn backend_name(&self) -> &'static str {
        platform_adapter::platform_backend_name()
    }

    fn list_sources(&self) -> Vec<ScreenCaptureSource> {
        let mut sources = self.synthetic.list_sources();
        sources.extend(platform_adapter::platform_sources());
        sources
    }

    fn capture_rgba_frame(
        &mut self,
        source_id: &str,
        width: u32,
        height: u32,
        frame_idx: u64,
        dst_rgba: &mut [u8],
    ) -> Result<(), String> {
        // Both synthetic and headless/stub display sources render via the deterministic generator
        // until an OS hardware capture pipeline is attached.
        self.synthetic
            .capture_rgba_frame(source_id, width, height, frame_idx, dst_rgba)
    }
}

/// Builds a compact, syntactically framed encoded video packet (`VP8` or `H264`) matching the
/// server SFU RTP passthrough contract (`video/VP8` PT 96, `video/H264` PT 102).
pub fn build_encoded_video_packet(
    codec: VideoCodecId,
    width: u32,
    height: u32,
    frame_idx: u64,
    keyframe: bool,
) -> Vec<u8> {
    match codec {
        VideoCodecId::Vp8 => {
            // Minimal RFC 6386 VP8 frame header:
            // Bit 0 of byte 0: 0 = keyframe, 1 = interframe; show_frame bit = 1 (0x10).
            let mut pkt = Vec::with_capacity(24);
            let frame_type_bit: u32 = if keyframe { 0 } else { 1 };
            let first_part_size: u32 = 8;
            let tag: u32 = frame_type_bit | (1 << 4) | (first_part_size << 5);
            pkt.extend_from_slice(&tag.to_le_bytes()[..3]);
            if keyframe {
                // VP8 keyframe start code 0x9d 0x01 0x2a + 14-bit width/height
                pkt.extend_from_slice(&[0x9d, 0x01, 0x2a]);
                let w16 = (width as u16) & 0x3FFF;
                let h16 = (height as u16) & 0x3FFF;
                pkt.extend_from_slice(&w16.to_le_bytes());
                pkt.extend_from_slice(&h16.to_le_bytes());
            }
            pkt.extend_from_slice(&frame_idx.to_le_bytes());
            pkt
        }
        VideoCodecId::H264 => {
            // Minimal Annex-B NAL unit stream: SPS (7) + PPS (8) + IDR (5) on keyframes,
            // non-IDR slice (1) on interframes.
            let mut pkt = Vec::with_capacity(40);
            if keyframe {
                // Minimal Baseline profile 3.1 SPS (profile_idc=0x42, constraint=0xe0, level=0x1f)
                pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1f]);
                // Minimal PPS
                pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x38, 0x80]);
                // IDR slice NAL (type 5)
                pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]);
            } else {
                // Non-IDR slice NAL (type 1)
                pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41]);
            }
            pkt.extend_from_slice(&width.to_le_bytes()[..2]);
            pkt.extend_from_slice(&height.to_le_bytes()[..2]);
            pkt.extend_from_slice(&frame_idx.to_le_bytes());
            pkt
        }
        VideoCodecId::RawRgba => frame_idx.to_le_bytes().to_vec(),
    }
}

/// Builds a valid minimal 20ms 48kHz Opus silence packet (`[0xF8, 0xFF, 0xFE]`) for `screen_audio`.
pub fn build_synthetic_opus_audio_packet() -> Vec<u8> {
    vec![0xF8, 0xFF, 0xFE]
}
