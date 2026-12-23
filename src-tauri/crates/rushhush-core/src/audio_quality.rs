//! Canonical 4-tier Opus audio bitrate & framing presets shared by SFU and P2P engines.
//!
//! Tier mapping (matching `rushhush-docs/architecture/overview.md` Section 4):
//! - `low`   :  32 kbps, 40 ms frames (halves RTP/UDP header overhead), Mono, LowDelay + FEC
//! - `voice` :  64 kbps, 20 ms frames (default; accepts legacy alias `"standard"`), Mono, LowDelay + FEC
//! - `high`  :  96 kbps, 20 ms frames, Mono, LowDelay + FEC
//! - `music` : 128 kbps, 20 ms frames, Mono fullband (Desktop mic), Audio (DSP bypass, no FEC)

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioTier {
    Low,
    #[default]
    Voice,
    High,
    Music,
}

impl AudioTier {
    pub const ALL: [AudioTier; 4] = [
        AudioTier::Low,
        AudioTier::Voice,
        AudioTier::High,
        AudioTier::Music,
    ];

    pub fn from_profile(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => AudioTier::Low,
            "high" => AudioTier::High,
            "music" => AudioTier::Music,
            "voice" | "standard" | "" => AudioTier::Voice,
            _ => AudioTier::Voice,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            AudioTier::Low => "low",
            AudioTier::Voice => "voice",
            AudioTier::High => "high",
            AudioTier::Music => "music",
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            AudioTier::Low => "LOW 32K",
            AudioTier::Voice => "VOICE 64K",
            AudioTier::High => "HIGH 96K",
            AudioTier::Music => "MUSIC 128K",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            AudioTier::Low => "32k",
            AudioTier::Voice => "64k",
            AudioTier::High => "96k",
            AudioTier::Music => "128k",
        }
    }

    pub const fn bitrate_bps(self) -> i32 {
        match self {
            AudioTier::Low => 32_000,
            AudioTier::Voice => 64_000,
            AudioTier::High => 96_000,
            AudioTier::Music => 128_000,
        }
    }

    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            AudioTier::Low => 32,
            AudioTier::Voice => 64,
            AudioTier::High => 96,
            AudioTier::Music => 128,
        }
    }

    pub const fn frame_ms(self) -> u32 {
        match self {
            AudioTier::Low => 40,
            AudioTier::Voice | AudioTier::High | AudioTier::Music => 20,
        }
    }

    pub const fn frame_10ms_count(self) -> usize {
        match self {
            AudioTier::Low => 4,
            AudioTier::Voice | AudioTier::High | AudioTier::Music => 2,
        }
    }

    pub const fn is_music(self) -> bool {
        matches!(self, AudioTier::Music)
    }

    pub const fn use_inband_fec(self) -> bool {
        !self.is_music()
    }

    pub const fn rank(self) -> u8 {
        match self {
            AudioTier::Low => 0,
            AudioTier::Voice => 1,
            AudioTier::High => 2,
            AudioTier::Music => 3,
        }
    }

    pub const fn min_tier(a: Self, b: Self) -> Self {
        if a.rank() <= b.rank() {
            a
        } else {
            b
        }
    }

    pub const fn step_down(self) -> Self {
        match self {
            AudioTier::Low => AudioTier::Low,
            AudioTier::Voice => AudioTier::Low,
            AudioTier::High => AudioTier::Voice,
            AudioTier::Music => AudioTier::High,
        }
    }

    pub const fn step_up(self, cap: Self) -> Self {
        let next = match self {
            AudioTier::Low => AudioTier::Voice,
            AudioTier::Voice => AudioTier::High,
            AudioTier::High | AudioTier::Music => AudioTier::Music,
        };
        Self::min_tier(next, cap)
    }

    pub const fn to_u8(self) -> u8 {
        self.rank()
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => AudioTier::Low,
            1 => AudioTier::Voice,
            2 => AudioTier::High,
            3 => AudioTier::Music,
            _ => AudioTier::Voice,
        }
    }
}

impl fmt::Display for AudioTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            AudioTier::Low => "省流 32k (40ms)",
            AudioTier::Voice => "标准人声 64k",
            AudioTier::High => "高清语音 96k",
            AudioTier::Music => "高保真音乐 128k",
        };
        f.write_str(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserBitratePref {
    #[default]
    Auto,
    Low,
    Voice,
    High,
    Music,
}

impl UserBitratePref {
    pub const ALL: [UserBitratePref; 5] = [
        UserBitratePref::Auto,
        UserBitratePref::Low,
        UserBitratePref::Voice,
        UserBitratePref::High,
        UserBitratePref::Music,
    ];

    pub const fn short_label(self) -> &'static str {
        match self {
            UserBitratePref::Auto => "跟随",
            UserBitratePref::Low => "32k",
            UserBitratePref::Voice => "64k",
            UserBitratePref::High => "96k",
            UserBitratePref::Music => "128k",
        }
    }

    pub fn resolve(self, channel_cap: AudioTier, adaptive_cap: Option<AudioTier>) -> AudioTier {
        let mut effective = match self {
            UserBitratePref::Auto => channel_cap,
            UserBitratePref::Low => AudioTier::min_tier(channel_cap, AudioTier::Low),
            UserBitratePref::Voice => AudioTier::min_tier(channel_cap, AudioTier::Voice),
            UserBitratePref::High => AudioTier::min_tier(channel_cap, AudioTier::High),
            UserBitratePref::Music => AudioTier::min_tier(channel_cap, AudioTier::Music),
        };
        if let Some(a_cap) = adaptive_cap {
            effective = AudioTier::min_tier(effective, a_cap);
        }
        effective
    }
}

impl fmt::Display for UserBitratePref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            UserBitratePref::Auto => "跟随频道上限（默认）",
            UserBitratePref::Low => "省流 32k (40ms)",
            UserBitratePref::Voice => "标准人声 64k",
            UserBitratePref::High => "高清语音 96k",
            UserBitratePref::Music => "高保真音乐 128k",
        };
        f.write_str(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_and_roundtrip_u8() {
        assert_eq!(AudioTier::from_profile("standard"), AudioTier::Voice);
        assert_eq!(AudioTier::from_profile("LOW"), AudioTier::Low);
        assert_eq!(AudioTier::from_profile("high"), AudioTier::High);
        assert_eq!(AudioTier::from_profile("music"), AudioTier::Music);
        assert_eq!(AudioTier::from_profile("unknown"), AudioTier::Voice);
        for t in AudioTier::ALL {
            assert_eq!(AudioTier::from_u8(t.to_u8()), t);
        }
    }

    #[test]
    fn ceiling_clamping_and_adaptive_stepping() {
        assert_eq!(UserBitratePref::Auto.resolve(AudioTier::Music, None), AudioTier::Music);
        assert_eq!(UserBitratePref::Low.resolve(AudioTier::Music, None), AudioTier::Low);
        assert_eq!(UserBitratePref::Music.resolve(AudioTier::Voice, None), AudioTier::Voice);
        assert_eq!(
            UserBitratePref::Auto.resolve(AudioTier::High, Some(AudioTier::Low)),
            AudioTier::Low
        );
        assert_eq!(AudioTier::Music.step_down(), AudioTier::High);
        assert_eq!(AudioTier::Low.step_down(), AudioTier::Low);
        assert_eq!(AudioTier::Low.step_up(AudioTier::High), AudioTier::Voice);
        assert_eq!(AudioTier::High.step_up(AudioTier::High), AudioTier::High);
    }
}
