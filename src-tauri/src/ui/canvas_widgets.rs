//! GPU-accelerated `iced::widget::canvas` visualizations:
//! - Live microphone RMS spectrum + VAD noise-gate threshold line
//! - Interactive-looking P2P / Relay / SFU node-link topology graph with animated packets
//! - Compact RTT sparkline history chart

use iced::mouse;
use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke};
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Size, Theme};

use crate::ui_theme as th;

// ---------------------------------------------------------------------------
// 1. Real-time Audio Level / VAD Threshold Meter
// ---------------------------------------------------------------------------

struct AudioMeterProgram {
    history: Vec<f32>,
    current_rms: f32,
    vad_prob: f32,
    gate_enabled: bool,
    vad_threshold: f32,
    gate_open: bool,
    active: bool,
    compact: bool,
}

impl<M> canvas::Program<M> for AudioMeterProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let t = th::c();
        let mut frame = Frame::new(renderer, bounds.size());
        let w = bounds.width;
        let h = bounds.height;

        // Recessed background
        let bg = Path::rounded_rectangle(
            Point::ORIGIN,
            Size::new(w, h),
            t.radius_sm.into(),
        );
        frame.fill(&bg, t.bg_recessed);
        frame.stroke(
            &bg,
            Stroke::default().with_color(t.border_subtle).with_width(1.0),
        );

        let pad_x = if self.compact { 6.0 } else { 10.0 };
        let pad_y = if self.compact { 5.0 } else { 10.0 };
        let plot_w = (w - pad_x * 2.0).max(1.0);
        let plot_h = (h - pad_y * 2.0).max(1.0);

        // Subtle horizontal guide lines
        if !self.compact {
            for frac in [0.25_f32, 0.5, 0.75] {
                let y = pad_y + plot_h * (1.0 - frac);
                frame.stroke(
                    &Path::line(Point::new(pad_x, y), Point::new(pad_x + plot_w, y)),
                    Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.05))
                        .with_width(1.0),
                );
            }
        }

        // Spectrum history bars
        let bar_count: usize = if self.compact { 28 } else { 44 };
        let gap = if self.compact { 2.0 } else { 2.5 };
        let bar_w = ((plot_w - gap * (bar_count as f32 - 1.0)) / bar_count as f32).max(2.0);
        let hist_len = self.history.len();

        for i in 0..bar_count {
            let sample = if hist_len == 0 {
                0.0
            } else {
                let offset = bar_count.saturating_sub(hist_len);
                if i < offset {
                    0.0
                } else {
                    self.history.get(i - offset).copied().unwrap_or(0.0)
                }
            };
            let lvl = sample.clamp(0.0, 1.0);
            let bar_h = (lvl * plot_h).max(2.0);
            let x = pad_x + i as f32 * (bar_w + gap);
            let y = pad_y + plot_h - bar_h;

            let bar_color = if !self.active && lvl < 0.02 {
                Color::from_rgba(1.0, 1.0, 1.0, 0.08)
            } else if lvl > 0.78 {
                t.status_relay
            } else if self.gate_enabled && !self.gate_open && lvl < self.vad_threshold {
                Color { a: 0.42, ..t.text_muted }
            } else {
                t.status_p2p
            };

            let r = (bar_w * 0.45).min(2.5);
            let rect = Path::rounded_rectangle(
                Point::new(x, y),
                Size::new(bar_w, bar_h),
                r.into(),
            );
            frame.fill(&rect, bar_color);
        }

        // VAD noise gate threshold line
        if self.gate_enabled {
            let th_y = pad_y + plot_h * (1.0 - self.vad_threshold.clamp(0.05, 0.95));
            let line = Path::line(Point::new(pad_x, th_y), Point::new(pad_x + plot_w, th_y));
            frame.stroke(
                &line,
                Stroke::default()
                    .with_color(Color { a: 0.85, ..t.status_danger })
                    .with_width(1.5),
            );
            if !self.compact {
                frame.fill_text(canvas::Text {
                    content: format!("GATE {}%", (self.vad_threshold * 100.0).round() as u32),
                    position: Point::new(pad_x + 4.0, (th_y - 13.0).max(2.0)),
                    color: t.status_danger,
                    size: iced::Pixels(9.5),
                    font: th::NUMERIC_FONT,
                    ..canvas::Text::default()
                });
            }
        }

        // Status tag (full mode)
        if !self.compact {
            let (badge_txt, badge_color) = if !self.active {
                ("IDLE".to_string(), t.text_muted)
            } else if self.gate_enabled && !self.gate_open {
                (
                    format!("MUTED · VAD {}%", (self.vad_prob * 100.0).round() as u32),
                    t.status_danger,
                )
            } else {
                (
                    format!(
                        "RMS {}% · VAD {}%",
                        (self.current_rms * 100.0).round() as u32,
                        (self.vad_prob * 100.0).round() as u32
                    ),
                    t.status_p2p,
                )
            };
            frame.fill_text(canvas::Text {
                content: badge_txt,
                position: Point::new(w - pad_x - 132.0, pad_y),
                color: badge_color,
                size: iced::Pixels(10.0),
                font: th::NUMERIC_FONT,
                ..canvas::Text::default()
            });
        }

        vec![frame.into_geometry()]
    }
}

#[allow(clippy::too_many_arguments)]
pub fn view_audio_meter<'a, M: 'a>(
    rms_history: &[f32],
    current_rms: f32,
    vad_prob: f32,
    gate_enabled: bool,
    vad_threshold: f32,
    gate_open: bool,
    active: bool,
    compact: bool,
) -> Element<'a, M> {
    let height = if compact { 38.0 } else { 86.0 };
    canvas::Canvas::new(AudioMeterProgram {
        history: rms_history.to_vec(),
        current_rms,
        vad_prob,
        gate_enabled,
        vad_threshold,
        gate_open,
        active,
        compact,
    })
    .width(Length::Fill)
    .height(Length::Fixed(height))
    .into()
}

// ---------------------------------------------------------------------------
// 2. Bezier Node-Link Topology Graph
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TopoPeerNode {
    pub name: String,
    pub transport: String,
    pub rtt_ms: Option<u32>,
    pub muted: bool,
    pub bitrate_kbps: Option<u32>,
}

struct TopologyGraphProgram {
    local_name: String,
    local_ip: String,
    transport: String,
    peers: Vec<TopoPeerNode>,
    anim_phase: f32,
}

fn eval_cubic(p0: Point, p1: Point, p2: Point, p3: Point, t: f32) -> Point {
    let u = 1.0 - t;
    let x = u * u * u * p0.x + 3.0 * u * u * t * p1.x + 3.0 * u * t * t * p2.x + t * t * t * p3.x;
    let y = u * u * u * p0.y + 3.0 * u * u * t * p1.y + 3.0 * u * t * t * p2.y + t * t * t * p3.y;
    Point::new(x, y)
}

impl<M> canvas::Program<M> for TopologyGraphProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let th_t = th::c();
        let mut frame = Frame::new(renderer, bounds.size());
        let w = bounds.width;
        let h = bounds.height;

        // Background card
        let bg = Path::rounded_rectangle(
            Point::ORIGIN,
            Size::new(w, h),
            th_t.radius_md.into(),
        );
        frame.fill(&bg, th_t.bg_recessed);
        frame.stroke(
            &bg,
            Stroke::default().with_color(th_t.border_subtle).with_width(1.0),
        );

        // Subtle dot grid
        let step = 28.0;
        let mut gx = step;
        while gx < w - 10.0 {
            let mut gy = step;
            while gy < h - 10.0 {
                frame.fill(
                    &Path::circle(Point::new(gx, gy), 1.0),
                    Color::from_rgba(1.0, 1.0, 1.0, 0.05),
                );
                gy += step;
            }
            gx += step;
        }

        let local_pos = Point::new((w * 0.16).clamp(72.0, 130.0), h * 0.5);
        let uses_hub = self.transport == "sfu" || self.transport == "p2p_relayed";
        let hub_pos = Point::new(w * 0.5, h * 0.5);
        let (hub_color, hub_label) = if self.transport == "p2p_relayed" {
            (th_t.status_relay, "RELAY")
        } else {
            (th_t.accent_sfu, "SFU")
        };

        // Draw subtle pulsing rings around local node
        let pulse_r = 24.0 + self.anim_phase * 22.0;
        let pulse_alpha = (1.0 - self.anim_phase) * 0.24;
        frame.stroke(
            &Path::circle(local_pos, pulse_r),
            Stroke::default()
                .with_color(Color { a: pulse_alpha, ..th_t.status_p2p })
                .with_width(1.5),
        );

        if self.peers.is_empty() {
            // Idle radar rings
            for r in [54.0_f32, 92.0] {
                frame.stroke(
                    &Path::circle(local_pos, r),
                    Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.06))
                        .with_width(1.0),
                );
            }
            if uses_hub {
                let c1 = Point::new((local_pos.x + hub_pos.x) * 0.5, local_pos.y - 18.0);
                let c2 = Point::new((local_pos.x + hub_pos.x) * 0.5, hub_pos.y + 18.0);
                let link = Path::new(|b| {
                    b.move_to(local_pos);
                    b.bezier_curve_to(c1, c2, hub_pos);
                });
                frame.stroke(
                    &link,
                    Stroke::default()
                        .with_color(Color { a: 0.65, ..hub_color })
                        .with_width(2.0),
                );
                let pkt = eval_cubic(local_pos, c1, c2, hub_pos, self.anim_phase);
                frame.fill(&Path::circle(pkt, 4.0), hub_color);

                // Hub node
                frame.fill(&Path::circle(hub_pos, 22.0), th_t.bg_surface);
                frame.stroke(
                    &Path::circle(hub_pos, 22.0),
                    Stroke::default().with_color(hub_color).with_width(2.0),
                );
                frame.fill_text(canvas::Text {
                    content: hub_label.to_string(),
                    position: Point::new(hub_pos.x - 13.0, hub_pos.y - 6.0),
                    color: hub_color,
                    size: iced::Pixels(10.5),
                    font: th::NUMERIC_FONT,
                    ..canvas::Text::default()
                });
            }
            frame.fill_text(canvas::Text {
                content: "当前频道暂无其他在线成员".to_string(),
                position: Point::new(w * 0.56, h * 0.5 - 8.0),
                color: th_t.text_muted,
                size: iced::Pixels(12.0),
                font: th::UI_FONT,
                ..canvas::Text::default()
            });
        } else {
            let right_x = (w * 0.82).clamp(w - 150.0, w - 78.0);
            let n = self.peers.len().min(8);
            let v_span = (h - 68.0).max(40.0);

            for (idx, peer) in self.peers.iter().take(n).enumerate() {
                let py = if n == 1 {
                    h * 0.5
                } else {
                    34.0 + v_span * (idx as f32 / (n as f32 - 1.0))
                };
                let peer_pos = Point::new(right_x, py);
                let link_color = match peer.transport.as_str() {
                    "p2p_direct" | "p2p" => th_t.status_p2p,
                    "p2p_relayed" => th_t.status_relay,
                    _ => th_t.accent_sfu,
                };

                let phase = (self.anim_phase + idx as f32 * 0.19) % 1.0;

                if uses_hub {
                    let lc1 = Point::new((local_pos.x + hub_pos.x) * 0.5, local_pos.y);
                    let lc2 = Point::new((local_pos.x + hub_pos.x) * 0.5, hub_pos.y);
                    let l_path = Path::new(|b| {
                        b.move_to(local_pos);
                        b.bezier_curve_to(lc1, lc2, hub_pos);
                    });
                    frame.stroke(
                        &l_path,
                        Stroke::default()
                            .with_color(Color { a: 0.72, ..hub_color })
                            .with_width(2.0),
                    );
                    let pkt_l = eval_cubic(local_pos, lc1, lc2, hub_pos, phase);
                    frame.fill(&Path::circle(pkt_l, 3.5), hub_color);

                    let rc1 = Point::new((hub_pos.x + peer_pos.x) * 0.5, hub_pos.y);
                    let rc2 = Point::new((hub_pos.x + peer_pos.x) * 0.5, peer_pos.y);
                    let r_path = Path::new(|b| {
                        b.move_to(hub_pos);
                        b.bezier_curve_to(rc1, rc2, peer_pos);
                    });
                    frame.stroke(
                        &r_path,
                        Stroke::default()
                            .with_color(Color { a: 0.75, ..link_color })
                            .with_width(2.0),
                    );
                    let pkt_r = eval_cubic(hub_pos, rc1, rc2, peer_pos, (phase + 0.5) % 1.0);
                    frame.fill(&Path::circle(pkt_r, 3.5), link_color);
                } else {
                    let c1 = Point::new((local_pos.x + peer_pos.x) * 0.45, local_pos.y);
                    let c2 = Point::new((local_pos.x + peer_pos.x) * 0.55, peer_pos.y);
                    let path = Path::new(|b| {
                        b.move_to(local_pos);
                        b.bezier_curve_to(c1, c2, peer_pos);
                    });
                    frame.stroke(
                        &path,
                        Stroke::default()
                            .with_color(Color { a: 0.80, ..link_color })
                            .with_width(2.2),
                    );
                    let pkt = eval_cubic(local_pos, c1, c2, peer_pos, phase);
                    frame.fill(
                        &Path::circle(pkt, 5.5),
                        Color { a: 0.25, ..link_color },
                    );
                    frame.fill(&Path::circle(pkt, 3.2), link_color);
                }

                // RTT pill midpoint
                if let Some(rtt) = peer.rtt_ms {
                    let mx = if uses_hub {
                        (hub_pos.x + peer_pos.x) * 0.5 - 18.0
                    } else {
                        (local_pos.x + peer_pos.x) * 0.5 - 18.0
                    };
                    let my = if uses_hub {
                        (hub_pos.y + peer_pos.y) * 0.5 - 9.0
                    } else {
                        (local_pos.y + peer_pos.y) * 0.5 - 9.0
                    };
                    let pill = Path::rounded_rectangle(
                        Point::new(mx, my),
                        Size::new(42.0, 17.0),
                        8.5.into(),
                    );
                    frame.fill(&pill, th_t.bg_popover);
                    frame.stroke(
                        &pill,
                        Stroke::default()
                            .with_color(Color { a: 0.45, ..link_color })
                            .with_width(1.0),
                    );
                    frame.fill_text(canvas::Text {
                        content: format!("{rtt}ms"),
                        position: Point::new(mx + 6.0, my + 2.5),
                        color: link_color,
                        size: iced::Pixels(9.5),
                        font: th::NUMERIC_FONT,
                        ..canvas::Text::default()
                    });
                }

                // Peer node
                let node_border = if peer.muted { th_t.status_danger } else { link_color };
                frame.fill(&Path::circle(peer_pos, 18.0), th_t.bg_surface);
                frame.stroke(
                    &Path::circle(peer_pos, 18.0),
                    Stroke::default().with_color(node_border).with_width(2.0),
                );
                let init: String = peer.name.chars().take(1).collect();
                frame.fill_text(canvas::Text {
                    content: init.to_uppercase(),
                    position: Point::new(peer_pos.x - 5.0, peer_pos.y - 7.5),
                    color: th_t.text_primary,
                    size: iced::Pixels(12.0),
                    font: th::UI_FONT_SEMIBOLD,
                    ..canvas::Text::default()
                });

                let label = if let Some(k) = peer.bitrate_kbps {
                    format!("{} · {k}k", peer.name)
                } else {
                    peer.name.clone()
                };
                frame.fill_text(canvas::Text {
                    content: label,
                    position: Point::new(peer_pos.x + 24.0, peer_pos.y - 7.0),
                    color: th_t.text_secondary,
                    size: iced::Pixels(11.0),
                    font: th::UI_FONT,
                    ..canvas::Text::default()
                });
            }

            if uses_hub {
                frame.fill(&Path::circle(hub_pos, 24.0), th_t.bg_surface);
                frame.stroke(
                    &Path::circle(hub_pos, 24.0),
                    Stroke::default().with_color(hub_color).with_width(2.2),
                );
                frame.fill_text(canvas::Text {
                    content: hub_label.to_string(),
                    position: Point::new(
                        hub_pos.x - if hub_label.len() > 3 { 17.0 } else { 11.0 },
                        hub_pos.y - 6.0,
                    ),
                    color: hub_color,
                    size: iced::Pixels(10.5),
                    font: th::NUMERIC_FONT,
                    ..canvas::Text::default()
                });
            }
        }

        // Local node on top
        frame.fill(&Path::circle(local_pos, 22.0), th_t.bg_elevated);
        frame.stroke(
            &Path::circle(local_pos, 22.0),
            Stroke::default().with_color(th_t.status_p2p).with_width(2.2),
        );
        let my_init: String = self.local_name.chars().take(1).collect();
        frame.fill_text(canvas::Text {
            content: my_init.to_uppercase(),
            position: Point::new(local_pos.x - 5.5, local_pos.y - 8.5),
            color: th_t.text_primary,
            size: iced::Pixels(13.0),
            font: th::UI_FONT_SEMIBOLD,
            ..canvas::Text::default()
        });
        frame.fill_text(canvas::Text {
            content: self.local_name.clone(),
            position: Point::new((local_pos.x - 28.0).max(12.0), local_pos.y + 28.0),
            color: th_t.text_primary,
            size: iced::Pixels(11.5),
            font: th::UI_FONT_MEDIUM,
            ..canvas::Text::default()
        });
        frame.fill_text(canvas::Text {
            content: self.local_ip.clone(),
            position: Point::new((local_pos.x - 32.0).max(12.0), local_pos.y + 44.0),
            color: th_t.text_muted,
            size: iced::Pixels(9.5),
            font: th::NUMERIC_FONT,
            ..canvas::Text::default()
        });

        vec![frame.into_geometry()]
    }
}

pub fn view_topology_graph<'a, M: 'a>(
    local_name: String,
    local_ip: String,
    transport: String,
    peers: Vec<TopoPeerNode>,
    anim_phase: f32,
) -> Element<'a, M> {
    canvas::Canvas::new(TopologyGraphProgram {
        local_name,
        local_ip,
        transport,
        peers,
        anim_phase,
    })
    .width(Length::Fill)
    .height(Length::Fixed(236.0))
    .into()
}

// ---------------------------------------------------------------------------
// 3. RTT Sparkline Chart
// ---------------------------------------------------------------------------

struct RttSparklineProgram {
    samples: Vec<u32>,
    accent: Color,
}

impl<M> canvas::Program<M> for RttSparklineProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let t = th::c();
        let mut frame = Frame::new(renderer, bounds.size());
        let w = bounds.width;
        let h = bounds.height;

        let bg = Path::rounded_rectangle(Point::ORIGIN, Size::new(w, h), t.radius_sm.into());
        frame.fill(&bg, t.bg_recessed);
        frame.stroke(
            &bg,
            Stroke::default().with_color(t.border_subtle).with_width(1.0),
        );

        let pad_x = 12.0;
        let pad_y = 18.0;
        let plot_w = (w - pad_x * 2.0).max(1.0);
        let plot_h = (h - pad_y - 10.0).max(1.0);

        if self.samples.len() < 2 {
            frame.fill_text(canvas::Text {
                content: "RTT 采样中...".to_string(),
                position: Point::new(pad_x, h * 0.5 - 7.0),
                color: t.text_muted,
                size: iced::Pixels(11.0),
                font: th::UI_FONT,
                ..canvas::Text::default()
            });
            return vec![frame.into_geometry()];
        }

        let min_v = *self.samples.iter().min().unwrap_or(&0);
        let max_v = (*self.samples.iter().max().unwrap_or(&100)).max(min_v + 20);
        let avg_v = self.samples.iter().map(|&v| v as u64).sum::<u64>() / self.samples.len() as u64;
        let cur_v = *self.samples.last().unwrap_or(&0);

        let pts: Vec<Point> = self
            .samples
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let x = pad_x + plot_w * (i as f32 / (self.samples.len() - 1) as f32);
                let norm = ((v - min_v) as f32 / (max_v - min_v) as f32).clamp(0.0, 1.0);
                let y = pad_y + plot_h * (1.0 - norm);
                Point::new(x, y)
            })
            .collect();

        // Fill polygon
        let fill_path = Path::new(|b| {
            b.move_to(Point::new(pts[0].x, pad_y + plot_h));
            for p in &pts {
                b.line_to(*p);
            }
            b.line_to(Point::new(pts.last().unwrap().x, pad_y + plot_h));
            b.close();
        });
        frame.fill(&fill_path, Color { a: 0.14, ..self.accent });

        let stroke_path = Path::new(|b| {
            b.move_to(pts[0]);
            for p in &pts[1..] {
                b.line_to(*p);
            }
        });
        frame.stroke(
            &stroke_path,
            Stroke::default().with_color(self.accent).with_width(1.8),
        );
        if let Some(last) = pts.last() {
            frame.fill(&Path::circle(*last, 3.0), self.accent);
        }

        frame.fill_text(canvas::Text {
            content: format!("RTT  cur {cur_v}ms  ·  avg {avg_v}ms  ·  min {min_v}ms"),
            position: Point::new(pad_x, 4.0),
            color: t.text_muted,
            size: iced::Pixels(9.5),
            font: th::NUMERIC_FONT,
            ..canvas::Text::default()
        });

        vec![frame.into_geometry()]
    }
}

pub fn view_rtt_sparkline<'a, M: 'a>(rtt_history: &[u32], accent: Color) -> Element<'a, M> {
    canvas::Canvas::new(RttSparklineProgram {
        samples: rtt_history.to_vec(),
        accent,
    })
    .width(Length::Fill)
    .height(Length::Fixed(72.0))
    .into()
}
