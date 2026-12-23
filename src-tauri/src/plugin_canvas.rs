//! Native `iced::widget::canvas` renderer for plugin V2 2D vector draw lists (`UiNode::Canvas`).

use iced::mouse;
use iced::widget::canvas;
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Size, Theme};

use rushhush_core::plugin_ui::{CanvasColor, CanvasDrawCommand};

fn to_iced_color(c: CanvasColor) -> Color {
    Color::from_rgba8(c.r, c.g, c.b, c.a as f32 / 255.0)
}

#[derive(Debug, Clone)]
struct PluginCanvasProgram {
    logical_width: f32,
    logical_height: f32,
    background: Option<CanvasColor>,
    commands: Vec<CanvasDrawCommand>,
}

impl<Message> canvas::Program<Message> for PluginCanvasProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let sx = if self.logical_width > 0.0 {
            bounds.width / self.logical_width
        } else {
            1.0
        };
        let sy = if self.logical_height > 0.0 {
            bounds.height / self.logical_height
        } else {
            1.0
        };
        let s_avg = (sx + sy) * 0.5;

        if let Some(bg) = self.background {
            frame.fill_rectangle(Point::ORIGIN, bounds.size(), to_iced_color(bg));
        }

        for cmd in &self.commands {
            match cmd {
                CanvasDrawCommand::Line {
                    x1,
                    y1,
                    x2,
                    y2,
                    color,
                    stroke_width,
                } => {
                    let path = canvas::Path::line(
                        Point::new(x1 * sx, y1 * sy),
                        Point::new(x2 * sx, y2 * sy),
                    );
                    frame.stroke(
                        &path,
                        canvas::Stroke::default()
                            .with_color(to_iced_color(*color))
                            .with_width((stroke_width * s_avg).max(0.5)),
                    );
                }
                CanvasDrawCommand::Rect {
                    x,
                    y,
                    width,
                    height,
                    fill,
                    stroke,
                    stroke_width,
                } => {
                    let top_left = Point::new(x * sx, y * sy);
                    let size = Size::new(width * sx, height * sy);
                    let path = canvas::Path::rectangle(top_left, size);
                    if let Some(c) = fill {
                        frame.fill(&path, to_iced_color(*c));
                    }
                    if let Some(c) = stroke {
                        frame.stroke(
                            &path,
                            canvas::Stroke::default()
                                .with_color(to_iced_color(*c))
                                .with_width((stroke_width * s_avg).max(0.5)),
                        );
                    }
                }
                CanvasDrawCommand::Circle {
                    cx,
                    cy,
                    radius,
                    fill,
                    stroke,
                    stroke_width,
                } => {
                    let path = canvas::Path::circle(
                        Point::new(cx * sx, cy * sy),
                        (radius * s_avg).max(0.0),
                    );
                    if let Some(c) = fill {
                        frame.fill(&path, to_iced_color(*c));
                    }
                    if let Some(c) = stroke {
                        frame.stroke(
                            &path,
                            canvas::Stroke::default()
                                .with_color(to_iced_color(*c))
                                .with_width((stroke_width * s_avg).max(0.5)),
                        );
                    }
                }
                CanvasDrawCommand::Polyline {
                    points,
                    color,
                    stroke_width,
                    closed,
                } => {
                    if points.len() >= 2 {
                        let path = canvas::Path::new(|b| {
                            b.move_to(Point::new(points[0].x * sx, points[0].y * sy));
                            for pt in &points[1..] {
                                b.line_to(Point::new(pt.x * sx, pt.y * sy));
                            }
                            if *closed {
                                b.close();
                            }
                        });
                        frame.stroke(
                            &path,
                            canvas::Stroke::default()
                                .with_color(to_iced_color(*color))
                                .with_width((stroke_width * s_avg).max(0.5)),
                        );
                    }
                }
                CanvasDrawCommand::Text {
                    x,
                    y,
                    text,
                    color,
                    size,
                } => {
                    frame.fill_text(canvas::Text {
                        content: text.clone(),
                        position: Point::new(x * sx, y * sy),
                        color: to_iced_color(*color),
                        size: iced::Pixels((size * s_avg).clamp(6.0, 96.0)),
                        ..canvas::Text::default()
                    });
                }
            }
        }

        vec![frame.into_geometry()]
    }
}

/// Renders a validated plugin 2D vector draw list inside an `iced::widget::canvas`.
pub fn view_vector_canvas<'a, Message: 'a>(
    width: u32,
    height: u32,
    background: Option<CanvasColor>,
    commands: &[CanvasDrawCommand],
    compact: bool,
) -> Element<'a, Message> {
    let max_h = if compact { 64.0 } else { 260.0 };
    let logical_w = (width.max(1)) as f32;
    let logical_h = (height.max(1)) as f32;
    let display_h = logical_h.min(max_h);
    let display_w = if compact {
        (logical_w * (display_h / logical_h)).min(180.0)
    } else {
        logical_w
    };

    let widget = canvas::Canvas::new(PluginCanvasProgram {
        logical_width: logical_w,
        logical_height: logical_h,
        background,
        commands: commands.to_vec(),
    })
    .height(Length::Fixed(display_h));

    if compact {
        widget.width(Length::Fixed(display_w)).into()
    } else {
        widget.width(Length::Fill).into()
    }
}
