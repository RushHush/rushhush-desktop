//! Declarative Plugin UI specification (safe primitives + V2 2D Canvas & TextureCanvas),
//! validation, and local draft state.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::plugin_ipc::{sanitize_canvas_id, MAX_SHM_HEIGHT, MAX_SHM_WIDTH};

/// Maximum total UI nodes permitted in a single plugin slot spec.
pub const MAX_PLUGIN_UI_NODES: usize = 256;
/// Maximum container nesting depth permitted in a single plugin slot spec.
pub const MAX_PLUGIN_UI_DEPTH: usize = 16;
/// Maximum 2D vector draw commands permitted in a single `Canvas` node or `canvas_publish` call.
pub const MAX_CANVAS_COMMANDS: usize = 512;
/// Maximum cumulative 2D vector draw commands across all `Canvas` nodes in one slot spec.
pub const MAX_SPEC_CANVAS_COMMANDS: usize = 2048;
/// Maximum points in a single `CanvasDrawCommand::Polyline`.
pub const MAX_CANVAS_POLYLINE_POINTS: usize = 256;
/// Maximum UTF-8 byte length of a `CanvasDrawCommand::Text` label.
pub const MAX_CANVAS_TEXT_LEN: usize = 256;
/// Maximum logical width or height for a 2D vector `Canvas`.
pub const MAX_CANVAS_DIM: u32 = 4096;
/// Maximum stroke width for 2D vector draw commands.
pub const MAX_CANVAS_STROKE_WIDTH: f32 = 64.0;

fn default_alpha() -> u8 {
    255
}

fn default_stroke_width() -> f32 {
    1.5
}

fn default_canvas_font_size() -> f32 {
    12.0
}

/// RGBA8 color for 2D Canvas vector primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    #[serde(default = "default_alpha")]
    pub a: u8,
}

impl CanvasColor {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

/// 2D point in logical canvas coordinates `(0..width, 0..height)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasPoint {
    pub x: f32,
    pub y: f32,
}

/// Bounded 2D vector drawing commands rendered natively via `iced::widget::canvas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum CanvasDrawCommand {
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        color: CanvasColor,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
    },
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        #[serde(default)]
        fill: Option<CanvasColor>,
        #[serde(default)]
        stroke: Option<CanvasColor>,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
    },
    Circle {
        cx: f32,
        cy: f32,
        radius: f32,
        #[serde(default)]
        fill: Option<CanvasColor>,
        #[serde(default)]
        stroke: Option<CanvasColor>,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
    },
    Polyline {
        points: Vec<CanvasPoint>,
        color: CanvasColor,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        closed: bool,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        color: CanvasColor,
        #[serde(default = "default_canvas_font_size")]
        size: f32,
    },
}

/// Complete 2D vector draw list published by `ui.mode: "canvas"` Wasm plugins or `UiNode::Canvas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanvasDrawList {
    pub id: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub background: Option<CanvasColor>,
    #[serde(default)]
    pub commands: Vec<CanvasDrawCommand>,
}

fn validate_stroke_width(stroke_width: f32) -> Result<(), String> {
    if !stroke_width.is_finite() || stroke_width <= 0.0 || stroke_width > MAX_CANVAS_STROKE_WIDTH {
        return Err(format!(
            "Canvas strokeWidth {stroke_width} must be finite and in (0, {MAX_CANVAS_STROKE_WIDTH}]"
        ));
    }
    Ok(())
}

/// Validates a single 2D Canvas draw command against numeric finiteness and resource caps.
pub fn validate_canvas_command(cmd: &CanvasDrawCommand) -> Result<(), String> {
    match cmd {
        CanvasDrawCommand::Line {
            x1,
            y1,
            x2,
            y2,
            stroke_width,
            ..
        } => {
            if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
                return Err("Canvas Line coordinates must be finite".to_string());
            }
            validate_stroke_width(*stroke_width)
        }
        CanvasDrawCommand::Rect {
            x,
            y,
            width,
            height,
            stroke_width,
            stroke,
            ..
        } => {
            if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
                return Err("Canvas Rect dimensions must be finite".to_string());
            }
            if *width < 0.0 || *height < 0.0 {
                return Err("Canvas Rect width/height must be non-negative".to_string());
            }
            if stroke.is_some() {
                validate_stroke_width(*stroke_width)?;
            }
            Ok(())
        }
        CanvasDrawCommand::Circle {
            cx,
            cy,
            radius,
            stroke_width,
            stroke,
            ..
        } => {
            if !cx.is_finite() || !cy.is_finite() || !radius.is_finite() {
                return Err("Canvas Circle geometry must be finite".to_string());
            }
            if *radius < 0.0 {
                return Err("Canvas Circle radius must be non-negative".to_string());
            }
            if stroke.is_some() {
                validate_stroke_width(*stroke_width)?;
            }
            Ok(())
        }
        CanvasDrawCommand::Polyline {
            points,
            stroke_width,
            ..
        } => {
            if points.len() < 2 || points.len() > MAX_CANVAS_POLYLINE_POINTS {
                return Err(format!(
                    "Canvas Polyline point count {} outside 2..={MAX_CANVAS_POLYLINE_POINTS}",
                    points.len()
                ));
            }
            if points.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
                return Err("Canvas Polyline points must be finite".to_string());
            }
            validate_stroke_width(*stroke_width)
        }
        CanvasDrawCommand::Text {
            x, y, text, size, ..
        } => {
            if !x.is_finite() || !y.is_finite() || !size.is_finite() {
                return Err("Canvas Text coordinates and size must be finite".to_string());
            }
            if *size < 6.0 || *size > 128.0 {
                return Err(format!("Canvas Text size {size} outside 6..=128"));
            }
            if text.len() > MAX_CANVAS_TEXT_LEN {
                return Err(format!(
                    "Canvas Text length {} exceeds cap {MAX_CANVAS_TEXT_LEN}",
                    text.len()
                ));
            }
            Ok(())
        }
    }
}

/// Validates a full `CanvasDrawList` (dimensions, id, command count cap, and every command).
pub fn validate_canvas_draw_list(list: &CanvasDrawList) -> Result<(), String> {
    if !sanitize_canvas_id(&list.id) {
        return Err(format!("invalid Canvas id: {:?}", list.id));
    }
    if list.width == 0 || list.width > MAX_CANVAS_DIM {
        return Err(format!(
            "Canvas width {} outside 1..={MAX_CANVAS_DIM}",
            list.width
        ));
    }
    if list.height == 0 || list.height > MAX_CANVAS_DIM {
        return Err(format!(
            "Canvas height {} outside 1..={MAX_CANVAS_DIM}",
            list.height
        ));
    }
    if list.commands.len() > MAX_CANVAS_COMMANDS {
        return Err(format!(
            "Canvas command count {} exceeds cap {MAX_CANVAS_COMMANDS}",
            list.commands.len()
        ));
    }
    for cmd in &list.commands {
        validate_canvas_command(cmd)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PluginSlot {
    VoiceDockAction,
    SettingsPluginPanel,
    WorkspaceCustomTab,
    ChannelContextMenu,
    MemberContextMenu,
    OverlayRow,
    OverlayBadge,
}

impl PluginSlot {
    pub const ALL: [PluginSlot; 7] = [
        PluginSlot::VoiceDockAction,
        PluginSlot::SettingsPluginPanel,
        PluginSlot::WorkspaceCustomTab,
        PluginSlot::ChannelContextMenu,
        PluginSlot::MemberContextMenu,
        PluginSlot::OverlayRow,
        PluginSlot::OverlayBadge,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            PluginSlot::VoiceDockAction => "VoiceDockAction",
            PluginSlot::SettingsPluginPanel => "SettingsPluginPanel",
            PluginSlot::WorkspaceCustomTab => "WorkspaceCustomTab",
            PluginSlot::ChannelContextMenu => "ChannelContextMenu",
            PluginSlot::MemberContextMenu => "MemberContextMenu",
            PluginSlot::OverlayRow => "OverlayRow",
            PluginSlot::OverlayBadge => "OverlayBadge",
        }
    }

    pub fn from_str_name(name: &str) -> Option<Self> {
        match name {
            "VoiceDockAction" => Some(PluginSlot::VoiceDockAction),
            "SettingsPluginPanel" => Some(PluginSlot::SettingsPluginPanel),
            "WorkspaceCustomTab" => Some(PluginSlot::WorkspaceCustomTab),
            "ChannelContextMenu" => Some(PluginSlot::ChannelContextMenu),
            "MemberContextMenu" => Some(PluginSlot::MemberContextMenu),
            "OverlayRow" => Some(PluginSlot::OverlayRow),
            "OverlayBadge" => Some(PluginSlot::OverlayBadge),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiTone {
    #[default]
    Primary,
    Secondary,
    Muted,
    Success,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiButtonStyle {
    Primary,
    #[default]
    Secondary,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UiNode {
    Column {
        #[serde(default)]
        gap: u16,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Row {
        #[serde(default)]
        gap: u16,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Card {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Divider,
    Text {
        text: String,
        #[serde(default)]
        tone: UiTone,
    },
    Badge {
        text: String,
        #[serde(default)]
        tone: UiTone,
    },
    ProgressBar {
        value: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        tone: UiTone,
    },
    Button {
        id: String,
        label: String,
        #[serde(default)]
        style: UiButtonStyle,
        #[serde(default)]
        disabled: bool,
    },
    Toggle {
        id: String,
        label: String,
        value: bool,
        #[serde(default)]
        disabled: bool,
    },
    Slider {
        id: String,
        label: String,
        min: f32,
        max: f32,
        step: f32,
        value: f32,
        #[serde(default)]
        disabled: bool,
    },
    Select {
        id: String,
        label: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        selected: String,
        #[serde(default)]
        disabled: bool,
    },
    TextInput {
        id: String,
        label: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        value: String,
        #[serde(default)]
        disabled: bool,
    },
    /// V2 lightweight 2D vector canvas rendered via `iced::widget::canvas`.
    Canvas {
        id: String,
        width: u32,
        height: u32,
        #[serde(default)]
        background: Option<CanvasColor>,
        #[serde(default)]
        commands: Vec<CanvasDrawCommand>,
    },
    /// V2 OS shared-memory texture canvas bound to `FrameKind::ShmFrame (9)`.
    TextureCanvas {
        id: String,
        width: u32,
        height: u32,
    },
}

/// Counts total nodes recursively inside a UI spec tree.
pub fn count_ui_nodes(nodes: &[UiNode]) -> usize {
    fn walk(nodes: &[UiNode], total: &mut usize) {
        for node in nodes {
            *total = total.saturating_add(1);
            match node {
                UiNode::Column { children, .. }
                | UiNode::Row { children, .. }
                | UiNode::Card { children, .. } => walk(children, total),
                _ => {}
            }
        }
    }
    let mut total = 0usize;
    walk(nodes, &mut total);
    total
}

/// Validates node count cap, nesting depth, finite numeric values, canvas caps, and control IDs.
pub fn validate_ui_spec(nodes: &[UiNode]) -> Result<(), String> {
    fn walk(
        nodes: &[UiNode],
        depth: usize,
        total: &mut usize,
        total_canvas_cmds: &mut usize,
    ) -> Result<(), String> {
        if depth > MAX_PLUGIN_UI_DEPTH {
            return Err(format!("UI spec nesting exceeds max depth {MAX_PLUGIN_UI_DEPTH}"));
        }
        for node in nodes {
            *total += 1;
            if *total > MAX_PLUGIN_UI_NODES {
                return Err(format!("UI spec exceeds max node count {MAX_PLUGIN_UI_NODES}"));
            }
            match node {
                UiNode::Column { children, .. }
                | UiNode::Row { children, .. }
                | UiNode::Card { children, .. } => {
                    walk(children, depth + 1, total, total_canvas_cmds)?
                }
                UiNode::ProgressBar { value, .. } => {
                    if !value.is_finite() {
                        return Err("ProgressBar value must be finite".to_string());
                    }
                }
                UiNode::Button { id, .. }
                | UiNode::Toggle { id, .. }
                | UiNode::Select { id, .. }
                | UiNode::TextInput { id, .. } => {
                    if id.trim().is_empty() {
                        return Err("interactive UiNode id must not be empty".to_string());
                    }
                }
                UiNode::Slider {
                    id,
                    min,
                    max,
                    step,
                    value,
                    ..
                } => {
                    if id.trim().is_empty() {
                        return Err("Slider id must not be empty".to_string());
                    }
                    if !min.is_finite() || !max.is_finite() || !step.is_finite() || !value.is_finite() {
                        return Err("Slider numeric fields must be finite".to_string());
                    }
                    if min > max {
                        return Err("Slider min must be <= max".to_string());
                    }
                }
                UiNode::Canvas {
                    id,
                    width,
                    height,
                    background,
                    commands,
                } => {
                    let list = CanvasDrawList {
                        id: id.clone(),
                        width: *width,
                        height: *height,
                        background: *background,
                        commands: commands.clone(),
                    };
                    validate_canvas_draw_list(&list)?;
                    *total_canvas_cmds = total_canvas_cmds.saturating_add(commands.len());
                    if *total_canvas_cmds > MAX_SPEC_CANVAS_COMMANDS {
                        return Err(format!(
                            "total Canvas commands across UI spec exceed cap {MAX_SPEC_CANVAS_COMMANDS}"
                        ));
                    }
                }
                UiNode::TextureCanvas { id, width, height } => {
                    if !sanitize_canvas_id(id) {
                        return Err(format!("invalid TextureCanvas id: {id:?}"));
                    }
                    if *width == 0 || *width > MAX_SHM_WIDTH {
                        return Err(format!(
                            "TextureCanvas width {width} outside 1..={MAX_SHM_WIDTH}"
                        ));
                    }
                    if *height == 0 || *height > MAX_SHM_HEIGHT {
                        return Err(format!(
                            "TextureCanvas height {height} outside 1..={MAX_SHM_HEIGHT}"
                        ));
                    }
                }
                UiNode::Divider | UiNode::Text { .. } | UiNode::Badge { .. } => {}
            }
        }
        Ok(())
    }

    let mut total = 0usize;
    let mut total_canvas_cmds = 0usize;
    walk(nodes, 1, &mut total, &mut total_canvas_cmds)
}

#[derive(Debug, Clone, PartialEq)]
enum DraftValue {
    Text(String),
    Slider(f32),
    Toggle(bool),
    Select(String),
}

/// Optimistic local draft values for plugin UI controls, keyed by `(plugin_id, slot, control_id)`.
#[derive(Debug, Clone, Default)]
pub struct PluginUiDrafts {
    entries: BTreeMap<(String, PluginSlot, String), DraftValue>,
}

impl PluginUiDrafts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_text(&self, plugin_id: &str, slot: PluginSlot, control_id: &str) -> Option<&str> {
        match self
            .entries
            .get(&(plugin_id.to_string(), slot, control_id.to_string()))
        {
            Some(DraftValue::Text(v)) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn set_text(
        &mut self,
        plugin_id: impl Into<String>,
        slot: PluginSlot,
        control_id: impl Into<String>,
        value: impl Into<String>,
    ) {
        self.entries.insert(
            (plugin_id.into(), slot, control_id.into()),
            DraftValue::Text(value.into()),
        );
    }

    pub fn get_slider(&self, plugin_id: &str, slot: PluginSlot, control_id: &str) -> Option<f32> {
        match self
            .entries
            .get(&(plugin_id.to_string(), slot, control_id.to_string()))
        {
            Some(DraftValue::Slider(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn set_slider(
        &mut self,
        plugin_id: impl Into<String>,
        slot: PluginSlot,
        control_id: impl Into<String>,
        value: f32,
    ) {
        self.entries.insert(
            (plugin_id.into(), slot, control_id.into()),
            DraftValue::Slider(value),
        );
    }

    pub fn get_toggle(&self, plugin_id: &str, slot: PluginSlot, control_id: &str) -> Option<bool> {
        match self
            .entries
            .get(&(plugin_id.to_string(), slot, control_id.to_string()))
        {
            Some(DraftValue::Toggle(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn set_toggle(
        &mut self,
        plugin_id: impl Into<String>,
        slot: PluginSlot,
        control_id: impl Into<String>,
        value: bool,
    ) {
        self.entries.insert(
            (plugin_id.into(), slot, control_id.into()),
            DraftValue::Toggle(value),
        );
    }

    pub fn get_select(&self, plugin_id: &str, slot: PluginSlot, control_id: &str) -> Option<&str> {
        match self
            .entries
            .get(&(plugin_id.to_string(), slot, control_id.to_string()))
        {
            Some(DraftValue::Select(v)) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn set_select(
        &mut self,
        plugin_id: impl Into<String>,
        slot: PluginSlot,
        control_id: impl Into<String>,
        value: impl Into<String>,
    ) {
        self.entries.insert(
            (plugin_id.into(), slot, control_id.into()),
            DraftValue::Select(value.into()),
        );
    }

    pub fn clear_plugin(&mut self, plugin_id: &str) {
        self.entries.retain(|(pid, _, _), _| pid != plugin_id);
    }

    pub fn clear_slot(&mut self, plugin_id: &str, slot: PluginSlot) {
        self.entries
            .retain(|(pid, s, _), _| !(pid == plugin_id && *s == slot));
    }

    /// Removes draft entries for `(plugin_id, slot)` whose `control_id` is absent from `nodes`.
    pub fn prune_missing(&mut self, plugin_id: &str, slot: PluginSlot, nodes: &[UiNode]) {
        fn collect_ids(nodes: &[UiNode], ids: &mut BTreeSet<String>) {
            for node in nodes {
                match node {
                    UiNode::Column { children, .. }
                    | UiNode::Row { children, .. }
                    | UiNode::Card { children, .. } => collect_ids(children, ids),
                    UiNode::Toggle { id, .. }
                    | UiNode::Slider { id, .. }
                    | UiNode::Select { id, .. }
                    | UiNode::TextInput { id, .. } => {
                        ids.insert(id.clone());
                    }
                    UiNode::Divider
                    | UiNode::Text { .. }
                    | UiNode::Badge { .. }
                    | UiNode::ProgressBar { .. }
                    | UiNode::Button { .. }
                    | UiNode::Canvas { .. }
                    | UiNode::TextureCanvas { .. } => {}
                }
            }
        }
        let mut valid_ids = BTreeSet::new();
        collect_ids(nodes, &mut valid_ids);
        self.entries
            .retain(|(pid, s, cid), _| pid != plugin_id || *s != slot || valid_ids.contains(cid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_oversize_spec() {
        let nodes: Vec<UiNode> = (0..=MAX_PLUGIN_UI_NODES)
            .map(|i| UiNode::Text {
                text: format!("n-{i}"),
                tone: UiTone::Primary,
            })
            .collect();
        assert_eq!(count_ui_nodes(&nodes), MAX_PLUGIN_UI_NODES + 1);
        assert!(validate_ui_spec(&nodes).is_err());
    }

    #[test]
    fn validate_accepts_all_12_primitives() {
        let nodes = vec![UiNode::Card {
            title: Some("Demo".into()),
            children: vec![UiNode::Column {
                gap: 6,
                children: vec![
                    UiNode::Row {
                        gap: 4,
                        children: vec![
                            UiNode::Text {
                                text: "Hello".into(),
                                tone: UiTone::Secondary,
                            },
                            UiNode::Badge {
                                text: "OK".into(),
                                tone: UiTone::Success,
                            },
                        ],
                    },
                    UiNode::Divider,
                    UiNode::ProgressBar {
                        value: 0.5,
                        label: Some("50%".into()),
                        tone: UiTone::Primary,
                    },
                    UiNode::Button {
                        id: "b1".into(),
                        label: "Go".into(),
                        style: UiButtonStyle::Primary,
                        disabled: false,
                    },
                    UiNode::Toggle {
                        id: "t1".into(),
                        label: "Enabled".into(),
                        value: true,
                        disabled: false,
                    },
                    UiNode::Slider {
                        id: "s1".into(),
                        label: "Vol".into(),
                        min: 0.0,
                        max: 1.0,
                        step: 0.1,
                        value: 0.7,
                        disabled: false,
                    },
                    UiNode::Select {
                        id: "sel1".into(),
                        label: "Mode".into(),
                        options: vec!["A".into(), "B".into()],
                        selected: "A".into(),
                        disabled: false,
                    },
                    UiNode::TextInput {
                        id: "in1".into(),
                        label: "Name".into(),
                        placeholder: "Type".into(),
                        value: "".into(),
                        disabled: false,
                    },
                ],
            }],
        }];
        assert_eq!(count_ui_nodes(&nodes), 12);
        assert!(validate_ui_spec(&nodes).is_ok());

        let json = serde_json::to_string(&nodes).expect("serialize");
        let back: Vec<UiNode> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, nodes);
    }

    #[test]
    fn drafts_store_and_prune_missing() {
        let mut drafts = PluginUiDrafts::new();
        let slot = PluginSlot::SettingsPluginPanel;
        drafts.set_text("p1", slot, "in1", "hello");
        drafts.set_slider("p1", slot, "s1", 0.42);
        drafts.set_toggle("p1", slot, "t1", true);
        drafts.set_select("p1", slot, "sel1", "B");

        assert_eq!(drafts.get_text("p1", slot, "in1"), Some("hello"));
        assert_eq!(drafts.get_slider("p1", slot, "s1"), Some(0.42));
        assert_eq!(drafts.get_toggle("p1", slot, "t1"), Some(true));
        assert_eq!(drafts.get_select("p1", slot, "sel1"), Some("B"));

        let spec = vec![UiNode::TextInput {
            id: "in1".into(),
            label: "Name".into(),
            placeholder: "".into(),
            value: "".into(),
            disabled: false,
        }];
        drafts.prune_missing("p1", slot, &spec);
        assert_eq!(drafts.get_text("p1", slot, "in1"), Some("hello"));
        assert_eq!(drafts.get_slider("p1", slot, "s1"), None);
        assert_eq!(drafts.get_toggle("p1", slot, "t1"), None);
        assert_eq!(drafts.get_select("p1", slot, "sel1"), None);

        drafts.clear_plugin("p1");
        assert_eq!(drafts.get_text("p1", slot, "in1"), None);
    }

    #[test]
    fn canvas_and_texture_canvas_validation_and_serde_roundtrip() {
        let nodes = vec![
            UiNode::Canvas {
                id: "latency_graph".into(),
                width: 320,
                height: 120,
                background: Some(CanvasColor::rgb(24, 24, 28)),
                commands: vec![
                    CanvasDrawCommand::Line {
                        x1: 0.0,
                        y1: 100.0,
                        x2: 320.0,
                        y2: 100.0,
                        color: CanvasColor::rgba(120, 120, 130, 180),
                        stroke_width: 1.0,
                    },
                    CanvasDrawCommand::Rect {
                        x: 10.0,
                        y: 10.0,
                        width: 40.0,
                        height: 20.0,
                        fill: Some(CanvasColor::rgb(46, 204, 113)),
                        stroke: Some(CanvasColor::rgb(255, 255, 255)),
                        stroke_width: 1.5,
                    },
                    CanvasDrawCommand::Circle {
                        cx: 160.0,
                        cy: 60.0,
                        radius: 12.0,
                        fill: Some(CanvasColor::rgb(52, 152, 219)),
                        stroke: None,
                        stroke_width: 1.0,
                    },
                    CanvasDrawCommand::Polyline {
                        points: vec![
                            CanvasPoint { x: 0.0, y: 80.0 },
                            CanvasPoint { x: 80.0, y: 50.0 },
                            CanvasPoint { x: 160.0, y: 70.0 },
                        ],
                        color: CanvasColor::rgb(46, 204, 113),
                        stroke_width: 2.0,
                        closed: false,
                    },
                    CanvasDrawCommand::Text {
                        x: 12.0,
                        y: 12.0,
                        text: "RTT 18ms".into(),
                        color: CanvasColor::rgb(240, 240, 245),
                        size: 12.0,
                    },
                ],
            },
            UiNode::TextureCanvas {
                id: "screenshare_preview".into(),
                width: 640,
                height: 360,
            },
        ];
        assert!(validate_ui_spec(&nodes).is_ok());
        let json = serde_json::to_string(&nodes).expect("serialize");
        let back: Vec<UiNode> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, nodes);

        // Exceed command cap
        let too_many_cmds: Vec<CanvasDrawCommand> = (0..=MAX_CANVAS_COMMANDS)
            .map(|i| CanvasDrawCommand::Line {
                x1: 0.0,
                y1: i as f32,
                x2: 10.0,
                y2: i as f32,
                color: CanvasColor::rgb(255, 255, 255),
                stroke_width: 1.0,
            })
            .collect();
        assert!(validate_ui_spec(&[UiNode::Canvas {
            id: "overflow".into(),
            width: 100,
            height: 100,
            background: None,
            commands: too_many_cmds,
        }])
        .is_err());

        // Non-finite coordinate rejected
        assert!(validate_ui_spec(&[UiNode::Canvas {
            id: "nan".into(),
            width: 100,
            height: 100,
            background: None,
            commands: vec![CanvasDrawCommand::Circle {
                cx: f32::NAN,
                cy: 10.0,
                radius: 5.0,
                fill: None,
                stroke: Some(CanvasColor::rgb(255, 0, 0)),
                stroke_width: 1.0,
            }],
        }])
        .is_err());

        // Invalid TextureCanvas id / oversized dim rejected
        assert!(validate_ui_spec(&[UiNode::TextureCanvas {
            id: "../bad".into(),
            width: 320,
            height: 180,
        }])
        .is_err());
        assert!(validate_ui_spec(&[UiNode::TextureCanvas {
            id: "ok".into(),
            width: MAX_SHM_WIDTH + 1,
            height: 180,
        }])
        .is_err());
    }
}
