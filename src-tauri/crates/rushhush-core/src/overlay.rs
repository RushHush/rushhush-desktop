//! Native in-game overlay helpers: anchor layout, dynamic height calculation,
//! global combo hotkey polling (Win32 `GetAsyncKeyState`), and non-activating
//! topmost tool-window styling (`WS_EX_TOOLWINDOW` + optional `WS_EX_NOACTIVATE`).

use serde::{Deserialize, Serialize};

pub const OVERLAY_WIDTH: f32 = 248.0;
pub const OVERLAY_MARGIN: f32 = 24.0;
pub const OVERLAY_ROW_H: f32 = 29.0;
pub const OVERLAY_ROW_GAP: f32 = 5.0;
pub const OVERLAY_HEADER_H: f32 = 24.0;
pub const OVERLAY_BADGE_ROW_H: f32 = 22.0;
pub const OVERLAY_DRAG_BAR_H: f32 = 30.0;
pub const OVERLAY_PADDING: f32 = 6.0;
pub const OVERLAY_MIN_H: f32 = 54.0;
pub const OVERLAY_MAX_H: f32 = 460.0;

pub const SUPPORTED_TOGGLE_HOTKEYS: &[&str] = &[
    "Alt+F9",
    "Alt+F8",
    "Alt+O",
    "Ctrl+Shift+O",
    "F8",
    "F9",
    "禁用",
];

pub const SUPPORTED_LOCK_HOTKEYS: &[&str] =
    &["Alt+F10", "Alt+L", "Ctrl+Shift+L", "F10", "禁用"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayAnchor {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Custom,
}

impl OverlayAnchor {
    pub const PRESETS: &'static [OverlayAnchor] = &[
        OverlayAnchor::TopLeft,
        OverlayAnchor::TopRight,
        OverlayAnchor::BottomLeft,
        OverlayAnchor::BottomRight,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            OverlayAnchor::TopLeft => "左上",
            OverlayAnchor::TopRight => "右上",
            OverlayAnchor::BottomLeft => "左下",
            OverlayAnchor::BottomRight => "右下",
            OverlayAnchor::Custom => "自定义",
        }
    }
}

/// Computes the top-left logical screen coordinates for the overlay window,
/// clamped within `[0, max(0, monitor - overlay)]`.
#[allow(clippy::too_many_arguments)]
pub fn compute_anchor_position(
    anchor: OverlayAnchor,
    monitor_w: f32,
    monitor_h: f32,
    overlay_w: f32,
    overlay_h: f32,
    custom_x: f32,
    custom_y: f32,
    margin: f32,
) -> (f32, f32) {
    let mw = monitor_w.max(overlay_w);
    let mh = monitor_h.max(overlay_h);
    let max_x = (mw - overlay_w).max(0.0);
    let max_y = (mh - overlay_h).max(0.0);

    let (raw_x, raw_y) = match anchor {
        OverlayAnchor::TopLeft => (margin, margin),
        OverlayAnchor::TopRight => (mw - overlay_w - margin, margin),
        OverlayAnchor::BottomLeft => (margin, mh - overlay_h - margin),
        OverlayAnchor::BottomRight => (mw - overlay_w - margin, mh - overlay_h - margin),
        OverlayAnchor::Custom => {
            let cx = if custom_x.is_finite() { custom_x } else { margin };
            let cy = if custom_y.is_finite() { custom_y } else { margin };
            (cx, cy)
        }
    };

    (raw_x.clamp(0.0, max_x), raw_y.clamp(0.0, max_y))
}

/// Computes a snug logical height for the frameless transparent overlay window.
pub fn compute_overlay_height(
    visible_rows: usize,
    show_header: bool,
    unlocked: bool,
    has_placeholder: bool,
) -> f32 {
    let mut h = OVERLAY_PADDING * 2.0;
    let mut sections = 0usize;

    if unlocked {
        h += OVERLAY_DRAG_BAR_H;
        sections += 1;
    }
    if show_header {
        if sections > 0 {
            h += OVERLAY_ROW_GAP;
        }
        h += OVERLAY_HEADER_H;
        sections += 1;
    }

    let rows = if visible_rows > 0 {
        visible_rows
    } else if has_placeholder {
        1
    } else {
        0
    };

    if rows > 0 {
        if sections > 0 {
            h += OVERLAY_ROW_GAP;
        }
        h += rows as f32 * OVERLAY_ROW_H + (rows.saturating_sub(1)) as f32 * OVERLAY_ROW_GAP;
    }

    h.clamp(OVERLAY_MIN_H, OVERLAY_MAX_H)
}

/// Computes a snug logical height accounting for an optional plugin `OverlayBadge` row.
pub fn compute_overlay_height_with_badges(
    visible_rows: usize,
    show_header: bool,
    unlocked: bool,
    has_placeholder: bool,
    has_plugin_badges: bool,
) -> f32 {
    let base = compute_overlay_height(visible_rows, show_header, unlocked, has_placeholder);
    if has_plugin_badges {
        (base + OVERLAY_BADGE_ROW_H + OVERLAY_ROW_GAP).clamp(OVERLAY_MIN_H, OVERLAY_MAX_H)
    } else {
        base
    }
}

fn single_key_to_vk(token: &str) -> Option<i32> {
    let upper = token.trim().to_ascii_uppercase();
    match upper.as_str() {
        "CTRL" | "CONTROL" => Some(0x11),
        "SHIFT" => Some(0x10),
        "ALT" | "MENU" => Some(0x12),
        "TAB" => Some(0x09),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "~" | "`" | "OEM_3" | "TILDE" => Some(0xC0),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_uppercase() || b.is_ascii_digit() {
                Some(b as i32)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parses a hotkey combo string like `"Alt+F9"` or `"Ctrl+Shift+O"` into Win32 VK codes.
/// Returns `None` for empty, disabled (`"禁用"` / `"NONE"`), or invalid combinations.
pub fn parse_hotkey_vks(combo: &str) -> Option<Vec<i32>> {
    let trimmed = combo.trim();
    if trimmed.is_empty() || trimmed == "禁用" || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut vks = Vec::new();
    for part in trimmed.split('+') {
        let vk = single_key_to_vk(part)?;
        if !vks.contains(&vk) {
            vks.push(vk);
        }
    }
    if vks.is_empty() {
        None
    } else {
        Some(vks)
    }
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

/// Returns `true` when every key in `combo` is currently held down (and no
/// unrequested Ctrl/Shift/Alt modifier is held, preventing accidental misfires).
pub fn is_hotkey_pressed(combo: &str) -> bool {
    let Some(vks) = parse_hotkey_vks(combo) else {
        return false;
    };
    #[cfg(windows)]
    {
        let key_down = |vk: i32| -> bool {
            let state = unsafe { GetAsyncKeyState(vk) };
            (state as u16 & 0x8000) != 0
        };
        if !vks.iter().all(|&vk| key_down(vk)) {
            return false;
        }
        // Reject extra held modifiers that are not part of the configured combo.
        for mod_vk in [0x11, 0x10, 0x12] {
            if !vks.contains(&mod_vk) && key_down(mod_vk) {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = vks;
        false
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
#[link(name = "user32")]
extern "system" {
    fn IsWindow(hwnd: isize) -> i32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
}

/// Applies Win32 extended styles to the overlay HWND:
/// - Always sets `WS_EX_TOOLWINDOW` so it stays out of Alt+Tab and the taskbar.
/// - When `locked`, sets `WS_EX_NOACTIVATE` so it never steals game focus.
/// - When unlocked, clears `WS_EX_NOACTIVATE` so the drag bar / buttons interact cleanly.
/// - Reasserts `HWND_TOPMOST` with `SWP_NOACTIVATE | SWP_FRAMECHANGED`.
pub fn apply_win32_overlay_style(raw_hwnd: u64, locked: bool) {
    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        const GWL_EXSTYLE: i32 = -20;
        const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
        const WS_EX_NOACTIVATE: isize = 0x0800_0000;
        const HWND_TOPMOST: isize = -1;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_FRAMECHANGED: u32 = 0x0020;

        let hwnd = raw_hwnd as isize;
        if hwnd == 0 {
            return;
        }
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let mut new_ex = ex | WS_EX_TOOLWINDOW;
            if locked {
                new_ex |= WS_EX_NOACTIVATE;
            } else {
                new_ex &= !WS_EX_NOACTIVATE;
            }
            if new_ex != ex {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
    #[cfg(not(all(windows, target_pointer_width = "64")))]
    {
        let _ = (raw_hwnd, locked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_positions_and_clamping() {
        let (x, y) = compute_anchor_position(
            OverlayAnchor::TopLeft,
            1920.0,
            1080.0,
            248.0,
            120.0,
            0.0,
            0.0,
            24.0,
        );
        assert_eq!((x, y), (24.0, 24.0));

        let (x, y) = compute_anchor_position(
            OverlayAnchor::TopRight,
            1920.0,
            1080.0,
            248.0,
            120.0,
            0.0,
            0.0,
            24.0,
        );
        assert_eq!((x, y), (1648.0, 24.0));

        let (x, y) = compute_anchor_position(
            OverlayAnchor::BottomLeft,
            1920.0,
            1080.0,
            248.0,
            120.0,
            0.0,
            0.0,
            24.0,
        );
        assert_eq!((x, y), (24.0, 936.0));

        let (x, y) = compute_anchor_position(
            OverlayAnchor::BottomRight,
            1920.0,
            1080.0,
            248.0,
            120.0,
            0.0,
            0.0,
            24.0,
        );
        assert_eq!((x, y), (1648.0, 936.0));

        // Custom out-of-bounds values clamp cleanly.
        let (x, y) = compute_anchor_position(
            OverlayAnchor::Custom,
            1280.0,
            720.0,
            248.0,
            120.0,
            5000.0,
            -40.0,
            24.0,
        );
        assert_eq!((x, y), (1032.0, 0.0));

        // NaN custom coordinates fall back to margin.
        let (x, y) = compute_anchor_position(
            OverlayAnchor::Custom,
            1280.0,
            720.0,
            248.0,
            120.0,
            f32::NAN,
            f32::INFINITY,
            24.0,
        );
        assert_eq!((x, y), (24.0, 24.0));
    }

    #[test]
    fn overlay_height_scales_and_clamps() {
        let h0_locked = compute_overlay_height(0, false, false, false);
        assert_eq!(h0_locked, OVERLAY_MIN_H);

        let h1_locked = compute_overlay_height(1, true, false, false);
        assert!((h1_locked - (12.0 + 24.0 + 5.0 + 29.0)).abs() < 0.01);

        let h1_unlocked = compute_overlay_height(1, true, true, false);
        assert!(h1_unlocked > h1_locked);

        let h8 = compute_overlay_height(8, true, false, false);
        assert!(h8 > h1_locked && h8 <= OVERLAY_MAX_H);

        let h12_unlocked = compute_overlay_height(12, true, true, false);
        assert_eq!(h12_unlocked, OVERLAY_MAX_H);

        let h_placeholder = compute_overlay_height(0, true, true, true);
        assert!(h_placeholder > compute_overlay_height(0, true, true, false));
    }

    #[test]
    fn parses_supported_and_invalid_hotkeys() {
        for combo in SUPPORTED_TOGGLE_HOTKEYS {
            if *combo == "禁用" {
                assert!(parse_hotkey_vks(combo).is_none());
            } else {
                assert!(
                    parse_hotkey_vks(combo).is_some(),
                    "expected valid VK combo for toggle hotkey {combo}"
                );
            }
        }
        for combo in SUPPORTED_LOCK_HOTKEYS {
            if *combo == "禁用" {
                assert!(parse_hotkey_vks(combo).is_none());
            } else {
                assert!(
                    parse_hotkey_vks(combo).is_some(),
                    "expected valid VK combo for lock hotkey {combo}"
                );
            }
        }
        assert_eq!(parse_hotkey_vks("Alt+F9"), Some(vec![0x12, 0x78]));
        assert_eq!(parse_hotkey_vks("Ctrl+Shift+O"), Some(vec![0x11, 0x10, 0x4F]));
        assert_eq!(parse_hotkey_vks(""), None);
        assert_eq!(parse_hotkey_vks("none"), None);
        assert_eq!(parse_hotkey_vks("Alt+UnknownKey"), None);
    }

    #[test]
    fn apply_win32_style_zero_hwnd_is_safe_noop() {
        apply_win32_overlay_style(0, true);
        apply_win32_overlay_style(0, false);
    }
}
