//! Declarative Plugin UI specification (12 safe primitives), validation, and local draft state.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Maximum total UI nodes permitted in a single plugin slot spec.
pub const MAX_PLUGIN_UI_NODES: usize = 256;
/// Maximum container nesting depth permitted in a single plugin slot spec.
pub const MAX_PLUGIN_UI_DEPTH: usize = 16;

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

/// Validates node count cap, nesting depth, finite numeric values, and control IDs.
pub fn validate_ui_spec(nodes: &[UiNode]) -> Result<(), String> {
    fn walk(nodes: &[UiNode], depth: usize, total: &mut usize) -> Result<(), String> {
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
                | UiNode::Card { children, .. } => walk(children, depth + 1, total)?,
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
                UiNode::Divider | UiNode::Text { .. } | UiNode::Badge { .. } => {}
            }
        }
        Ok(())
    }

    let mut total = 0usize;
    walk(nodes, 1, &mut total)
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
                    | UiNode::Button { .. } => {}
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
}
