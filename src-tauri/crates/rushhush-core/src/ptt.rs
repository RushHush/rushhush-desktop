//! Lightweight global Push-To-Talk (PTT) hotkey polling.
//!
//! On Windows, polls `user32::GetAsyncKeyState` directly via `extern "system"` so PTT works
//! inside fullscreen games without focus and without pulling in heavy input-hook crates.
//! On non-Windows platforms, safely degrades to a no-op returning `false`.

pub const SUPPORTED_PTT_KEYS: &[&str] = &[
    "CapsLock", "Space", "V", "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11",
    "F12",
];

/// Maps a human-readable hotkey label to a Win32 Virtual-Key code.
pub fn key_to_vk(name: &str) -> Option<i32> {
    match name.trim().to_ascii_uppercase().as_str() {
        "CAPSLOCK" | "CAPS" | "CAPS_LOCK" => Some(0x14),
        "SPACE" | "SPACEBAR" => Some(0x20),
        "V" => Some(0x56),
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
        _ => None,
    }
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

/// Returns `true` if the configured global PTT key is currently held down.
pub fn is_ptt_key_pressed(key_name: &str) -> bool {
    let Some(vk) = key_to_vk(key_name) else {
        return false;
    };
    #[cfg(windows)]
    {
        // High bit (0x8000) indicates the key is currently pressed down.
        let state = unsafe { GetAsyncKeyState(vk) };
        (state as u16 & 0x8000) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = vk;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_supported_ptt_keys() {
        for key in SUPPORTED_PTT_KEYS {
            assert!(
                key_to_vk(key).is_some(),
                "expected VK mapping for supported key {key}"
            );
        }
        assert_eq!(key_to_vk("capslock"), Some(0x14));
        assert_eq!(key_to_vk("space"), Some(0x20));
        assert_eq!(key_to_vk("v"), Some(0x56));
        assert_eq!(key_to_vk("F1"), Some(0x70));
        assert_eq!(key_to_vk("F12"), Some(0x7B));
        assert_eq!(key_to_vk("UnknownKey"), None);
    }

    #[test]
    fn unknown_key_never_reports_pressed() {
        assert!(!is_ptt_key_pressed("NonExistentKey"));
    }
}
