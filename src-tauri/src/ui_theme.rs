//! RushHush pluggable UI skin system (`UiSkin` trait + `SkinTokens` + `SkinRegistry`)
//! and complete `iced 0.14` widget style suite.
//!
//! Built-in skins span two flagship visual styles users can switch live:
//! - **Minimal** (Linear / Raycast inspired): deep obsidian/OLED/midnight surfaces, crisp hairlines, restrained depth.
//! - **Gaming** (Discord 2025 / Heybox inspired): plush rounded floating islands, vivid brand glow, morphing rail icons.
//! - **Classic**: original neutral graphite palette inside the modernized shell.
//!
//! Custom skins can be added either in Rust (implementing [`UiSkin`]) or as JSON files
//! dropped into `<config_dir>/skins/*.json` (inheriting any built-in skin via `base`).

use std::f32::consts::FRAC_PI_2;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

use iced::border::Radius;
use iced::gradient::Linear;
use iced::widget::overlay::menu;
use iced::widget::{button, checkbox, container, pick_list, scrollable, slider, text_input};
use iced::{Background, Border, Color, Font, Gradient, Radians, Shadow, Theme, Vector};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Typography
// ---------------------------------------------------------------------------

pub const UI_FONT_NAME: &str = "Noto Sans SC";
pub const UI_FONT: Font = Font::with_name(UI_FONT_NAME);
pub const UI_FONT_MEDIUM: Font = Font {
    weight: iced::font::Weight::Medium,
    ..Font::with_name(UI_FONT_NAME)
};
pub const UI_FONT_SEMIBOLD: Font = Font {
    weight: iced::font::Weight::Semibold,
    ..Font::with_name(UI_FONT_NAME)
};
/// Unified bundled CJK + Latin font for mixed strings (prevents Windows `SimSun` bitmap distortion).
pub const MONO_FONT: Font = UI_FONT;

/// True monospace font strictly for pure-ASCII numeric telemetry (RTT, bitrate, percentages, IPv4, timestamps).
#[cfg(windows)]
pub const NUMERIC_FONT: Font = Font::with_name("Consolas");
#[cfg(target_os = "macos")]
pub const NUMERIC_FONT: Font = Font::with_name("Menlo");
#[cfg(all(not(windows), not(target_os = "macos")))]
pub const NUMERIC_FONT: Font = Font::MONOSPACE;

// ---------------------------------------------------------------------------
// Skin Architecture
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkinStyleKind {
    Minimal,
    Gaming,
    Classic,
    Custom,
}

impl SkinStyleKind {
    pub fn label(&self) -> &'static str {
        match self {
            SkinStyleKind::Minimal => "极简",
            SkinStyleKind::Gaming => "电竞",
            SkinStyleKind::Classic => "经典",
            SkinStyleKind::Custom => "自定义",
        }
    }
}

/// Complete color and geometry token sheet consumed by every style helper and view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkinTokens {
    // Surfaces
    pub bg_window: Color,
    pub bg_titlebar: Color,
    pub bg_rail: Color,
    pub bg_sidebar: Color,
    pub bg_main: Color,
    pub bg_surface: Color,
    pub bg_elevated: Color,
    pub bg_recessed: Color,
    pub bg_input: Color,
    pub bg_popover: Color,
    pub bg_button: Color,

    // Hairlines & overlays
    pub line_divider: Color,
    pub border_subtle: Color,
    pub border_strong: Color,
    pub window_border: Color,
    pub opacity_hover: Color,
    pub opacity_active: Color,

    // Text
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub text_disabled: Color,

    // Brand & semantic status
    pub brand_fill: Color,
    pub brand_grad_start: Color,
    pub brand_grad_mid: Color,
    pub brand_grad_end: Color,
    pub brand_glow: Color,
    pub accent_sfu: Color,
    pub accent_sfu_soft: Color,
    pub status_p2p: Color,
    pub status_p2p_soft: Color,
    pub status_relay: Color,
    pub status_relay_soft: Color,
    pub status_danger: Color,
    pub status_danger_fill: Color,
    pub status_danger_soft: Color,

    // Geometry & personality
    pub radius_xs: f32,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub radius_lg: f32,
    pub radius_island: f32,
    pub border_width: f32,
    pub shadow_alpha: f32,
    pub shadow_blur: f32,
    pub glow_strength: f32,
    pub floating_island: bool,
    pub island_gap: f32,
    pub rail_idle_radius: f32,
    pub rail_active_radius: f32,
    pub dock_card_elevated: bool,
}

impl SkinTokens {
    pub fn subtle_shadow(&self) -> Shadow {
        if self.shadow_alpha <= 0.001 {
            return Shadow::default();
        }
        Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, (self.shadow_alpha * 0.55).clamp(0.0, 0.9)),
            offset: Vector::new(0.0, 3.0),
            blur_radius: (self.shadow_blur * 0.6).max(4.0),
        }
    }

    pub fn popover_shadow(&self) -> Shadow {
        Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, (self.shadow_alpha * 1.15).clamp(0.18, 0.85)),
            offset: Vector::new(0.0, 8.0),
            blur_radius: (self.shadow_blur * 1.2).max(12.0),
        }
    }

    pub fn modal_shadow(&self) -> Shadow {
        Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, (self.shadow_alpha * 1.5).clamp(0.32, 0.85)),
            offset: Vector::new(0.0, 12.0),
            blur_radius: 28.0,
        }
    }

    pub fn glow_shadow(&self, color: Color, strength: f32) -> Shadow {
        let s = (strength * self.glow_strength.max(0.2)).clamp(0.0, 0.85);
        if s <= 0.01 {
            return Shadow::default();
        }
        Shadow {
            color: Color { a: s, ..color },
            offset: Vector::new(0.0, 0.0),
            blur_radius: 14.0,
        }
    }
}

/// Pluggable UI skin interface. Implement this trait in Rust or provide a JSON skin file
/// in `<config_dir>/skins/` to register new themes without modifying UI views.
pub trait UiSkin: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn category(&self) -> SkinStyleKind;
    fn tokens(&self) -> SkinTokens;

    fn preview_swatches(&self) -> [Color; 4] {
        let t = self.tokens();
        [t.bg_rail, t.bg_sidebar, t.bg_main, t.status_p2p]
    }

    #[allow(dead_code)]
    fn iced_theme(&self) -> Theme {
        let t = self.tokens();
        Theme::custom(
            self.name().to_string(),
            iced::theme::Palette {
                background: t.bg_window,
                text: t.text_primary,
                primary: t.brand_fill,
                success: t.status_p2p,
                warning: t.status_relay,
                danger: t.status_danger,
            },
        )
    }
}

// ---------------------------------------------------------------------------
// 5 Built-in Flagship Skins
// ---------------------------------------------------------------------------

const fn hex_rgb(rgb: u32) -> Color {
    Color::from_rgb(
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
    )
}

const fn rgba8(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a)
}

pub fn obsidian_tokens() -> SkinTokens {
    SkinTokens {
        bg_window: hex_rgb(0x0B0D11),
        bg_titlebar: hex_rgb(0x0C0E12),
        bg_rail: hex_rgb(0x0C0E12),
        bg_sidebar: hex_rgb(0x13161C),
        bg_main: hex_rgb(0x181B22),
        bg_surface: hex_rgb(0x20242E),
        bg_elevated: hex_rgb(0x282D39),
        bg_recessed: hex_rgb(0x11141A),
        bg_input: hex_rgb(0x101319),
        bg_popover: rgba8(16, 19, 25, 0.96),
        bg_button: hex_rgb(0x2D3341),

        line_divider: rgba8(255, 255, 255, 0.06),
        border_subtle: rgba8(255, 255, 255, 0.07),
        border_strong: rgba8(255, 255, 255, 0.14),
        window_border: rgba8(255, 255, 255, 0.10),
        opacity_hover: rgba8(255, 255, 255, 0.045),
        opacity_active: rgba8(255, 255, 255, 0.09),

        text_primary: hex_rgb(0xF5F7FA),
        text_secondary: hex_rgb(0xB8C0CC),
        text_muted: hex_rgb(0x7B8494),
        text_disabled: hex_rgb(0x49505C),

        brand_fill: hex_rgb(0x279A6B),
        brand_grad_start: hex_rgb(0x4CC38A),
        brand_grad_mid: hex_rgb(0x279A6B),
        brand_grad_end: hex_rgb(0x1F6E8C),
        brand_glow: hex_rgb(0x3ECF8E),
        accent_sfu: hex_rgb(0x4CA6FF),
        accent_sfu_soft: rgba8(76, 166, 255, 0.14),
        status_p2p: hex_rgb(0x4FD68D),
        status_p2p_soft: rgba8(79, 214, 141, 0.14),
        status_relay: hex_rgb(0xF5B546),
        status_relay_soft: rgba8(245, 181, 70, 0.14),
        status_danger: hex_rgb(0xF4606A),
        status_danger_fill: hex_rgb(0xD9434E),
        status_danger_soft: rgba8(244, 96, 106, 0.15),

        radius_xs: 4.0,
        radius_sm: 6.0,
        radius_md: 8.0,
        radius_lg: 10.0,
        radius_island: 10.0,
        border_width: 1.0,
        shadow_alpha: 0.34,
        shadow_blur: 14.0,
        glow_strength: 0.18,
        floating_island: true,
        island_gap: 6.0,
        rail_idle_radius: 14.0,
        rail_active_radius: 10.0,
        dock_card_elevated: true,
    }
}

pub fn gaming_pulse_tokens() -> SkinTokens {
    SkinTokens {
        bg_window: hex_rgb(0x0D0F15),
        bg_titlebar: hex_rgb(0x101218),
        bg_rail: hex_rgb(0x101218),
        bg_sidebar: hex_rgb(0x171A23),
        bg_main: hex_rgb(0x1E222D),
        bg_surface: hex_rgb(0x272C3A),
        bg_elevated: hex_rgb(0x31384A),
        bg_recessed: hex_rgb(0x141720),
        bg_input: hex_rgb(0x12151E),
        bg_popover: rgba8(18, 21, 30, 0.97),
        bg_button: hex_rgb(0x394156),

        line_divider: rgba8(255, 255, 255, 0.08),
        border_subtle: rgba8(255, 255, 255, 0.09),
        border_strong: rgba8(120, 232, 168, 0.28),
        window_border: rgba8(120, 232, 168, 0.16),
        opacity_hover: rgba8(255, 255, 255, 0.06),
        opacity_active: rgba8(102, 230, 154, 0.14),

        text_primary: hex_rgb(0xFFFFFF),
        text_secondary: hex_rgb(0xD2D8E6),
        text_muted: hex_rgb(0x8D97AE),
        text_disabled: hex_rgb(0x525B70),

        brand_fill: hex_rgb(0x22B573),
        brand_grad_start: hex_rgb(0x74F29B),
        brand_grad_mid: hex_rgb(0x26C485),
        brand_grad_end: hex_rgb(0x1A90D9),
        brand_glow: hex_rgb(0x5BF095),
        accent_sfu: hex_rgb(0x52B7FF),
        accent_sfu_soft: rgba8(82, 183, 255, 0.18),
        status_p2p: hex_rgb(0x63EB8A),
        status_p2p_soft: rgba8(99, 235, 138, 0.18),
        status_relay: hex_rgb(0xFFBC2E),
        status_relay_soft: rgba8(255, 188, 46, 0.18),
        status_danger: hex_rgb(0xFF5C6B),
        status_danger_fill: hex_rgb(0xE03E4F),
        status_danger_soft: rgba8(255, 92, 107, 0.19),

        radius_xs: 6.0,
        radius_sm: 9.0,
        radius_md: 12.0,
        radius_lg: 14.0,
        radius_island: 16.0,
        border_width: 1.0,
        shadow_alpha: 0.42,
        shadow_blur: 18.0,
        glow_strength: 0.45,
        floating_island: true,
        island_gap: 8.0,
        rail_idle_radius: 21.0,
        rail_active_radius: 12.0,
        dock_card_elevated: true,
    }
}

pub fn oled_tokens() -> SkinTokens {
    SkinTokens {
        bg_window: hex_rgb(0x000000),
        bg_titlebar: hex_rgb(0x000000),
        bg_rail: hex_rgb(0x000000),
        bg_sidebar: hex_rgb(0x07080B),
        bg_main: hex_rgb(0x0D0F14),
        bg_surface: hex_rgb(0x161922),
        bg_elevated: hex_rgb(0x1F2430),
        bg_recessed: hex_rgb(0x050608),
        bg_input: hex_rgb(0x080A0E),
        bg_popover: rgba8(6, 7, 10, 0.98),
        bg_button: hex_rgb(0x252B39),

        line_divider: rgba8(255, 255, 255, 0.09),
        border_subtle: rgba8(255, 255, 255, 0.10),
        border_strong: rgba8(255, 255, 255, 0.20),
        window_border: rgba8(255, 255, 255, 0.14),
        opacity_hover: rgba8(255, 255, 255, 0.055),
        opacity_active: rgba8(255, 255, 255, 0.11),

        shadow_alpha: 0.55,
        shadow_blur: 16.0,
        glow_strength: 0.24,
        ..obsidian_tokens()
    }
}

pub fn midnight_tokens() -> SkinTokens {
    SkinTokens {
        bg_window: hex_rgb(0x070C17),
        bg_titlebar: hex_rgb(0x090E1A),
        bg_rail: hex_rgb(0x090E1A),
        bg_sidebar: hex_rgb(0x101829),
        bg_main: hex_rgb(0x151F33),
        bg_surface: hex_rgb(0x1D2A44),
        bg_elevated: hex_rgb(0x263656),
        bg_recessed: hex_rgb(0x0C1322),
        bg_input: hex_rgb(0x0B1220),
        bg_popover: rgba8(11, 18, 32, 0.97),
        bg_button: hex_rgb(0x2E4166),

        line_divider: rgba8(148, 184, 255, 0.09),
        border_subtle: rgba8(148, 184, 255, 0.11),
        border_strong: rgba8(148, 184, 255, 0.22),
        window_border: rgba8(148, 184, 255, 0.16),
        opacity_hover: rgba8(148, 184, 255, 0.07),
        opacity_active: rgba8(79, 168, 255, 0.15),

        text_primary: hex_rgb(0xF0F5FF),
        text_secondary: hex_rgb(0xBCC9E0),
        text_muted: hex_rgb(0x7B8EAD),
        text_disabled: hex_rgb(0x475570),

        brand_fill: hex_rgb(0x238E9B),
        brand_grad_start: hex_rgb(0x4EA8FF),
        brand_grad_mid: hex_rgb(0x2AA8B0),
        brand_grad_end: hex_rgb(0x208E68),
        brand_glow: hex_rgb(0x49C4D0),
        accent_sfu: hex_rgb(0x5EB2FF),
        accent_sfu_soft: rgba8(94, 178, 255, 0.16),
        status_p2p: hex_rgb(0x49E0A4),
        status_p2p_soft: rgba8(73, 224, 164, 0.15),
        status_relay: hex_rgb(0xF8BD4B),
        status_relay_soft: rgba8(248, 189, 75, 0.15),
        status_danger: hex_rgb(0xF76878),
        status_danger_fill: hex_rgb(0xD84457),
        status_danger_soft: rgba8(247, 104, 120, 0.16),

        radius_xs: 4.0,
        radius_sm: 6.0,
        radius_md: 9.0,
        radius_lg: 11.0,
        radius_island: 12.0,
        border_width: 1.0,
        shadow_alpha: 0.40,
        shadow_blur: 16.0,
        glow_strength: 0.28,
        floating_island: true,
        island_gap: 6.0,
        rail_idle_radius: 16.0,
        rail_active_radius: 10.0,
        dock_card_elevated: true,
    }
}

pub fn classic_graphite_tokens() -> SkinTokens {
    SkinTokens {
        bg_window: hex_rgb(0x1A1C1F),
        bg_titlebar: hex_rgb(0x1A1C1F),
        bg_rail: hex_rgb(0x1A1C1F),
        bg_sidebar: hex_rgb(0x2E3137),
        bg_main: hex_rgb(0x36393E),
        bg_surface: hex_rgb(0x3B3F47),
        bg_elevated: hex_rgb(0x464B55),
        bg_recessed: hex_rgb(0x292B2F),
        bg_input: hex_rgb(0x1F2225),
        bg_popover: rgba8(15, 18, 20, 0.96),
        bg_button: hex_rgb(0x4F545C),

        line_divider: hex_rgb(0x303237),
        border_subtle: hex_rgb(0x3E414B),
        border_strong: hex_rgb(0x4F545C),
        window_border: hex_rgb(0x3E414B),
        opacity_hover: rgba8(255, 255, 255, 0.04),
        opacity_active: rgba8(255, 255, 255, 0.08),

        text_primary: hex_rgb(0xFFFFFF),
        text_secondary: hex_rgb(0xD2D3D7),
        text_muted: hex_rgb(0x8B8D94),
        text_disabled: hex_rgb(0x55565A),

        brand_fill: hex_rgb(0x2D7D46),
        brand_grad_start: hex_rgb(0x87A96D),
        brand_grad_mid: hex_rgb(0x409B72),
        brand_grad_end: hex_rgb(0x286E81),
        brand_glow: hex_rgb(0x7DD95E),
        accent_sfu: hex_rgb(0x4AA3E8),
        accent_sfu_soft: hex_rgb(0x233747),
        status_p2p: hex_rgb(0x7DD95E),
        status_p2p_soft: hex_rgb(0x253A2B),
        status_relay: hex_rgb(0xFFB40A),
        status_relay_soft: hex_rgb(0x3F351E),
        status_danger: hex_rgb(0xF64E54),
        status_danger_fill: hex_rgb(0xD83C3F),
        status_danger_soft: hex_rgb(0x42282B),

        radius_xs: 4.0,
        radius_sm: 6.0,
        radius_md: 8.0,
        radius_lg: 10.0,
        radius_island: 0.0,
        border_width: 1.0,
        shadow_alpha: 0.28,
        shadow_blur: 10.0,
        glow_strength: 0.12,
        floating_island: false,
        island_gap: 0.0,
        rail_idle_radius: 10.0,
        rail_active_radius: 8.0,
        dock_card_elevated: false,
    }
}

struct BuiltinSkin {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    category: SkinStyleKind,
    tokens_fn: fn() -> SkinTokens,
}

impl UiSkin for BuiltinSkin {
    fn id(&self) -> &str {
        self.id
    }
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.description
    }
    fn category(&self) -> SkinStyleKind {
        self.category
    }
    fn tokens(&self) -> SkinTokens {
        (self.tokens_fn)()
    }
}

// ---------------------------------------------------------------------------
// JSON Custom Skin Loader & Registry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JsonSkinColors {
    pub bg_window: Option<String>,
    pub bg_titlebar: Option<String>,
    pub bg_rail: Option<String>,
    pub bg_sidebar: Option<String>,
    pub bg_main: Option<String>,
    pub bg_surface: Option<String>,
    pub bg_elevated: Option<String>,
    pub bg_recessed: Option<String>,
    pub bg_input: Option<String>,
    pub bg_popover: Option<String>,
    pub bg_button: Option<String>,
    pub line_divider: Option<String>,
    pub border_subtle: Option<String>,
    pub border_strong: Option<String>,
    pub window_border: Option<String>,
    pub opacity_hover: Option<String>,
    pub opacity_active: Option<String>,
    pub text_primary: Option<String>,
    pub text_secondary: Option<String>,
    pub text_muted: Option<String>,
    pub text_disabled: Option<String>,
    pub brand_fill: Option<String>,
    pub brand_grad_start: Option<String>,
    pub brand_grad_mid: Option<String>,
    pub brand_grad_end: Option<String>,
    pub brand_glow: Option<String>,
    pub accent_sfu: Option<String>,
    pub accent_sfu_soft: Option<String>,
    pub status_p2p: Option<String>,
    pub status_p2p_soft: Option<String>,
    pub status_relay: Option<String>,
    pub status_relay_soft: Option<String>,
    pub status_danger: Option<String>,
    pub status_danger_fill: Option<String>,
    pub status_danger_soft: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JsonSkinMetrics {
    pub radius_xs: Option<f32>,
    pub radius_sm: Option<f32>,
    pub radius_md: Option<f32>,
    pub radius_lg: Option<f32>,
    pub radius_island: Option<f32>,
    pub border_width: Option<f32>,
    pub shadow_alpha: Option<f32>,
    pub shadow_blur: Option<f32>,
    pub glow_strength: Option<f32>,
    pub floating_island: Option<bool>,
    pub island_gap: Option<f32>,
    pub rail_idle_radius: Option<f32>,
    pub rail_active_radius: Option<f32>,
    pub dock_card_elevated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonSkinFile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_custom_kind")]
    pub category: SkinStyleKind,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub colors: JsonSkinColors,
    #[serde(default)]
    pub metrics: JsonSkinMetrics,
}

fn default_custom_kind() -> SkinStyleKind {
    SkinStyleKind::Custom
}

pub fn parse_hex_color(input: &str) -> Option<Color> {
    let s = input.trim().strip_prefix('#')?;
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some(Color::from_rgb8(r, g, b))
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            let a = u8::from_str_radix(&s[6..8], 16).ok()?;
            Some(Color::from_rgba8(r, g, b, a as f32 / 255.0))
        }
        _ => None,
    }
}

pub fn color_to_hex(c: Color) -> String {
    let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = (c.a.clamp(0.0, 1.0) * 255.0).round() as u8;
    if a == 255 {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    }
}

fn apply_color(dst: &mut Color, opt: &Option<String>) {
    if let Some(raw) = opt {
        if let Some(parsed) = parse_hex_color(raw) {
            *dst = parsed;
        }
    }
}

pub struct JsonSkin {
    id: String,
    name: String,
    description: String,
    category: SkinStyleKind,
    tokens: SkinTokens,
}

impl JsonSkin {
    pub fn from_file(spec: JsonSkinFile, base_tokens: SkinTokens) -> Self {
        let mut t = base_tokens;
        let col = &spec.colors;
        apply_color(&mut t.bg_window, &col.bg_window);
        apply_color(&mut t.bg_titlebar, &col.bg_titlebar);
        apply_color(&mut t.bg_rail, &col.bg_rail);
        apply_color(&mut t.bg_sidebar, &col.bg_sidebar);
        apply_color(&mut t.bg_main, &col.bg_main);
        apply_color(&mut t.bg_surface, &col.bg_surface);
        apply_color(&mut t.bg_elevated, &col.bg_elevated);
        apply_color(&mut t.bg_recessed, &col.bg_recessed);
        apply_color(&mut t.bg_input, &col.bg_input);
        apply_color(&mut t.bg_popover, &col.bg_popover);
        apply_color(&mut t.bg_button, &col.bg_button);
        apply_color(&mut t.line_divider, &col.line_divider);
        apply_color(&mut t.border_subtle, &col.border_subtle);
        apply_color(&mut t.border_strong, &col.border_strong);
        apply_color(&mut t.window_border, &col.window_border);
        apply_color(&mut t.opacity_hover, &col.opacity_hover);
        apply_color(&mut t.opacity_active, &col.opacity_active);
        apply_color(&mut t.text_primary, &col.text_primary);
        apply_color(&mut t.text_secondary, &col.text_secondary);
        apply_color(&mut t.text_muted, &col.text_muted);
        apply_color(&mut t.text_disabled, &col.text_disabled);
        apply_color(&mut t.brand_fill, &col.brand_fill);
        apply_color(&mut t.brand_grad_start, &col.brand_grad_start);
        apply_color(&mut t.brand_grad_mid, &col.brand_grad_mid);
        apply_color(&mut t.brand_grad_end, &col.brand_grad_end);
        apply_color(&mut t.brand_glow, &col.brand_glow);
        apply_color(&mut t.accent_sfu, &col.accent_sfu);
        apply_color(&mut t.accent_sfu_soft, &col.accent_sfu_soft);
        apply_color(&mut t.status_p2p, &col.status_p2p);
        apply_color(&mut t.status_p2p_soft, &col.status_p2p_soft);
        apply_color(&mut t.status_relay, &col.status_relay);
        apply_color(&mut t.status_relay_soft, &col.status_relay_soft);
        apply_color(&mut t.status_danger, &col.status_danger);
        apply_color(&mut t.status_danger_fill, &col.status_danger_fill);
        apply_color(&mut t.status_danger_soft, &col.status_danger_soft);

        let m = &spec.metrics;
        if let Some(v) = m.radius_xs {
            t.radius_xs = v.clamp(0.0, 24.0);
        }
        if let Some(v) = m.radius_sm {
            t.radius_sm = v.clamp(0.0, 24.0);
        }
        if let Some(v) = m.radius_md {
            t.radius_md = v.clamp(0.0, 28.0);
        }
        if let Some(v) = m.radius_lg {
            t.radius_lg = v.clamp(0.0, 32.0);
        }
        if let Some(v) = m.radius_island {
            t.radius_island = v.clamp(0.0, 32.0);
        }
        if let Some(v) = m.border_width {
            t.border_width = v.clamp(0.0, 3.0);
        }
        if let Some(v) = m.shadow_alpha {
            t.shadow_alpha = v.clamp(0.0, 0.9);
        }
        if let Some(v) = m.shadow_blur {
            t.shadow_blur = v.clamp(0.0, 48.0);
        }
        if let Some(v) = m.glow_strength {
            t.glow_strength = v.clamp(0.0, 1.0);
        }
        if let Some(v) = m.floating_island {
            t.floating_island = v;
        }
        if let Some(v) = m.island_gap {
            t.island_gap = v.clamp(0.0, 16.0);
        }
        if let Some(v) = m.rail_idle_radius {
            t.rail_idle_radius = v.clamp(4.0, 24.0);
        }
        if let Some(v) = m.rail_active_radius {
            t.rail_active_radius = v.clamp(4.0, 24.0);
        }
        if let Some(v) = m.dock_card_elevated {
            t.dock_card_elevated = v;
        }

        let desc = if spec.description.trim().is_empty() {
            "本地自定义 JSON 皮肤".to_string()
        } else {
            spec.description
        };
        Self {
            id: spec.id,
            name: spec.name,
            description: desc,
            category: spec.category,
            tokens: t,
        }
    }
}

impl UiSkin for JsonSkin {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn category(&self) -> SkinStyleKind {
        self.category
    }
    fn tokens(&self) -> SkinTokens {
        self.tokens
    }
}

pub const DEFAULT_SKIN_ID: &str = "minimal-obsidian";

pub struct SkinRegistry {
    skins: Vec<Box<dyn UiSkin>>,
}

impl SkinRegistry {
    pub fn with_builtins() -> Self {
        let skins: Vec<Box<dyn UiSkin>> = vec![
            Box::new(BuiltinSkin {
                id: "minimal-obsidian",
                name: "Obsidian 极简暗黑",
                description: "Linear / Raycast 灵感：深炭黑底色、克制发丝线与柔和阴影。",
                category: SkinStyleKind::Minimal,
                tokens_fn: obsidian_tokens,
            }),
            Box::new(BuiltinSkin {
                id: "gaming-pulse",
                name: "Pulse 电竞语聊",
                description: "Discord 2025 / 黑盒语音灵感：圆润浮岛、高对比光晕与灵动图标变形。",
                category: SkinStyleKind::Gaming,
                tokens_fn: gaming_pulse_tokens,
            }),
            Box::new(BuiltinSkin {
                id: "minimal-oled",
                name: "Void 纯黑 OLED",
                description: "极致纯粹的纯黑层次，为 OLED 显示器与夜间开黑打造。",
                category: SkinStyleKind::Minimal,
                tokens_fn: oled_tokens,
            }),
            Box::new(BuiltinSkin {
                id: "minimal-midnight",
                name: "Midnight 午夜蓝",
                description: "低饱和午夜藏蓝与青碧渐变，柔和护眼、层次通透。",
                category: SkinStyleKind::Minimal,
                tokens_fn: midnight_tokens,
            }),
            Box::new(BuiltinSkin {
                id: "classic-graphite",
                name: "Classic 石墨灰",
                description: "保留 RushHush 原版中性石墨灰配色，搭配全新现代化外壳。",
                category: SkinStyleKind::Classic,
                tokens_fn: classic_graphite_tokens,
            }),
        ];
        Self { skins }
    }

    pub fn load_all(skins_dir: &Path) -> Self {
        let mut reg = Self::with_builtins();
        let Ok(entries) = fs::read_dir(skins_dir) else {
            return reg;
        };
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|s| s.to_str())
                    .map(|ext| ext.eq_ignore_ascii_case("json"))
                    .unwrap_or(false)
            })
            .collect();
        paths.sort();

        for path in paths {
            match fs::read_to_string(&path) {
                Ok(raw) => match serde_json::from_str::<JsonSkinFile>(&raw) {
                    Ok(spec) if !spec.id.trim().is_empty() && !spec.name.trim().is_empty() => {
                        let base_tokens = spec
                            .base
                            .as_deref()
                            .map(|b| reg.resolve(b).tokens())
                            .unwrap_or_else(obsidian_tokens);
                        let id = spec.id.trim().to_string();
                        // Allow custom skin files to replace existing custom IDs, never break lookup.
                        let skin = Box::new(JsonSkin::from_file(spec, base_tokens));
                        if let Some(pos) = reg.skins.iter().position(|s| s.id() == id) {
                            // Do not override built-ins silently; suffix id would confuse users, so skip built-in collisions.
                            if pos >= 5 {
                                reg.skins[pos] = skin;
                            }
                        } else {
                            reg.skins.push(skin);
                        }
                    }
                    Ok(_) => {
                        eprintln!("[ui_theme] skipped skin missing id/name: {}", path.display());
                    }
                    Err(e) => {
                        eprintln!("[ui_theme] failed to parse skin {}: {e}", path.display());
                    }
                },
                Err(e) => {
                    eprintln!("[ui_theme] failed to read skin {}: {e}", path.display());
                }
            }
        }
        reg
    }

    pub fn list(&self) -> &[Box<dyn UiSkin>] {
        &self.skins
    }

    pub fn resolve(&self, id: &str) -> &dyn UiSkin {
        self.skins
            .iter()
            .find(|s| s.id() == id)
            .map(|s| s.as_ref())
            .unwrap_or_else(|| self.skins[0].as_ref())
    }

    pub fn next_id(&self, current_id: &str) -> String {
        if self.skins.is_empty() {
            return DEFAULT_SKIN_ID.to_string();
        }
        let idx = self
            .skins
            .iter()
            .position(|s| s.id() == current_id)
            .map(|i| (i + 1) % self.skins.len())
            .unwrap_or(0);
        self.skins[idx].id().to_string()
    }

    pub fn custom_count(&self) -> usize {
        self.skins.len().saturating_sub(5)
    }

    pub fn export_template(skin: &dyn UiSkin, dest: &Path) -> Result<(), String> {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| format!("创建皮肤目录失败: {e}"))?;
            }
        }
        let t = skin.tokens();
        let file = JsonSkinFile {
            id: "my-custom-skin".to_string(),
            name: format!("{}（自定义副本）", skin.name()),
            description: "编辑颜色十六进制值与圆角/阴影参数，回到客户端点击「重新扫描皮肤」即可生效。"
                .to_string(),
            category: SkinStyleKind::Custom,
            base: Some(skin.id().to_string()),
            colors: JsonSkinColors {
                bg_window: Some(color_to_hex(t.bg_window)),
                bg_titlebar: Some(color_to_hex(t.bg_titlebar)),
                bg_rail: Some(color_to_hex(t.bg_rail)),
                bg_sidebar: Some(color_to_hex(t.bg_sidebar)),
                bg_main: Some(color_to_hex(t.bg_main)),
                bg_surface: Some(color_to_hex(t.bg_surface)),
                bg_elevated: Some(color_to_hex(t.bg_elevated)),
                bg_recessed: Some(color_to_hex(t.bg_recessed)),
                bg_input: Some(color_to_hex(t.bg_input)),
                bg_popover: Some(color_to_hex(t.bg_popover)),
                bg_button: Some(color_to_hex(t.bg_button)),
                line_divider: Some(color_to_hex(t.line_divider)),
                border_subtle: Some(color_to_hex(t.border_subtle)),
                border_strong: Some(color_to_hex(t.border_strong)),
                window_border: Some(color_to_hex(t.window_border)),
                opacity_hover: Some(color_to_hex(t.opacity_hover)),
                opacity_active: Some(color_to_hex(t.opacity_active)),
                text_primary: Some(color_to_hex(t.text_primary)),
                text_secondary: Some(color_to_hex(t.text_secondary)),
                text_muted: Some(color_to_hex(t.text_muted)),
                text_disabled: Some(color_to_hex(t.text_disabled)),
                brand_fill: Some(color_to_hex(t.brand_fill)),
                brand_grad_start: Some(color_to_hex(t.brand_grad_start)),
                brand_grad_mid: Some(color_to_hex(t.brand_grad_mid)),
                brand_grad_end: Some(color_to_hex(t.brand_grad_end)),
                brand_glow: Some(color_to_hex(t.brand_glow)),
                accent_sfu: Some(color_to_hex(t.accent_sfu)),
                accent_sfu_soft: Some(color_to_hex(t.accent_sfu_soft)),
                status_p2p: Some(color_to_hex(t.status_p2p)),
                status_p2p_soft: Some(color_to_hex(t.status_p2p_soft)),
                status_relay: Some(color_to_hex(t.status_relay)),
                status_relay_soft: Some(color_to_hex(t.status_relay_soft)),
                status_danger: Some(color_to_hex(t.status_danger)),
                status_danger_fill: Some(color_to_hex(t.status_danger_fill)),
                status_danger_soft: Some(color_to_hex(t.status_danger_soft)),
            },
            metrics: JsonSkinMetrics {
                radius_xs: Some(t.radius_xs),
                radius_sm: Some(t.radius_sm),
                radius_md: Some(t.radius_md),
                radius_lg: Some(t.radius_lg),
                radius_island: Some(t.radius_island),
                border_width: Some(t.border_width),
                shadow_alpha: Some(t.shadow_alpha),
                shadow_blur: Some(t.shadow_blur),
                glow_strength: Some(t.glow_strength),
                floating_island: Some(t.floating_island),
                island_gap: Some(t.island_gap),
                rail_idle_radius: Some(t.rail_idle_radius),
                rail_active_radius: Some(t.rail_active_radius),
                dock_card_elevated: Some(t.dock_card_elevated),
            },
        };
        let json = serde_json::to_string_pretty(&file).map_err(|e| format!("序列化失败: {e}"))?;
        fs::write(dest, json).map_err(|e| format!("写入模板文件失败: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Global Active Skin Store
// ---------------------------------------------------------------------------

static ACTIVE_SKIN: OnceLock<RwLock<SkinTokens>> = OnceLock::new();
static COMPACT_DENSITY: AtomicBool = AtomicBool::new(false);

fn active_lock() -> &'static RwLock<SkinTokens> {
    ACTIVE_SKIN.get_or_init(|| RwLock::new(obsidian_tokens()))
}

pub fn set_active_skin(tokens: SkinTokens) {
    if let Ok(mut guard) = active_lock().write() {
        *guard = tokens;
    }
}

/// Snapshot of the currently active skin tokens (`Copy`, zero allocation).
pub fn c() -> SkinTokens {
    active_lock()
        .read()
        .map(|g| *g)
        .unwrap_or_else(|_| obsidian_tokens())
}

pub fn set_compact(compact: bool) {
    COMPACT_DENSITY.store(compact, Ordering::Relaxed);
}

#[allow(dead_code)]
pub fn is_compact() -> bool {
    COMPACT_DENSITY.load(Ordering::Relaxed)
}

/// Scales spacing/padding down subtly when compact density is enabled.
#[allow(dead_code)]
pub fn pad(v: f32) -> f32 {
    if is_compact() {
        (v * 0.78).round().max(1.0)
    } else {
        v
    }
}

pub fn app_theme() -> Theme {
    let t = c();
    Theme::custom(
        "RushHushActive",
        iced::theme::Palette {
            background: t.bg_window,
            text: t.text_primary,
            primary: t.brand_fill,
            success: t.status_p2p,
            warning: t.status_relay,
            danger: t.status_danger,
        },
    )
}

pub fn overlay_theme() -> Theme {
    Theme::custom(
        "RushHushOverlay",
        iced::theme::Palette {
            background: Color::TRANSPARENT,
            ..iced::theme::Palette::DARK
        },
    )
}

// ---------------------------------------------------------------------------
// Gradients
// ---------------------------------------------------------------------------

pub fn brand_gradient(alpha: f32, shift: f32) -> Gradient {
    let t = c();
    let tweak = |col: Color| Color {
        r: (col.r + shift).clamp(0.0, 1.0),
        g: (col.g + shift).clamp(0.0, 1.0),
        b: (col.b + shift).clamp(0.0, 1.0),
        a: col.a * alpha,
    };
    Gradient::Linear(
        Linear::new(Radians(FRAC_PI_2))
            .add_stop(0.0, tweak(t.brand_grad_start))
            .add_stop(0.55, tweak(t.brand_grad_mid))
            .add_stop(1.0, tweak(t.brand_grad_end)),
    )
}

pub fn hero_gradient() -> Gradient {
    let t = c();
    let top = Color {
        r: (t.bg_sidebar.r + t.brand_fill.r * 0.14).clamp(0.0, 1.0),
        g: (t.bg_sidebar.g + t.brand_fill.g * 0.18).clamp(0.0, 1.0),
        b: (t.bg_sidebar.b + t.accent_sfu.b * 0.16).clamp(0.0, 1.0),
        a: 1.0,
    };
    Gradient::Linear(
        Linear::new(Radians(FRAC_PI_2 * 1.4))
            .add_stop(0.0, top)
            .add_stop(0.55, t.bg_sidebar)
            .add_stop(1.0, t.bg_rail),
    )
}

/// Deterministic soft avatar gradient chosen from a stable seed (`user_id` or `display_name`).
pub fn avatar_gradient(seed: &str) -> Gradient {
    const PAIRS: [(u32, u32); 6] = [
        (0x3B82F6, 0x06B6D4), // sky -> cyan
        (0x10B981, 0x0EA5E9), // emerald -> sky
        (0x8B5CF6, 0xEC4899), // violet -> pink
        (0xF59E0B, 0xEF4444), // amber -> red
        (0x14B8A6, 0x22C55E), // teal -> green
        (0x6366F1, 0x38BDF8), // indigo -> light blue
    ];
    let mut hash: u32 = 2166136261;
    for b in seed.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let (a, b) = PAIRS[(hash as usize) % PAIRS.len()];
    Gradient::Linear(
        Linear::new(Radians(FRAC_PI_2 * 0.85))
            .add_stop(0.0, hex_rgb(a))
            .add_stop(1.0, hex_rgb(b)),
    )
}

// ---------------------------------------------------------------------------
// Container Styles
// ---------------------------------------------------------------------------

pub fn transparent_panel() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::TRANSPARENT)),
        text_color: Some(c().text_primary),
        ..Default::default()
    }
}

pub fn overlay_unlocked_frame() -> impl Fn(&Theme) -> container::Style {
    move |_| {
        let t = c();
        container::Style {
            background: Some(Background::Color(Color::from_rgba(0.04, 0.05, 0.07, 0.22))),
            text_color: Some(t.text_primary),
            border: Border {
                color: Color { a: 0.45, ..t.status_p2p },
                width: 1.0,
                radius: t.radius_lg.into(),
            },
            ..Default::default()
        }
    }
}

pub fn overlay_drag_bar() -> impl Fn(&Theme) -> container::Style {
    move |_| {
        let t = c();
        container::Style {
            background: Some(Background::Color(Color::from_rgba(0.05, 0.06, 0.09, 0.92))),
            text_color: Some(t.text_primary),
            border: Border {
                color: t.border_subtle,
                width: 1.0,
                radius: t.radius_sm.into(),
            },
            shadow: t.subtle_shadow(),
            ..Default::default()
        }
    }
}

pub fn panel(bg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        ..Default::default()
    }
}

pub fn panel_top_left_rounded(bg: Color, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: Radius {
                top_left: radius,
                top_right: 0.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            },
        },
        ..Default::default()
    }
}

pub fn box_asymmetric_radius(
    bg: Color,
    border_color: Color,
    radius: Radius,
) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        border: Border {
            color: border_color,
            width: if border_color.a > 0.0 { 1.0 } else { 0.0 },
            radius,
        },
        ..Default::default()
    }
}

pub fn circle_fill(bg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn circle_border(bg: Color, border_color: Color, width: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        border: Border {
            color: border_color,
            width,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn card_style(border_color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        let t = c();
        container::Style {
            background: Some(Background::Color(t.bg_sidebar)),
            text_color: Some(t.text_primary),
            border: Border {
                color: border_color,
                width: t.border_width,
                radius: t.radius_md.into(),
            },
            ..Default::default()
        }
    }
}

#[allow(dead_code)]
pub fn card_elevated_style(border_color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        let t = c();
        container::Style {
            background: Some(Background::Color(t.bg_surface)),
            text_color: Some(t.text_primary),
            border: Border {
                color: border_color,
                width: t.border_width,
                radius: t.radius_md.into(),
            },
            shadow: t.subtle_shadow(),
            ..Default::default()
        }
    }
}

pub fn modal_style(_theme: &Theme) -> container::Style {
    let t = c();
    container::Style {
        background: Some(Background::Color(t.bg_sidebar)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: t.radius_lg.into(),
        },
        shadow: t.modal_shadow(),
        ..Default::default()
    }
}

pub fn popover_style(_theme: &Theme) -> container::Style {
    let t = c();
    container::Style {
        background: Some(Background::Color(t.bg_popover)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: t.radius_md.into(),
        },
        shadow: t.popover_shadow(),
        ..Default::default()
    }
}

pub fn tooltip_style(_theme: &Theme) -> container::Style {
    let t = c();
    container::Style {
        background: Some(Background::Color(t.bg_popover)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: t.radius_sm.into(),
        },
        shadow: t.subtle_shadow(),
        ..Default::default()
    }
}

pub fn box_style(bg: Color, border_color: Color, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(c().text_primary),
        border: Border {
            color: border_color,
            width: if border_color.a > 0.0 { 1.0 } else { 0.0 },
            radius: radius.into(),
        },
        ..Default::default()
    }
}

pub fn pill_style(bg: Color, fg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: Color { a: 0.28, ..fg },
            width: 1.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Button Styles
// ---------------------------------------------------------------------------

pub fn btn_primary(_theme: &Theme, status: button::Status) -> button::Style {
    let t = c();
    let (alpha, shift) = match status {
        button::Status::Hovered => (1.0, 0.06),
        button::Status::Pressed => (1.0, -0.07),
        button::Status::Disabled => (0.35, 0.0),
        button::Status::Active => (1.0, 0.0),
    };
    let shadow = if matches!(status, button::Status::Hovered) {
        t.glow_shadow(t.brand_glow, 0.35)
    } else {
        Shadow::default()
    };
    button::Style {
        background: Some(Background::Gradient(brand_gradient(alpha, shift))),
        text_color: if matches!(status, button::Status::Disabled) {
            Color::from_rgba(1.0, 1.0, 1.0, 0.65)
        } else {
            Color::WHITE
        },
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: t.radius_sm.into(),
        },
        shadow,
        ..Default::default()
    }
}

pub fn btn_p2p(theme: &Theme, status: button::Status) -> button::Style {
    btn_primary(theme, status)
}

pub fn btn_danger(_theme: &Theme, status: button::Status) -> button::Style {
    let t = c();
    let bg = match status {
        button::Status::Hovered => Color { a: 0.28, ..t.status_danger },
        button::Status::Pressed => Color { a: 0.40, ..t.status_danger },
        button::Status::Disabled => Color { a: 0.08, ..t.status_danger },
        button::Status::Active => t.status_danger_soft,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: t.status_danger,
        border: Border {
            color: Color { a: 0.50, ..t.status_danger },
            width: 1.0,
            radius: t.radius_sm.into(),
        },
        ..Default::default()
    }
}

pub fn btn_hangup(_theme: &Theme, status: button::Status) -> button::Style {
    let t = c();
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.96, 0.32, 0.37),
        button::Status::Pressed => Color::from_rgb(0.76, 0.19, 0.22),
        button::Status::Disabled => Color { a: 0.26, ..t.status_danger_fill },
        button::Status::Active => t.status_danger_fill,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: Color::WHITE,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: t.radius_sm.into(),
        },
        ..Default::default()
    }
}

pub fn btn_dock_icon(
    active: bool,
    danger: bool,
    hovered_pop: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = if danger {
            match status {
                button::Status::Hovered => Color { a: 0.30, ..t.status_danger },
                _ => t.status_danger_soft,
            }
        } else if active {
            match status {
                button::Status::Hovered => Color { a: 0.26, ..t.status_p2p },
                _ => t.status_p2p_soft,
            }
        } else {
            match status {
                button::Status::Hovered => t.opacity_active,
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if danger {
            t.status_danger
        } else if active {
            t.status_p2p
        } else {
            t.text_secondary
        };
        let border_color = if hovered_pop {
            Color::from_rgba(1.0, 1.0, 1.0, 0.45)
        } else if danger {
            Color { a: 0.55, ..t.status_danger }
        } else if active {
            Color { a: 0.28, ..t.status_p2p }
        } else {
            Color::TRANSPARENT
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_color,
                width: if hovered_pop || danger || active { 1.0 } else { 0.0 },
                radius: t.radius_sm.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_pop_row(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = match status {
            button::Status::Hovered => t.brand_fill,
            _ if active => t.opacity_active,
            _ => Color::TRANSPARENT,
        };
        let fg = match status {
            button::Status::Hovered => Color::WHITE,
            _ if active => t.text_primary,
            _ => t.text_secondary,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: t.radius_sm.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_secondary(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = if active {
            t.bg_elevated
        } else {
            match status {
                button::Status::Hovered => t.bg_elevated,
                button::Status::Pressed => t.bg_recessed,
                _ => t.bg_surface,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { t.text_primary } else { t.text_secondary },
            border: Border {
                color: if active {
                    Color { a: 0.68, ..t.status_p2p }
                } else {
                    t.border_subtle
                },
                width: 1.0,
                radius: t.radius_sm.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_channel(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = if active {
            t.opacity_active
        } else {
            match status {
                button::Status::Hovered => t.opacity_hover,
                _ => Color::TRANSPARENT,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { t.text_primary } else { t.text_secondary },
            border: Border {
                color: if active { t.border_subtle } else { Color::TRANSPARENT },
                width: if active && !t.floating_island { 0.0 } else if active { 0.75 } else { 0.0 },
                radius: t.radius_sm.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_titlebar_ctrl(danger: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = match status {
            button::Status::Hovered if danger => t.status_danger_fill,
            button::Status::Pressed if danger => Color::from_rgb(0.72, 0.16, 0.20),
            button::Status::Hovered => t.opacity_active,
            button::Status::Pressed => t.opacity_hover,
            _ => Color::TRANSPARENT,
        };
        let fg = match status {
            button::Status::Hovered | button::Status::Pressed if danger => Color::WHITE,
            button::Status::Hovered => t.text_primary,
            _ => t.text_muted,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border::default(),
            ..Default::default()
        }
    }
}

pub fn btn_card_select(
    active: bool,
    accent: Color,
    soft_bg: Color,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = if active {
            soft_bg
        } else {
            match status {
                button::Status::Hovered => t.opacity_hover,
                _ => t.bg_recessed,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { t.text_primary } else { t.text_secondary },
            border: Border {
                color: if active { accent } else { t.border_subtle },
                width: if active { 1.5 } else { 1.0 },
                radius: t.radius_md.into(),
            },
            shadow: if active {
                t.glow_shadow(accent, 0.22)
            } else {
                Shadow::default()
            },
            ..Default::default()
        }
    }
}

pub fn btn_nav_tab(active: bool, danger: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let bg = if danger {
            match status {
                button::Status::Hovered => Color { a: 0.24, ..t.status_danger },
                _ => t.status_danger_soft,
            }
        } else if active {
            t.opacity_active
        } else {
            match status {
                button::Status::Hovered => t.opacity_hover,
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if danger {
            t.status_danger
        } else if active {
            t.text_primary
        } else {
            t.text_secondary
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: if active && !danger {
                    t.border_subtle
                } else {
                    Color::TRANSPARENT
                },
                width: if active && !danger { 1.0 } else { 0.0 },
                radius: t.radius_sm.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_switch(on: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, _status| {
        let t = c();
        button::Style {
            background: Some(Background::Color(if on { t.brand_fill } else { t.border_strong })),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 999.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_rail_server(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let t = c();
        let background = if active {
            Some(Background::Gradient(brand_gradient(1.0, 0.0)))
        } else {
            Some(Background::Color(match status {
                button::Status::Hovered => t.bg_elevated,
                button::Status::Pressed => t.bg_button,
                _ => t.bg_surface,
            }))
        };
        let radius = if active || matches!(status, button::Status::Hovered) {
            t.rail_active_radius
        } else {
            t.rail_idle_radius
        };
        button::Style {
            background,
            text_color: if active { Color::WHITE } else { t.text_secondary },
            border: Border {
                color: if active {
                    Color { a: 0.25, ..t.brand_glow }
                } else {
                    Color::TRANSPARENT
                },
                width: if active { 1.0 } else { 0.0 },
                radius: radius.into(),
            },
            shadow: if active {
                t.glow_shadow(t.brand_glow, 0.30)
            } else {
                Shadow::default()
            },
            ..Default::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Input, Scrollable, Slider, Checkbox & PickList Styles
// ---------------------------------------------------------------------------

pub fn input_style(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let t = c();
    let border_color = match status {
        text_input::Status::Focused { .. } => t.status_p2p,
        text_input::Status::Hovered => t.border_strong,
        _ => t.border_subtle,
    };
    text_input::Style {
        background: Background::Color(t.bg_input),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: t.radius_sm.into(),
        },
        icon: t.text_muted,
        placeholder: t.text_muted,
        value: t.text_primary,
        selection: t.status_p2p_soft,
    }
}

pub fn input_borderless_style(_theme: &Theme, _status: text_input::Status) -> text_input::Style {
    let t = c();
    text_input::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border::default(),
        icon: t.text_muted,
        placeholder: t.text_muted,
        value: t.text_primary,
        selection: t.status_p2p_soft,
    }
}

pub fn scrollable_style(_theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let t = c();
    let (v_alpha, h_alpha) = match status {
        scrollable::Status::Active { .. } => (0.14, 0.14),
        scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered,
            is_horizontal_scrollbar_hovered,
            ..
        } => (
            if is_vertical_scrollbar_hovered { 0.42 } else { 0.24 },
            if is_horizontal_scrollbar_hovered { 0.42 } else { 0.24 },
        ),
        scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged,
            is_horizontal_scrollbar_dragged,
            ..
        } => (
            if is_vertical_scrollbar_dragged { 0.56 } else { 0.24 },
            if is_horizontal_scrollbar_dragged { 0.56 } else { 0.24 },
        ),
    };
    let make_rail = |alpha: f32| scrollable::Rail {
        background: None,
        border: Border::default(),
        scroller: scrollable::Scroller {
            background: Background::Color(Color::from_rgba(1.0, 1.0, 1.0, alpha)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 999.0.into(),
            },
        },
    };
    scrollable::Style {
        container: container::Style::default(),
        vertical_rail: make_rail(v_alpha),
        horizontal_rail: make_rail(h_alpha),
        gap: None,
        auto_scroll: scrollable::AutoScroll {
            background: Background::Color(t.bg_popover),
            border: Border {
                color: t.border_strong,
                width: 1.0,
                radius: 999.0.into(),
            },
            shadow: t.subtle_shadow(),
            icon: t.text_primary,
        },
    }
}

pub fn slider_style(_theme: &Theme, status: slider::Status) -> slider::Style {
    let t = c();
    let handle_r = match status {
        slider::Status::Dragged => 7.5,
        slider::Status::Hovered => 7.0,
        slider::Status::Active => 6.0,
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(t.brand_glow),
                Background::Color(t.border_subtle),
            ),
            width: 4.0,
            border: Border::default().rounded(2.0),
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: handle_r },
            background: Background::Color(t.text_primary),
            border_width: 2.0,
            border_color: t.brand_fill,
        },
    }
}

pub fn slider_disabled(_theme: &Theme, _status: slider::Status) -> slider::Style {
    let t = c();
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(t.border_subtle),
                Background::Color(t.bg_recessed),
            ),
            width: 4.0,
            border: Border::default().rounded(2.0),
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 6.0 },
            background: Background::Color(t.text_disabled),
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
        },
    }
}

pub fn thin_scrollbar() -> scrollable::Scrollbar {
    scrollable::Scrollbar::new()
        .width(6)
        .margin(2)
        .scroller_width(6)
        .spacing(8)
}

pub fn thin_h_scrollbar() -> scrollable::Scrollbar {
    scrollable::Scrollbar::new()
        .width(4)
        .margin(1)
        .scroller_width(4)
        .spacing(4)
}

pub fn dark_scrollable(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let mut style = scrollable_style(theme, status);
    let hide = |rail: &mut scrollable::Rail| {
        rail.background = None;
        rail.scroller.background = Background::Color(Color::TRANSPARENT);
    };
    match status {
        scrollable::Status::Active {
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
        }
        | scrollable::Status::Hovered {
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
            ..
        }
        | scrollable::Status::Dragged {
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
            ..
        } => {
            if is_vertical_scrollbar_disabled {
                hide(&mut style.vertical_rail);
            }
            if is_horizontal_scrollbar_disabled {
                hide(&mut style.horizontal_rail);
            }
        }
    }
    style
}

pub fn checkbox_style(_theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let t = c();
    let (bg, border_color, icon_color) = match status {
        checkbox::Status::Active { is_checked: true } => (t.brand_fill, t.brand_glow, Color::WHITE),
        checkbox::Status::Hovered { is_checked: true } => (t.brand_glow, t.brand_glow, Color::WHITE),
        checkbox::Status::Active { is_checked: false } => {
            (t.bg_input, t.border_strong, Color::TRANSPARENT)
        }
        checkbox::Status::Hovered { is_checked: false } => {
            (t.bg_surface, t.text_muted, Color::TRANSPARENT)
        }
        checkbox::Status::Disabled { is_checked } => (
            t.bg_recessed,
            t.border_subtle,
            if is_checked { t.text_disabled } else { Color::TRANSPARENT },
        ),
    };
    checkbox::Style {
        background: Background::Color(bg),
        icon_color,
        border: Border {
            color: border_color,
            width: 1.0,
            radius: t.radius_xs.into(),
        },
        text_color: Some(t.text_secondary),
    }
}

pub fn pick_list_style(_theme: &Theme, status: pick_list::Status) -> pick_list::Style {
    let t = c();
    let (bg, border_color) = match status {
        pick_list::Status::Opened { is_hovered: _ } => (t.bg_surface, t.status_p2p),
        pick_list::Status::Hovered => (t.bg_surface, t.border_strong),
        pick_list::Status::Active => (t.bg_input, t.border_subtle),
    };
    pick_list::Style {
        text_color: t.text_primary,
        placeholder_color: t.text_muted,
        handle_color: t.text_secondary,
        background: Background::Color(bg),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: t.radius_sm.into(),
        },
    }
}

pub fn menu_style(_theme: &Theme) -> menu::Style {
    let t = c();
    menu::Style {
        background: Background::Color(t.bg_popover),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: t.radius_md.into(),
        },
        text_color: t.text_secondary,
        selected_text_color: Color::WHITE,
        selected_background: Background::Color(t.brand_fill),
        shadow: t.popover_shadow(),
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_parsing_and_formatting() {
        let rgb = parse_hex_color("#1A2B3C").expect("6-digit hex");
        assert_eq!(color_to_hex(rgb), "#1A2B3C");

        let rgba = parse_hex_color("#11223380").expect("8-digit hex");
        assert!((rgba.a - (128.0 / 255.0)).abs() < 0.01);
        assert_eq!(color_to_hex(rgba), "#11223380");

        assert!(parse_hex_color("123456").is_none());
        assert!(parse_hex_color("#XYZ").is_none());
    }

    #[test]
    fn json_skin_inherits_base_and_overrides_fields() {
        let raw = r##"{
            "id": "custom-neon",
            "name": "Neon Test",
            "base": "gaming-pulse",
            "colors": {
                "bgMain": "#010203",
                "statusP2p": "#00FFAA"
            },
            "metrics": {
                "radiusIsland": 20.0,
                "floatingIsland": false
            }
        }"##;
        let spec: JsonSkinFile = serde_json::from_str(raw).expect("parse json skin");
        let base = gaming_pulse_tokens();
        let skin = JsonSkin::from_file(spec, base);
        let t = skin.tokens();
        assert_eq!(color_to_hex(t.bg_main), "#010203");
        assert_eq!(color_to_hex(t.status_p2p), "#00FFAA");
        // Unspecified fields stay inherited from gaming-pulse.
        assert_eq!(color_to_hex(t.bg_rail), color_to_hex(base.bg_rail));
        assert_eq!(t.radius_island, 20.0);
        assert!(!t.floating_island);
        assert_eq!(skin.category(), SkinStyleKind::Custom);
    }

    #[test]
    fn skin_registry_loads_custom_and_falls_back() {
        let dir = std::env::temp_dir().join(format!("rushhush-skins-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("test.json"),
            r##"{"id":"user-ember","name":"Ember","base":"minimal-oled","colors":{"brandFill":"#FF5500"}}"##,
        )
        .unwrap();
        fs::write(dir.join("broken.json"), "{not-json").unwrap();

        let reg = SkinRegistry::load_all(&dir);
        assert_eq!(reg.list().len(), 6);
        assert_eq!(reg.custom_count(), 1);
        assert_eq!(reg.resolve("user-ember").name(), "Ember");
        assert_eq!(color_to_hex(reg.resolve("user-ember").tokens().brand_fill), "#FF5500");
        assert_eq!(reg.resolve("non-existent").id(), DEFAULT_SKIN_ID);

        let exported = dir.join("exported.json");
        SkinRegistry::export_template(reg.resolve("gaming-pulse"), &exported).expect("export template");
        assert!(exported.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
