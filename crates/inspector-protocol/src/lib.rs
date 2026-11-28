//! Framework-agnostic Tier 1 UI inspector protocol for `pluginchamber`.
//!
//! Licensed under `MIT OR Apache-2.0` so proprietary or permissively licensed
//! audio plugins can opt into semantic UI inspection without GPL constraints.

pub mod lint;
pub mod selector;

use serde::{Deserialize, Serialize};

pub use lint::{LintConfig, LintIssue, LintIssueKind, LintReport, LintSeverity, lint_snapshot};
pub use selector::{Selector, SelectorError, SelectorTerm};

/// Current wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable pointing to the host-owned Unix domain listener socket.
pub const INSPECTOR_SOCK_ENV: &str = "PLUGINCHAMBER_INSPECTOR_SOCK";

/// Axis-aligned rectangle in window-local coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn center_i32(self) -> (i32, i32) {
        let (cx, cy) = self.center();
        (cx.round() as i32, cy.round() as i32)
    }

    pub fn is_empty(self) -> bool {
        !(self.width > 0.0 && self.height > 0.0)
    }

    pub fn intersection_area(self, other: Rect) -> f32 {
        let ix1 = self.x.max(other.x);
        let iy1 = self.y.max(other.y);
        let ix2 = self.right().min(other.right());
        let iy2 = self.bottom().min(other.bottom());
        if ix2 > ix1 && iy2 > iy1 {
            (ix2 - ix1) * (iy2 - iy1)
        } else {
            0.0
        }
    }

    pub fn intersects(self, other: Rect) -> bool {
        self.intersection_area(other) > 0.0
    }
}

fn default_true() -> bool {
    true
}

fn default_opacity() -> f32 {
    1.0
}

/// Semantic snapshot of a single widget in a plugin's live UI tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiNode {
    /// Stable identifier within the plugin editor (e.g., `"osc1_en"`, `"mod_src:modseq1"`).
    pub id: String,
    /// Optional parent node identifier (used by sibling-overlap linting).
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Semantic role (e.g., `"knob"`, `"button"`, `"slider"`, `"dropdown"`, `"label"`, `"panel"`, `"canvas"`, `"overlay"`).
    pub role: String,
    /// Optional bound plugin parameter ID (matches `ParamInfo.id` when bound to a host parameter).
    #[serde(default)]
    pub param_id: Option<String>,
    /// Visible label or formatted value text, if any.
    #[serde(default)]
    pub text: Option<String>,
    /// Window-local bounding box in physical X11 pixels (used directly for XTest clicking/dragging).
    pub bounds_physical: Rect,
    /// Window-local bounding box in logical (unscaled) UI units.
    #[serde(default)]
    pub bounds_logical: Rect,
    /// Optional measured text bounding box in physical pixels (enables clipped-text linting).
    #[serde(default)]
    pub text_bounds_physical: Option<Rect>,
    /// Whether the widget is currently visible in the layout.
    #[serde(default = "default_true")]
    pub visible: bool,
    /// Whether the widget is currently interactive/enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Effective opacity in `0.0..=1.0` (e.g., dimmed panels report `< 1.0`).
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    /// Opt-out flag for intentional overlapping/decorative elements during layout linting.
    #[serde(default)]
    pub lint_ignore: bool,
    /// Stacking order among siblings (siblings with differing `z_index` are not flagged as accidental overlaps).
    #[serde(default)]
    pub z_index: i32,
}

/// Full live widget tree snapshot returned by an instrumented plugin editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiTreeSnapshot {
    pub protocol_version: u32,
    pub plugin_id: String,
    pub parent_window_id: u32,
    pub scale_factor: f64,
    pub window_size_physical: [u32; 2],
    pub window_size_logical: [f32; 2],
    pub nodes: Vec<UiNode>,
}

/// Messages sent from the `pluginchamber` host to an instrumented plugin editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostMessage {
    /// Request a fresh semantic snapshot of the plugin's live UI tree.
    DumpTree { request_id: u64 },
}

/// Messages sent from an instrumented plugin editor to the `pluginchamber` host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PluginMessage {
    /// Initial identification handshake sent immediately upon connecting to `PLUGINCHAMBER_INSPECTOR_SOCK`.
    Hello {
        protocol_version: u32,
        parent_window_id: u32,
        plugin_id: String,
    },
    /// Response to `HostMessage::DumpTree`.
    TreeSnapshot {
        request_id: u64,
        snapshot: UiTreeSnapshot,
    },
    /// Error response to a host request.
    Error { request_id: u64, message: String },
}

/// Serialize a message as a single newline-terminated NDJSON line.
pub fn encode_ndjson<T: Serialize>(msg: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    Ok(line)
}

/// Deserialize a single NDJSON line into a protocol message.
pub fn decode_ndjson<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_node(id: &str, role: &str, x: f32, y: f32, w: f32, h: f32) -> UiNode {
        UiNode {
            id: id.into(),
            parent_id: Some("root".into()),
            role: role.into(),
            param_id: None,
            text: None,
            bounds_physical: Rect::new(x, y, w, h),
            bounds_logical: Rect::new(x, y, w, h),
            text_bounds_physical: None,
            visible: true,
            enabled: true,
            opacity: 1.0,
            lint_ignore: false,
            z_index: 0,
        }
    }

    #[test]
    fn test_ndjson_roundtrip() {
        let hello = PluginMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            parent_window_id: 0x00A0_0004,
            plugin_id: "org.pluginchamber.test-synth".into(),
        };
        let line = encode_ndjson(&hello).unwrap();
        assert!(line.ends_with('\n'));
        let decoded: PluginMessage = decode_ndjson(&line).unwrap();
        assert_eq!(decoded, hello);

        let req = HostMessage::DumpTree { request_id: 7 };
        let req_line = encode_ndjson(&req).unwrap();
        let req_dec: HostMessage = decode_ndjson(&req_line).unwrap();
        assert_eq!(req_dec, req);
    }

    #[test]
    fn test_selector_grammar_and_disambiguation() {
        let mut n1 = sample_node("mod_src:modseq1", "button", 10.0, 10.0, 40.0, 20.0);
        n1.text = Some("MS1".into());
        let mut n2 = sample_node("f1_cutoff_knob", "knob", 60.0, 10.0, 40.0, 40.0);
        n2.param_id = Some("f1_cutoff".into());
        n2.text = Some("CUTOFF".into());
        let mut n3 = sample_node("f2_cutoff_knob", "knob", 110.0, 10.0, 40.0, 40.0);
        n3.param_id = Some("f2_cutoff".into());
        n3.text = Some("CUTOFF".into());
        let nodes = vec![n1, n2, n3];

        // Bare colon-containing ID shorthand (matches `mod_src:modseq1`)
        let s_mod = Selector::parse("mod_src:modseq1").unwrap();
        assert_eq!(s_mod.select_unique(&nodes).unwrap().id, "mod_src:modseq1");

        // Explicit `id:` with colon inside ID
        let s_id = Selector::parse("id:mod_src:modseq1").unwrap();
        assert_eq!(s_id.select_unique(&nodes).unwrap().id, "mod_src:modseq1");

        // Parameter selector
        let s_param = Selector::parse("param:f1_cutoff").unwrap();
        assert_eq!(s_param.select_unique(&nodes).unwrap().id, "f1_cutoff_knob");

        // Ambiguous compound selector fails loudly unless indexed
        let s_ambig = Selector::parse("role:knob&text:cutoff").unwrap();
        assert_eq!(s_ambig.select_matches(&nodes).len(), 2);
        assert!(matches!(
            s_ambig.select_unique(&nodes),
            Err(SelectorError::Ambiguous { .. })
        ));

        // Indexed selector disambiguates cleanly
        let s_idx = Selector::parse("role:knob&text:cutoff[1]").unwrap();
        assert_eq!(s_idx.select_unique(&nodes).unwrap().id, "f2_cutoff_knob");
    }

    #[test]
    fn test_layout_linter_rules_and_opt_out() {
        let mut ok_btn = sample_node("btn_a", "button", 10.0, 10.0, 80.0, 30.0);
        ok_btn.text = Some("INIT".into());
        ok_btn.text_bounds_physical = Some(Rect::new(20.0, 15.0, 50.0, 18.0));

        let mut overlap_btn = sample_node("btn_b", "button", 70.0, 10.0, 80.0, 30.0);
        overlap_btn.text = Some("SAVE".into());

        let mut clipped_lbl = sample_node("lbl_clip", "label", 10.0, 60.0, 40.0, 16.0);
        clipped_lbl.text = Some("Very Long Label".into());
        clipped_lbl.text_bounds_physical = Some(Rect::new(10.0, 60.0, 95.0, 16.0));

        let out_of_bounds = sample_node("knob_oob", "knob", 380.0, 10.0, 40.0, 40.0);
        let zero_knob = sample_node("knob_zero", "knob", 10.0, 100.0, 0.0, 20.0);

        // Intentional overlay overlapping btn_a should NOT be flagged
        let overlay = sample_node("tooltip_1", "overlay", 10.0, 10.0, 100.0, 40.0);

        let snap = UiTreeSnapshot {
            protocol_version: PROTOCOL_VERSION,
            plugin_id: "test".into(),
            parent_window_id: 1,
            scale_factor: 1.0,
            window_size_physical: [400, 300],
            window_size_logical: [400.0, 300.0],
            nodes: vec![
                ok_btn,
                overlap_btn,
                clipped_lbl,
                out_of_bounds,
                zero_knob,
                overlay,
            ],
        };

        let report = lint_snapshot(&snap, Some([350, 300]), &LintConfig::default());
        assert!(!report.clean);
        let kinds: Vec<LintIssueKind> = report.issues.iter().map(|i| i.kind).collect();
        assert!(kinds.contains(&LintIssueKind::HostWindowSizeMismatch));
        assert!(kinds.contains(&LintIssueKind::SiblingOverlap));
        assert!(kinds.contains(&LintIssueKind::TextClipped));
        assert!(kinds.contains(&LintIssueKind::OutOfViewport));
        assert!(kinds.contains(&LintIssueKind::ZeroSizeInteractive));
        // Overlay must not appear in any issue
        assert!(!report.issues.iter().any(|i| i.node_id == "tooltip_1"));
    }
}
