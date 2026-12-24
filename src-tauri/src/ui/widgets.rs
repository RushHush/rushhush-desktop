//! Reusable modern widgets: tooltips, pill switches, slim scrollables,
//! deterministic gradient avatars, and frameless window titlebar/resize frame.

use iced::mouse;
use iced::widget::{button, column, container, image, mouse_area, row, scrollable, stack, text, tooltip};
use iced::window;
use iced::{Alignment, Background, Border, Color, Element, Length, Padding, Shadow, Vector};

use crate::ui::icons::{icon, Icon};
use crate::ui_theme as th;

pub const TITLEBAR_HEIGHT: f32 = 36.0;

pub fn with_tooltip<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
    tip: impl Into<String>,
    position: tooltip::Position,
) -> Element<'a, M> {
    tooltip(
        content,
        container(text(tip.into()).size(11).color(th::c().text_primary))
            .padding([5, 9])
            .style(th::tooltip_style),
        position,
    )
    .gap(6.0)
    .snap_within_viewport(true)
    .into()
}

/// Modern sliding-knob pill toggle switch (36×20).
pub fn toggle_switch<'a, M: Clone + 'a>(on: bool, on_toggle: M) -> Element<'a, M> {
    let knob = container("")
        .width(14)
        .height(14)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::WHITE)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 999.0.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.30),
                offset: Vector::new(0.0, 1.0),
                blur_radius: 3.0,
            },
            ..Default::default()
        });

    let track = container(knob)
        .width(36)
        .height(20)
        .padding(Padding::from([3.0, 3.0]))
        .align_x(if on { Alignment::End } else { Alignment::Start })
        .align_y(Alignment::Center);

    button(track)
        .padding(0)
        .style(move |_theme, status| {
            let t = th::c();
            let base = if on { t.brand_fill } else { t.border_strong };
            let bg = match status {
                button::Status::Hovered => Color {
                    r: (base.r + 0.06).clamp(0.0, 1.0),
                    g: (base.g + 0.06).clamp(0.0, 1.0),
                    b: (base.b + 0.06).clamp(0.0, 1.0),
                    a: base.a,
                },
                _ => base,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                border: Border {
                    color: if on {
                        Color { a: 0.45, ..t.brand_glow }
                    } else {
                        t.border_subtle
                    },
                    width: 1.0,
                    radius: 999.0.into(),
                },
                ..Default::default()
            }
        })
        .on_press(on_toggle)
        .into()
}

pub fn slim_scrollable<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
) -> scrollable::Scrollable<'a, M> {
    scrollable(content)
        .direction(scrollable::Direction::Vertical(
            scrollable::Scrollbar::new().width(5).scroller_width(5).margin(1),
        ))
        .style(th::scrollable_style)
}

#[allow(dead_code)]
pub fn slim_scrollable_x<'a, M: 'a>(
    content: impl Into<Element<'a, M>>,
) -> scrollable::Scrollable<'a, M> {
    scrollable(content)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::new().width(4).scroller_width(4).margin(1),
        ))
        .style(th::scrollable_style)
}

/// Gradient avatar with initials and speaking/muted halo rings.
pub fn deterministic_avatar<'a, M: 'a>(
    seed: &str,
    name: &str,
    size: f32,
    speaking: bool,
    muted: bool,
) -> Element<'a, M> {
    let t = th::c();
    let initials: String = name.chars().take(if size >= 34.0 { 2 } else { 1 }).collect();
    let font_size = (size * 0.36).clamp(10.0, 18.0);
    let ring_color = if muted {
        t.status_danger
    } else if speaking {
        t.status_p2p
    } else {
        Color::TRANSPARENT
    };
    let grad = th::avatar_gradient(seed);
    let inner_size = (size - 4.0).max(16.0);

    let circle = container(
        text(initials.to_uppercase())
            .size(font_size)
            .font(th::UI_FONT_SEMIBOLD)
            .color(Color::WHITE),
    )
    .width(inner_size)
    .height(inner_size)
    .align_x(Alignment::Center)
    .align_y(Alignment::Center)
    .style(move |_| container::Style {
        background: Some(Background::Gradient(grad)),
        text_color: Some(Color::WHITE),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    });

    container(circle)
        .width(size)
        .height(size)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .style(move |_| {
            let t = th::c();
            container::Style {
                background: Some(Background::Color(Color::TRANSPARENT)),
                border: Border {
                    color: ring_color,
                    width: if speaking || muted { 2.0 } else { 0.0 },
                    radius: 999.0.into(),
                },
                shadow: if speaking {
                    t.glow_shadow(t.status_p2p, 0.55)
                } else {
                    Shadow::default()
                },
                ..Default::default()
            }
        })
        .into()
}

/// Custom 36px frameless top titlebar integrating logo, live status dot, drag zone, skin switcher, and window buttons.
#[allow(clippy::too_many_arguments)]
pub fn frameless_titlebar<'a, M: Clone + 'a>(
    logo: image::Handle,
    title: String,
    subtitle: String,
    connected: bool,
    is_maximized: bool,
    skin_tooltip: &'static str,
    on_drag: M,
    on_skin: M,
    on_minimize: M,
    on_toggle_max: M,
    on_close: M,
) -> Element<'a, M> {
    let t = th::c();
    let status_dot = container("")
        .width(7)
        .height(7)
        .style(th::circle_fill(if connected {
            t.status_p2p
        } else {
            t.status_relay
        }));

    let left_brand = row![
        image(logo).width(18).height(18),
        text(title)
            .size(12)
            .font(th::UI_FONT_SEMIBOLD)
            .color(t.text_primary),
        status_dot,
        text(subtitle).size(11).color(t.text_muted),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let drag_area = mouse_area(
        container(left_brand)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(Padding {
                top: 0.0,
                right: 12.0,
                bottom: 0.0,
                left: 12.0,
            })
            .align_y(Alignment::Center),
    )
    .on_press(on_drag);

    let skin_btn = with_tooltip(
        button(
            container(icon(Icon::Palette, 14.0, t.text_secondary))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(34)
        .height(TITLEBAR_HEIGHT)
        .padding(0)
        .style(th::btn_titlebar_ctrl(false))
        .on_press(on_skin),
        skin_tooltip,
        tooltip::Position::Bottom,
    );

    let min_btn = button(
        container(icon(Icon::Minus, 13.0, t.text_secondary))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .width(40)
    .height(TITLEBAR_HEIGHT)
    .padding(0)
    .style(th::btn_titlebar_ctrl(false))
    .on_press(on_minimize);

    let max_btn = button(
        container(icon(
            if is_maximized {
                Icon::Restore
            } else {
                Icon::Maximize
            },
            12.0,
            t.text_secondary,
        ))
        .center_x(Length::Fill)
        .center_y(Length::Fill),
    )
    .width(40)
    .height(TITLEBAR_HEIGHT)
    .padding(0)
    .style(th::btn_titlebar_ctrl(false))
    .on_press(on_toggle_max);

    let close_btn = button(
        container(icon(Icon::Close, 14.0, t.text_secondary))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .width(42)
    .height(TITLEBAR_HEIGHT)
    .padding(0)
    .style(th::btn_titlebar_ctrl(true))
    .on_press(on_close);

    let bar = container(
        row![drag_area, skin_btn, min_btn, max_btn, close_btn].align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .height(TITLEBAR_HEIGHT)
    .style(th::panel(t.bg_titlebar));

    column![
        bar,
        container("")
            .width(Length::Fill)
            .height(1)
            .style(th::panel(t.line_divider)),
    ]
    .into()
}

/// Adds a crisp 1px outer frame and thin edge/corner drag-resize hit strips for frameless windows.
pub fn frameless_window_frame<'a, M: Clone + 'a>(
    content: Element<'a, M>,
    is_maximized: bool,
    on_resize: impl Fn(window::Direction) -> M,
) -> Element<'a, M> {
    let t = th::c();
    let inner = container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(t.bg_window)),
            border: Border {
                color: if is_maximized {
                    Color::TRANSPARENT
                } else {
                    t.window_border
                },
                width: if is_maximized { 0.0 } else { 1.0 },
                radius: 0.0.into(),
            },
            ..Default::default()
        });

    if is_maximized {
        return inner.into();
    }

    let edge = 4.0;
    let corner = 9.0;

    let top_strip = mouse_area(container("").width(Length::Fill).height(edge))
        .interaction(mouse::Interaction::ResizingVertically)
        .on_press(on_resize(window::Direction::North));
    let bottom_strip = mouse_area(container("").width(Length::Fill).height(edge))
        .interaction(mouse::Interaction::ResizingVertically)
        .on_press(on_resize(window::Direction::South));
    let left_strip = mouse_area(container("").width(edge).height(Length::Fill))
        .interaction(mouse::Interaction::ResizingHorizontally)
        .on_press(on_resize(window::Direction::West));
    let right_strip = mouse_area(container("").width(edge).height(Length::Fill))
        .interaction(mouse::Interaction::ResizingHorizontally)
        .on_press(on_resize(window::Direction::East));

    let nw = mouse_area(container("").width(corner).height(corner))
        .interaction(mouse::Interaction::ResizingDiagonallyDown)
        .on_press(on_resize(window::Direction::NorthWest));
    let ne = mouse_area(container("").width(corner).height(corner))
        .interaction(mouse::Interaction::ResizingDiagonallyUp)
        .on_press(on_resize(window::Direction::NorthEast));
    let sw = mouse_area(container("").width(corner).height(corner))
        .interaction(mouse::Interaction::ResizingDiagonallyUp)
        .on_press(on_resize(window::Direction::SouthWest));
    let se = mouse_area(container("").width(corner).height(corner))
        .interaction(mouse::Interaction::ResizingDiagonallyDown)
        .on_press(on_resize(window::Direction::SouthEast));

    let edges = column![
        row![nw, top_strip, ne].height(corner),
        row![left_strip, container("").width(Length::Fill).height(Length::Fill), right_strip]
            .height(Length::Fill),
        row![sw, bottom_strip, se].height(corner),
    ]
    .width(Length::Fill)
    .height(Length::Fill);

    stack![inner, edges]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
