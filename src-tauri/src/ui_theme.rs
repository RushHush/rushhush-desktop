//! RushHush Heybox-inspired neutral graphite palette & reusable iced 0.14 widget styles.

use iced::border::Radius;
use iced::gradient::Linear;
use iced::widget::{button, container, scrollable, slider, text_input};
use iced::{Background, Border, Color, Font, Gradient, Radians, Shadow, Theme, Vector};
use std::f32::consts::FRAC_PI_2;

pub const BG_RAIL: Color = Color::from_rgb(0.102, 0.110, 0.122); // #1A1C1F
pub const BG_INPUT: Color = Color::from_rgb(0.122, 0.133, 0.145); // #1F2225
#[allow(dead_code)]
pub const BG_RECESSED: Color = Color::from_rgb(0.161, 0.169, 0.184); // #292B2F
pub const BG_SIDEBAR: Color = Color::from_rgb(0.180, 0.192, 0.216); // #2E3137
pub const BG_MAIN: Color = Color::from_rgb(0.212, 0.224, 0.243); // #36393E
pub const BG_SURFACE: Color = Color::from_rgb(0.231, 0.247, 0.278); // #3B3F47
pub const BG_ELEVATED: Color = Color::from_rgb(0.275, 0.294, 0.333); // #464B55
pub const BG_POPOVER: Color = Color::from_rgba(0.059, 0.071, 0.078, 0.96); // #0F1214F5
pub const LINE_DIVIDER: Color = Color::from_rgb(0.188, 0.196, 0.216); // #303237
pub const BORDER_SUBTLE: Color = Color::from_rgb(0.243, 0.255, 0.294); // #3E414B
pub const BORDER_STRONG: Color = Color::from_rgb(0.310, 0.329, 0.361); // #4F545C

pub const BG_BUTTON: Color = Color::from_rgb(0.310, 0.329, 0.361); // #4F545C
pub const OPACITY_HOVER: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.04);
pub const OPACITY_ACTIVE: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.08);
pub const UI_FONT_NAME: &str = "Noto Sans SC";
pub const UI_FONT: Font = Font::with_name(UI_FONT_NAME);
/// Unified bundled CJK + Latin font (matches HeyboxChat's `code { font-family: inherit }`
/// approach and prevents Windows `Font::MONOSPACE` -> `SimSun` bitmap glyph distortion).
pub const MONO_FONT: Font = UI_FONT;

pub const TEXT_PRIMARY: Color = Color::from_rgb(1.0, 1.0, 1.0); // #FFFFFF
pub const TEXT_SECONDARY: Color = Color::from_rgb(0.824, 0.827, 0.843); // #D2D3D7
pub const TEXT_MUTED: Color = Color::from_rgb(0.545, 0.553, 0.580); // #8B8D94
pub const TEXT_DISABLED: Color = Color::from_rgb(0.333, 0.337, 0.353); // #55565A

pub const BRAND_FILL: Color = Color::from_rgb(0.176, 0.490, 0.275); // #2D7D46
pub const BRAND_GRAD_START: Color = Color::from_rgb(0.529, 0.663, 0.427); // #87A96D
pub const BRAND_GRAD_MID: Color = Color::from_rgb(0.251, 0.608, 0.447); // #409B72
pub const BRAND_GRAD_END: Color = Color::from_rgb(0.157, 0.431, 0.506); // #286E81
pub const ACCENT_SFU: Color = Color::from_rgb(0.290, 0.639, 0.910); // #4AA3E8
pub const ACCENT_SFU_SOFT: Color = Color::from_rgb(0.137, 0.216, 0.278); // #233747
pub const STATUS_P2P: Color = Color::from_rgb(0.490, 0.851, 0.369); // #7DD95E
pub const STATUS_P2P_SOFT: Color = Color::from_rgb(0.145, 0.227, 0.169); // #253A2B
pub const STATUS_RELAY: Color = Color::from_rgb(1.0, 0.706, 0.039); // #FFB40A
pub const STATUS_RELAY_SOFT: Color = Color::from_rgb(0.247, 0.208, 0.118); // #3F351E
pub const STATUS_DANGER: Color = Color::from_rgb(0.965, 0.306, 0.329); // #F64E54
pub const STATUS_DANGER_FILL: Color = Color::from_rgb(0.847, 0.235, 0.247); // #D83C3F
pub const STATUS_DANGER_SOFT: Color = Color::from_rgb(0.259, 0.157, 0.169); // #42282B

pub fn app_theme() -> Theme {
    Theme::Dark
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

pub fn transparent_panel() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::TRANSPARENT)),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

pub fn overlay_unlocked_frame() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.059, 0.071, 0.078, 0.16))),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: Color::from_rgba(0.490, 0.851, 0.369, 0.40),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

pub fn overlay_drag_bar() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.059, 0.071, 0.078, 0.90))),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 7.0.into(),
        },
        ..Default::default()
    }
}

pub fn panel(bg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

pub fn panel_top_left_rounded(bg: Color, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(TEXT_PRIMARY),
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
        text_color: Some(TEXT_PRIMARY),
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
        text_color: Some(TEXT_PRIMARY),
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
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: border_color,
            width,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn brand_gradient(alpha: f32, shift: f32) -> Gradient {
    let tweak = |c: Color| Color {
        r: (c.r + shift).clamp(0.0, 1.0),
        g: (c.g + shift).clamp(0.0, 1.0),
        b: (c.b + shift).clamp(0.0, 1.0),
        a: c.a * alpha,
    };
    Gradient::Linear(
        Linear::new(Radians(FRAC_PI_2))
            .add_stop(0.0, tweak(BRAND_GRAD_START))
            .add_stop(0.5772, tweak(BRAND_GRAD_MID))
            .add_stop(1.0, tweak(BRAND_GRAD_END)),
    )
}

pub fn card_style(border_color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(BG_SIDEBAR)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    }
}

pub fn popover_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_POPOVER)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    }
}

pub fn box_style(bg: Color, border_color: Color, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: border_color,
            width: 1.0,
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
            color: Color { a: 0.30, ..fg },
            width: 1.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_primary(_theme: &Theme, status: button::Status) -> button::Style {
    let (alpha, shift) = match status {
        button::Status::Hovered => (1.0, 0.06),
        button::Status::Pressed => (1.0, -0.07),
        button::Status::Disabled => (0.35, 0.0),
        button::Status::Active => (1.0, 0.0),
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
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_p2p(_theme: &Theme, status: button::Status) -> button::Style {
    btn_primary(_theme, status)
}

pub fn btn_danger(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgba(0.965, 0.306, 0.329, 0.28),
        button::Status::Pressed => Color::from_rgba(0.965, 0.306, 0.329, 0.40),
        button::Status::Disabled => Color::from_rgba(0.965, 0.306, 0.329, 0.08),
        button::Status::Active => STATUS_DANGER_SOFT,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: STATUS_DANGER,
        border: Border {
            color: Color::from_rgba(0.965, 0.306, 0.329, 0.55),
            width: 1.0,
            radius: 5.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_hangup(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.91, 0.29, 0.31),
        button::Status::Pressed => Color::from_rgb(0.75, 0.19, 0.20),
        button::Status::Disabled => Color::from_rgba(0.847, 0.235, 0.247, 0.30),
        button::Status::Active => STATUS_DANGER_FILL,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: Color::WHITE,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 4.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_dock_icon(active: bool, danger: bool, hovered_pop: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = if danger {
            STATUS_DANGER_SOFT
        } else if active {
            STATUS_P2P_SOFT
        } else {
            match status {
                button::Status::Hovered => Color::from_rgba(1.0, 1.0, 1.0, 0.12),
                _ => Color::from_rgba(1.0, 1.0, 1.0, 0.05),
            }
        };
        let fg = if danger {
            STATUS_DANGER
        } else if active {
            STATUS_P2P
        } else {
            TEXT_SECONDARY
        };
        let border_color = if hovered_pop {
            Color::from_rgba(1.0, 1.0, 1.0, 0.72)
        } else if danger {
            STATUS_DANGER
        } else {
            Color::TRANSPARENT
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_color,
                width: if hovered_pop || danger { 1.5 } else { 0.0 },
                radius: 4.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_pop_row(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = match status {
            button::Status::Hovered => BRAND_FILL,
            _ if active => Color::from_rgba(1.0, 1.0, 1.0, 0.09),
            _ => Color::TRANSPARENT,
        };
        let fg = match status {
            button::Status::Hovered => Color::WHITE,
            _ if active => TEXT_PRIMARY,
            _ => TEXT_SECONDARY,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 5.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_secondary(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = if active {
            BG_ELEVATED
        } else {
            match status {
                button::Status::Hovered => BG_ELEVATED,
                button::Status::Pressed => BG_SURFACE,
                _ => BG_SURFACE,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
            border: Border {
                color: if active { STATUS_P2P } else { BORDER_SUBTLE },
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_channel(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = if active {
            OPACITY_ACTIVE
        } else {
            match status {
                button::Status::Hovered => OPACITY_HOVER,
                _ => Color::TRANSPARENT,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 5.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn input_style(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let border_color = match status {
        text_input::Status::Focused { .. } => STATUS_P2P,
        text_input::Status::Hovered => TEXT_MUTED,
        _ => BORDER_SUBTLE,
    };
    text_input::Style {
        background: Background::Color(BG_INPUT),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: 6.0.into(),
        },
        icon: TEXT_MUTED,
        placeholder: TEXT_MUTED,
        value: TEXT_PRIMARY,
        selection: STATUS_P2P_SOFT,
    }
}

pub fn btn_card_select(active: bool, accent: Color, soft_bg: Color) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = if active {
            soft_bg
        } else {
            match status {
                button::Status::Hovered => Color::from_rgba(1.0, 1.0, 1.0, 0.06),
                _ => BG_RECESSED,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
            border: Border {
                color: if active { accent } else { BORDER_SUBTLE },
                width: if active { 1.5 } else { 1.0 },
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_nav_tab(active: bool, danger: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let bg = if danger {
            match status {
                button::Status::Hovered => Color::from_rgba(0.965, 0.306, 0.329, 0.24),
                _ => STATUS_DANGER_SOFT,
            }
        } else if active {
            Color::from_rgba(1.0, 1.0, 1.0, 0.09)
        } else {
            match status {
                button::Status::Hovered => Color::from_rgba(1.0, 1.0, 1.0, 0.05),
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if danger {
            STATUS_DANGER
        } else if active {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_switch(on: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, _status| button::Style {
        background: Some(Background::Color(if on { BRAND_FILL } else { BORDER_STRONG })),
        text_color: Color::WHITE,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_rail_server(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let background = if active {
            Some(Background::Gradient(brand_gradient(1.0, 0.0)))
        } else {
            Some(Background::Color(match status {
                button::Status::Hovered => BG_ELEVATED,
                button::Status::Pressed => BG_BUTTON,
                _ => BG_SURFACE,
            }))
        };
        button::Style {
            background,
            text_color: if active { Color::WHITE } else { TEXT_SECONDARY },
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn slider_disabled(_theme: &Theme, _status: slider::Status) -> slider::Style {
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(BORDER_SUBTLE),
                Background::Color(BG_RECESSED),
            ),
            width: 4.0,
            border: Border::default().rounded(2.0),
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 6.0 },
            background: Background::Color(TEXT_DISABLED),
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

pub fn dark_scrollable(_theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let make_rail = |disabled: bool, bar_hovered: bool, bar_dragged: bool, area_hovered: bool| {
        if disabled {
            return scrollable::Rail {
                background: None,
                border: Border::default(),
                scroller: scrollable::Scroller {
                    background: Background::Color(Color::TRANSPARENT),
                    border: Border::default(),
                },
            };
        }
        let rail_bg = if bar_dragged {
            Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.24)))
        } else if bar_hovered {
            Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.16)))
        } else {
            None
        };
        let thumb_color = if bar_dragged {
            Color::from_rgba(1.0, 1.0, 1.0, 0.48)
        } else if bar_hovered {
            Color::from_rgba(1.0, 1.0, 1.0, 0.34)
        } else if area_hovered {
            Color::from_rgba(1.0, 1.0, 1.0, 0.22)
        } else {
            Color::from_rgba(1.0, 1.0, 1.0, 0.14)
        };
        let pill = Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        };
        scrollable::Rail {
            background: rail_bg,
            border: pill,
            scroller: scrollable::Scroller {
                background: Background::Color(thumb_color),
                border: pill,
            },
        }
    };

    let (vertical_rail, horizontal_rail) = match status {
        scrollable::Status::Active {
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
        } => (
            make_rail(is_vertical_scrollbar_disabled, false, false, false),
            make_rail(is_horizontal_scrollbar_disabled, false, false, false),
        ),
        scrollable::Status::Hovered {
            is_horizontal_scrollbar_hovered,
            is_vertical_scrollbar_hovered,
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
        } => (
            make_rail(
                is_vertical_scrollbar_disabled,
                is_vertical_scrollbar_hovered,
                false,
                true,
            ),
            make_rail(
                is_horizontal_scrollbar_disabled,
                is_horizontal_scrollbar_hovered,
                false,
                true,
            ),
        ),
        scrollable::Status::Dragged {
            is_horizontal_scrollbar_dragged,
            is_vertical_scrollbar_dragged,
            is_horizontal_scrollbar_disabled,
            is_vertical_scrollbar_disabled,
        } => (
            make_rail(
                is_vertical_scrollbar_disabled,
                false,
                is_vertical_scrollbar_dragged,
                true,
            ),
            make_rail(
                is_horizontal_scrollbar_disabled,
                false,
                is_horizontal_scrollbar_dragged,
                true,
            ),
        ),
    };

    scrollable::Style {
        container: container::Style::default(),
        vertical_rail,
        horizontal_rail,
        gap: None,
        auto_scroll: scrollable::AutoScroll {
            background: Background::Color(BG_POPOVER),
            border: Border {
                color: BORDER_STRONG,
                width: 1.0,
                radius: 999.0.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.65),
                offset: Vector::ZERO,
                blur_radius: 4.0,
            },
            icon: TEXT_SECONDARY,
        },
    }
}
