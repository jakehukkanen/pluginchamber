use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{Rect, UiNode, UiTreeSnapshot};

/// Configuration controlling zero-token Tier 1 layout lint thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintConfig {
    /// Allowed protrusion outside `[0..window_w, 0..window_h]` in physical pixels.
    #[serde(default = "default_viewport_tol")]
    pub viewport_tolerance_px: f32,
    /// Allowed discrepancy between plugin-reported physical window size and host X11 window geometry.
    #[serde(default = "default_host_size_tol")]
    pub host_size_tolerance_px: u32,
    /// Minimum overlapping area (in physical px²) required to flag two siblings as overlapping.
    #[serde(default = "default_min_overlap_area")]
    pub min_overlap_area_px2: f32,
    /// Roles excluded from sibling-overlap checks (e.g., intentional floating popovers/overlays).
    #[serde(default = "default_ignore_roles")]
    pub ignore_roles: Vec<String>,
}

fn default_viewport_tol() -> f32 {
    1.0
}

fn default_host_size_tol() -> u32 {
    2
}

fn default_min_overlap_area() -> f32 {
    4.0
}

fn default_ignore_roles() -> Vec<String> {
    vec![
        "overlay".into(),
        "popover".into(),
        "tooltip".into(),
        "backdrop".into(),
    ]
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            viewport_tolerance_px: default_viewport_tol(),
            host_size_tolerance_px: default_host_size_tol(),
            min_overlap_area_px2: default_min_overlap_area(),
            ignore_roles: default_ignore_roles(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintIssueKind {
    HostWindowSizeMismatch,
    OutOfViewport,
    ZeroSizeInteractive,
    TextClipped,
    SiblingOverlap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LintIssue {
    pub severity: LintSeverity,
    pub kind: LintIssueKind,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_node_id: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds_physical: Option<Rect>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LintReport {
    pub clean: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub checked_nodes: usize,
    pub issues: Vec<LintIssue>,
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "knob" | "button" | "slider" | "dropdown" | "toggle" | "checkbox" | "input" | "tab"
    )
}

fn is_leaf_overlap_candidate(role: &str) -> bool {
    is_interactive_role(role) || role.eq_ignore_ascii_case("label")
}

/// Run structural & geometric layout lint checks on a live `UiTreeSnapshot`.
pub fn lint_snapshot(
    snapshot: &UiTreeSnapshot,
    host_window_size_physical: Option<[u32; 2]>,
    config: &LintConfig,
) -> LintReport {
    let mut issues = Vec::new();
    let ignore_roles: HashSet<String> = config
        .ignore_roles
        .iter()
        .map(|r| r.to_ascii_lowercase())
        .collect();

    // 1. Compare plugin-reported physical window size against actual host X11 geometry.
    if let Some([hw, hh]) = host_window_size_physical {
        let [pw, ph] = snapshot.window_size_physical;
        let dw = pw.abs_diff(hw);
        let dh = ph.abs_diff(hh);
        if dw > config.host_size_tolerance_px || dh > config.host_size_tolerance_px {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                kind: LintIssueKind::HostWindowSizeMismatch,
                node_id: "<window>".into(),
                peer_node_id: None,
                message: format!(
                    "plugin physical window size {pw}x{ph} differs from host X11 window {hw}x{hh} (tolerance {}px)",
                    config.host_size_tolerance_px
                ),
                bounds_physical: Some(Rect::new(0.0, 0.0, pw as f32, ph as f32)),
            });
        }
    }

    let win_w = snapshot.window_size_physical[0] as f32;
    let win_h = snapshot.window_size_physical[1] as f32;
    let tol = config.viewport_tolerance_px;

    let mut checked_nodes = 0usize;
    let mut overlap_candidates: Vec<&UiNode> = Vec::new();

    for node in &snapshot.nodes {
        if !node.visible || node.lint_ignore {
            continue;
        }
        if ignore_roles.contains(&node.role.to_ascii_lowercase()) {
            continue;
        }
        checked_nodes += 1;

        let b = node.bounds_physical;

        // 2. Zero-size visible interactive controls.
        if is_interactive_role(&node.role) && b.is_empty() {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                kind: LintIssueKind::ZeroSizeInteractive,
                node_id: node.id.clone(),
                peer_node_id: None,
                message: format!(
                    "visible interactive {} '{}' collapsed to {:.1}x{:.1}px",
                    node.role, node.id, b.width, b.height
                ),
                bounds_physical: Some(b),
            });
            continue;
        }

        // 3. Out-of-viewport visible widgets.
        if !b.is_empty()
            && win_w > 0.0
            && win_h > 0.0
            && (b.x < -tol || b.y < -tol || b.right() > win_w + tol || b.bottom() > win_h + tol)
        {
            issues.push(LintIssue {
                severity: LintSeverity::Error,
                kind: LintIssueKind::OutOfViewport,
                node_id: node.id.clone(),
                peer_node_id: None,
                message: format!(
                    "{} '{}' ({:.1},{:.1} {:.1}x{:.1}) extends outside viewport {:.0}x{:.0}",
                    node.role, node.id, b.x, b.y, b.width, b.height, win_w, win_h
                ),
                bounds_physical: Some(b),
            });
        }

        // 4. Clipped text (measured text bounds exceeding widget container bounds).
        if let Some(tb) = node.text_bounds_physical
            && !b.is_empty()
            && !tb.is_empty()
            && (tb.x < b.x - tol
                || tb.y < b.y - tol
                || tb.right() > b.right() + tol
                || tb.bottom() > b.bottom() + tol)
        {
            issues.push(LintIssue {
                severity: LintSeverity::Warning,
                kind: LintIssueKind::TextClipped,
                node_id: node.id.clone(),
                peer_node_id: None,
                message: format!(
                    "text in '{}' ({:.1}x{:.1}) overflows node bounds ({:.1}x{:.1})",
                    node.id, tb.width, tb.height, b.width, b.height
                ),
                bounds_physical: Some(tb),
            });
        }

        if !b.is_empty() && is_leaf_overlap_candidate(&node.role) {
            overlap_candidates.push(node);
        }
    }

    // 5. Scoped sibling overlap checks (same parent_id and same z_index only).
    for i in 0..overlap_candidates.len() {
        let a = overlap_candidates[i];
        for b in &overlap_candidates[i + 1..] {
            if a.parent_id != b.parent_id || a.z_index != b.z_index {
                continue;
            }
            let area = a.bounds_physical.intersection_area(b.bounds_physical);
            if area > config.min_overlap_area_px2 {
                issues.push(LintIssue {
                    severity: LintSeverity::Error,
                    kind: LintIssueKind::SiblingOverlap,
                    node_id: a.id.clone(),
                    peer_node_id: Some(b.id.clone()),
                    message: format!(
                        "sibling {} '{}' overlaps {} '{}' by {:.1} px²",
                        a.role, a.id, b.role, b.id, area
                    ),
                    bounds_physical: Some(a.bounds_physical),
                });
            }
        }
    }

    let error_count = issues
        .iter()
        .filter(|i| i.severity == LintSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.severity == LintSeverity::Warning)
        .count();
    LintReport {
        clean: issues.is_empty(),
        error_count,
        warning_count,
        checked_nodes,
        issues,
    }
}
