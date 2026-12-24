//! Unified crisp 24x24 Lucide-style inline SVG icon system with cached handles.

use std::sync::OnceLock;

use iced::widget::svg;
use iced::{Color, Element, Length};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    Volume,
    Hash,
    Lock,
    Settings,
    Plus,
    Close,
    Minus,
    Maximize,
    Restore,
    Mic,
    MicOff,
    Headphones,
    HeadphoneOff,
    Sparkles,
    PhoneOff,
    Layers,
    Puzzle,
    Paperclip,
    Send,
    SidebarRight,
    Users,
    Network,
    Shield,
    Gamepad,
    Palette,
    Refresh,
    Check,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    Keyboard,
    Info,
    Server,
    LogOut,
    FolderOpen,
    Download,
    DragHandle,
    Edit,
    Trash,
    Wifi,
}

macro_rules! svg_icon {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">"#,
            $body,
            "</svg>"
        )
        .as_bytes()
    };
}

impl Icon {
    fn svg_bytes(self) -> &'static [u8] {
        match self {
            Icon::Volume => svg_icon!(
                r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/>"#
            ),
            Icon::Hash => svg_icon!(
                r#"<line x1="4" y1="9" x2="20" y2="9"/><line x1="4" y1="15" x2="20" y2="15"/><line x1="10" y1="3" x2="8" y2="21"/><line x1="16" y1="3" x2="14" y2="21"/>"#
            ),
            Icon::Lock => svg_icon!(
                r#"<rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>"#
            ),
            Icon::Settings => svg_icon!(
                r#"<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09c-.66 0-1.25.4-1.51 1z"/>"#
            ),
            Icon::Plus => svg_icon!(
                r#"<line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>"#
            ),
            Icon::Close => svg_icon!(
                r#"<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>"#
            ),
            Icon::Minus => svg_icon!(
                r#"<line x1="5" y1="12" x2="19" y2="12"/>"#
            ),
            Icon::Maximize => svg_icon!(
                r#"<rect x="4" y="4" width="16" height="16" rx="2"/>"#
            ),
            Icon::Restore => svg_icon!(
                r#"<rect x="8" y="4" width="12" height="12" rx="1.8"/><path d="M4 9v9a2 2 0 0 0 2 2h9"/>"#
            ),
            Icon::Mic => svg_icon!(
                r#"<path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="22"/>"#
            ),
            Icon::MicOff => svg_icon!(
                r#"<line x1="2" y1="2" x2="22" y2="22"/><path d="M18.89 13.23A7.12 7.12 0 0 0 19 12v-2"/><path d="M5 10v2a7 7 0 0 0 12 5"/><path d="M15 9.34V5a3 3 0 0 0-5.68-1.33"/><path d="M9 9v3a3 3 0 0 0 5.12 2.12"/><line x1="12" y1="19" x2="12" y2="22"/>"#
            ),
            Icon::Headphones => svg_icon!(
                r#"<path d="M3 18v-6a9 9 0 0 1 18 0v6"/><path d="M21 19a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3z"/><path d="M3 19a2 2 0 0 0 2 2h1a2 2 0 0 0 2-2v-3a2 2 0 0 0-2-2H3z"/>"#
            ),
            Icon::HeadphoneOff => svg_icon!(
                r#"<line x1="2" y1="2" x2="22" y2="22"/><path d="M21 14v-2a9 9 0 0 0-13.5-7.8"/><path d="M3.9 8.1A9 9 0 0 0 3 12v6"/><path d="M21 19a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3z"/><path d="M3 19a2 2 0 0 0 2 2h1a2 2 0 0 0 2-2v-3a2 2 0 0 0-2-2H3z"/>"#
            ),
            Icon::Sparkles => svg_icon!(
                r#"<path d="M12 3l1.9 5.1L19 10l-5.1 1.9L12 17l-1.9-5.1L5 10l5.1-1.9L12 3z"/><path d="M19 3v4"/><path d="M21 5h-4"/>"#
            ),
            Icon::PhoneOff => svg_icon!(
                r#"<path d="M10.68 13.31a16 16 0 0 0 3.41 2.6l1.27-1.27a2 2 0 0 1 2.11-.45c.91.34 1.85.57 2.81.7A2 2 0 0 1 22 16.92v3a2 2 0 0 1-2.18 2A19.79 19.79 0 0 1 2.12 4.18 2 2 0 0 1 4.11 2h3a2 2 0 0 1 2 1.72c.13.96.36 1.9.7 2.81a2 2 0 0 1-.45 2.11L8.09 9.91"/><line x1="22" y1="2" x2="2" y2="22"/>"#
            ),
            Icon::Layers => svg_icon!(
                r#"<polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/>"#
            ),
            Icon::Puzzle => svg_icon!(
                r#"<path d="M19.439 7.85c-.049.322.059.648.289.878l1.568 1.568c.47.47.706 1.087.706 1.704s-.235 1.233-.706 1.704l-1.611 1.611a.98.98 0 0 1-.837.276c-.47-.07-.802-.48-.968-.925a2.501 2.501 0 1 0-3.214 3.214c.446.166.855.497.925.968a.979.979 0 0 1-.276.837l-1.61 1.61a2.404 2.404 0 0 1-1.705.707 2.402 2.402 0 0 1-1.704-.706l-1.568-1.568a1.026 1.026 0 0 0-.877-.29c-.493.074-.84.504-1.02.968a2.5 2.5 0 1 1-3.237-3.237c.464-.18.894-.527.967-1.02a1.026 1.026 0 0 0-.289-.877l-1.568-1.568A2.402 2.402 0 0 1 1.998 12c0-.617.236-1.234.706-1.704L4.23 8.77c.24-.24.581-.353.917-.303.515.077.877.528 1.073 1.01a2.5 2.5 0 1 0 3.259-3.259c-.482-.196-.933-.558-1.01-1.073-.05-.336.062-.676.303-.917l1.525-1.525A2.402 2.402 0 0 1 12 1.998c.617 0 1.234.236 1.704.706l1.568 1.568c.23.23.556.338.877.29.493-.074.84-.504 1.02-.968a2.5 2.5 0 1 1 3.237 3.237c-.464.18-.894.527-.967 1.02z"/>"#
            ),
            Icon::Paperclip => svg_icon!(
                r#"<path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/>"#
            ),
            Icon::Send => svg_icon!(
                r#"<line x1="22" y1="2" x2="11" y2="13"/><polygon points="22 2 15 22 11 13 2 9 22 2"/>"#
            ),
            Icon::SidebarRight => svg_icon!(
                r#"<rect x="3" y="3" width="18" height="18" rx="2"/><line x1="15" y1="3" x2="15" y2="21"/>"#
            ),
            Icon::Users => svg_icon!(
                r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M22 21v-2a4 4 0 0 0-3-3.87"/><path d="M16 3.13a4 4 0 0 1 0 7.75"/>"#
            ),
            Icon::Network => svg_icon!(
                r#"<rect x="16" y="16" width="6" height="6" rx="1"/><rect x="2" y="16" width="6" height="6" rx="1"/><rect x="9" y="2" width="6" height="6" rx="1"/><path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3"/><path d="M12 12V8"/>"#
            ),
            Icon::Shield => svg_icon!(
                r#"<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>"#
            ),
            Icon::Gamepad => svg_icon!(
                r#"<line x1="6" y1="12" x2="10" y2="12"/><line x1="8" y1="10" x2="8" y2="14"/><line x1="15" y1="13" x2="15.01" y2="13"/><line x1="18" y1="11" x2="18.01" y2="11"/><rect x="2" y="6" width="20" height="12" rx="4"/>"#
            ),
            Icon::Palette => svg_icon!(
                r#"<circle cx="13.5" cy="6.5" r=".8" fill="currentColor"/><circle cx="17.5" cy="10.5" r=".8" fill="currentColor"/><circle cx="8.5" cy="7.5" r=".8" fill="currentColor"/><circle cx="6.5" cy="12.5" r=".8" fill="currentColor"/><path d="M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.93 0 1.65-.75 1.65-1.69 0-.44-.18-.84-.44-1.13-.29-.29-.44-.65-.44-1.12a1.64 1.64 0 0 1 1.67-1.67h2c3.05 0 5.55-2.5 5.55-5.55C21.97 6.01 17.46 2 12 2z"/>"#
            ),
            Icon::Refresh => svg_icon!(
                r#"<polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/>"#
            ),
            Icon::Check => svg_icon!(
                r#"<polyline points="20 6 9 17 4 12"/>"#
            ),
            Icon::ChevronRight => svg_icon!(
                r#"<polyline points="9 18 15 12 9 6"/>"#
            ),
            Icon::ChevronDown => svg_icon!(
                r#"<polyline points="6 9 12 15 18 9"/>"#
            ),
            Icon::ChevronUp => svg_icon!(
                r#"<polyline points="18 15 12 9 6 15"/>"#
            ),
            Icon::Keyboard => svg_icon!(
                r#"<rect x="2" y="4" width="20" height="16" rx="2"/><path d="M6 8h.01M10 8h.01M14 8h.01M18 8h.01M8 12h.01M12 12h.01M16 12h.01M7 16h10"/>"#
            ),
            Icon::Info => svg_icon!(
                r#"<circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/>"#
            ),
            Icon::Server => svg_icon!(
                r#"<rect x="2" y="2" width="20" height="8" rx="2"/><rect x="2" y="14" width="20" height="8" rx="2"/><line x1="6" y1="6" x2="6.01" y2="6"/><line x1="6" y1="18" x2="6.01" y2="18"/>"#
            ),
            Icon::LogOut => svg_icon!(
                r#"<path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4"/><polyline points="16 17 21 12 16 7"/><line x1="21" y1="12" x2="9" y2="12"/>"#
            ),
            Icon::FolderOpen => svg_icon!(
                r#"<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>"#
            ),
            Icon::Download => svg_icon!(
                r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/>"#
            ),
            Icon::DragHandle => svg_icon!(
                r#"<circle cx="9" cy="6" r="1" fill="currentColor"/><circle cx="15" cy="6" r="1" fill="currentColor"/><circle cx="9" cy="12" r="1" fill="currentColor"/><circle cx="15" cy="12" r="1" fill="currentColor"/><circle cx="9" cy="18" r="1" fill="currentColor"/><circle cx="15" cy="18" r="1" fill="currentColor"/>"#
            ),
            Icon::Edit => svg_icon!(
                r#"<path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z"/>"#
            ),
            Icon::Trash => svg_icon!(
                r#"<polyline points="3 6 5 6 21 6"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6"/><path d="M14 11v6"/><path d="M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2"/>"#
            ),
            Icon::Wifi => svg_icon!(
                r#"<path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/>"#
            ),
        }
    }

    fn handle(self) -> svg::Handle {
        macro_rules! cached {
            ($($variant:ident),+ $(,)?) => {
                match self {
                    $(
                        Icon::$variant => {
                            static H: OnceLock<svg::Handle> = OnceLock::new();
                            H.get_or_init(|| svg::Handle::from_memory(Icon::$variant.svg_bytes())).clone()
                        }
                    )+
                }
            };
        }
        cached!(
            Volume,
            Hash,
            Lock,
            Settings,
            Plus,
            Close,
            Minus,
            Maximize,
            Restore,
            Mic,
            MicOff,
            Headphones,
            HeadphoneOff,
            Sparkles,
            PhoneOff,
            Layers,
            Puzzle,
            Paperclip,
            Send,
            SidebarRight,
            Users,
            Network,
            Shield,
            Gamepad,
            Palette,
            Refresh,
            Check,
            ChevronRight,
            ChevronDown,
            ChevronUp,
            Keyboard,
            Info,
            Server,
            LogOut,
            FolderOpen,
            Download,
            DragHandle,
            Edit,
            Trash,
            Wifi,
        )
    }
}

/// Renders a symbolic vector icon tinted to `color` at `size` logical pixels.
pub fn icon<'a, M: 'a>(kind: Icon, size: f32, color: Color) -> Element<'a, M> {
    svg::Svg::new(kind.handle())
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .style(move |_theme, _status| svg::Style { color: Some(color) })
        .into()
}
