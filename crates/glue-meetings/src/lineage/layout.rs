//! Mirko lineage layout geometry (S6-32).
//!
//! This module is the Rust counterpart of the pure layout functions in legacy
//! `frontend/src/components/LineageView.tsx` (`layoutLineage`,
//! `agendaGroupBoxes`, `agendaLabelWidth`, `agendaCanvasWidth`, `edgePath`,
//! `edgeMidpoint`, mail marker placement) and the node style helpers in
//! `frontend/src/components/NodeVisuals.tsx`.
//!
//! All computation happens here; a thin TypeScript island or Askama template
//! only turns the returned geometry into SVG attributes and handles browser
//! interaction. No DOM, database, network or filesystem access happens in this
//! module.
//!
//! # Input
//!
//! [`layout_lineage`] takes an already-visible lineage graph (for example the
//! output of [`crate::lineage::filter::visible_lineage`] or
//! [`crate::lineage::filter::chain_drafts`]). [`layout_visible_lineage`]
//! filters and chains drafts with the S6-31 helpers before laying out, matching
//! the legacy UI pipeline (`filterLineage` → `chainDrafts` → `layoutLineage`).
//!
//! # Depth and lanes (exact legacy algorithm)
//!
//! 1. Edges whose endpoints are not both present are ignored.
//! 2. Depth is longest path over the dependency DAG, assigned with one Kahn
//!    pass. Self-loops do not count towards in-degree. Nodes inside a cycle
//!    keep the deepest acyclic predecessor depth and stay bounded (no
//!    relaxation loop). Isolated nodes stay at depth `0`.
//! 3. Nodes are grouped by trimmed `agenda_item` (missing/empty is an unnamed
//!    band). Bands are ordered numerically and case-insensitively with
//!    [`compare_agenda`] (`5.1.2` before `5.1.10`), with the unnamed band first.
//! 4. Each band owns a contiguous range of lanes; lanes are never shared across
//!    bands. Within a band, nodes are visited by `(depth, id)` order and take
//!    the minimum lane of their in-band predecessors. `revision_of` incoming
//!    edges are preferred; only when no `revision_of` edge exists do other
//!    incoming edges (`merged_into`, `based_on`, `has_draft`, …) drive the
//!    lane. Nodes without a predecessor in their band start on a fresh lane.
//! 5. `x = margin + depth * depth_width` and
//!    `y = margin + band_offset + relative_lane * lane_height`; each band
//!    advances by `lane_count * lane_height + agenda_band_gap`.
//!
//! # Geometry
//!
//! Node boxes use `node_width = 190` and `node_height = 64` while vertical
//! spacing uses `lane_height = 76`. Agenda group boxes wrap their nodes with
//! `agenda_group_padding = 16`; boxes and bands expose their global lane range.
//! Canvas `width` includes the horizontal room reserved for agenda labels at
//! the configured `label_scale` (default `1.0`, clamped to
//! `agenda_label_max_scale = 2.2`), matching `agendaCanvasWidth`; `base_width`
//! is the pre-label width from `layoutLineage`. Minimum canvas size is
//! `320 × 180`, plus `agenda_bottom_label_space = 40` below the lowest box.
//!
//! Edge anchors use `y = node.y + lane_height / 2 - edge_anchor_inset`
//! (`- 8` in legacy). Edges on one lane are straight segments; other edges are
//! cubic Béziers with control points at the horizontal midpoint. Both the
//! structured segments and the legacy SVG path string are returned. Email
//! envelopes sit at the path midpoint; a bulk marker collapses multiple mails
//! and `expanded` lists the stacked marker positions spaced by
//! `mail_expand_step = 24`.
//!
//! # Determinism
//!
//! Nodes are emitted in band order and `(depth, id)` order inside each band,
//! matching legacy `layout.nodes`. Edges keep input order, boxes and bands keep
//! band order, and all maps used for lookups never drive output iteration.
//! Repeated calls produce identical output and all DTOs round-trip through
//! serde JSON.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::lineage::filter::{compare_agenda, normalize_topic, visible_lineage, LineageFilters};
use crate::repository::lineage::{LineageNode, LineageResponse};
use crate::repository::tdocs::MailSummary;

/// Legacy `NODE_WIDTH` (`NodeVisuals.tsx`).
pub const DEFAULT_NODE_WIDTH: f64 = 190.0;
/// Legacy `LANE_HEIGHT` (`NodeVisuals.tsx`).
pub const DEFAULT_LANE_HEIGHT: f64 = 76.0;
/// Legacy `NODE_HEIGHT` (`LANE_HEIGHT - 12`).
pub const DEFAULT_NODE_HEIGHT: f64 = 64.0;
/// Legacy `DEPTH_WIDTH`.
pub const DEFAULT_DEPTH_WIDTH: f64 = 230.0;
/// Legacy `MARGIN`.
pub const DEFAULT_MARGIN: f64 = 52.0;
/// Legacy `AGENDA_GROUP_PADDING`.
pub const DEFAULT_AGENDA_GROUP_PADDING: f64 = 16.0;
/// Legacy `AGENDA_BAND_GAP`.
pub const DEFAULT_AGENDA_BAND_GAP: f64 = 104.0;
/// Legacy `AGENDA_LABEL_MAX_SCALE`.
pub const DEFAULT_AGENDA_LABEL_MAX_SCALE: f64 = 2.2;
/// Legacy `AGENDA_LABEL_CHAR_WIDTH`.
pub const DEFAULT_AGENDA_LABEL_CHAR_WIDTH: f64 = 7.5;
/// Legacy `AGENDA_LABEL_X`.
pub const DEFAULT_AGENDA_LABEL_X: f64 = 2.0;
/// Legacy `AGENDA_LABEL_TOPIC_GAP`.
pub const DEFAULT_AGENDA_LABEL_TOPIC_GAP: f64 = 8.0;
/// Legacy `AGENDA_LABEL_END_PADDING`.
pub const DEFAULT_AGENDA_LABEL_END_PADDING: f64 = 34.0;
/// Legacy `AGENDA_BOTTOM_LABEL_SPACE`.
pub const DEFAULT_AGENDA_BOTTOM_LABEL_SPACE: f64 = 40.0;
/// Legacy minimum canvas width.
pub const DEFAULT_MIN_WIDTH: f64 = 320.0;
/// Legacy minimum canvas height.
pub const DEFAULT_MIN_HEIGHT: f64 = 180.0;
/// Legacy edge anchor inset (`LANE_HEIGHT / 2 - 8`).
pub const DEFAULT_EDGE_ANCHOR_INSET: f64 = 8.0;
/// Legacy expanded mail marker spacing.
pub const DEFAULT_MAIL_EXPAND_STEP: f64 = 24.0;

/// Configurable layout constants. Defaults match the legacy TypeScript layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutOptions {
    /// Node rectangle width (`NODE_WIDTH`).
    pub node_width: f64,
    /// Node rectangle height (`NODE_HEIGHT`).
    pub node_height: f64,
    /// Vertical spacing between lanes (`LANE_HEIGHT`).
    pub lane_height: f64,
    /// Horizontal spacing between depth columns (`DEPTH_WIDTH`).
    pub depth_width: f64,
    /// Outer canvas margin on all sides (`MARGIN`).
    pub margin: f64,
    /// Padding around agenda band nodes (`AGENDA_GROUP_PADDING`).
    pub agenda_group_padding: f64,
    /// Vertical gap after each agenda band (`AGENDA_BAND_GAP`).
    pub agenda_band_gap: f64,
    /// Maximum label scale used by the canvas width reservation.
    pub agenda_label_max_scale: f64,
    /// Conservative per-character label advance width.
    pub agenda_label_char_width: f64,
    /// Label x offset inside a group box.
    pub agenda_label_x: f64,
    /// Gap between agenda number and topic in a label.
    pub agenda_label_topic_gap: f64,
    /// Right-side padding reserved for agenda labels.
    pub agenda_label_end_padding: f64,
    /// Space below the lowest group box for its bottom label.
    pub agenda_bottom_label_space: f64,
    /// Minimum canvas width.
    pub min_width: f64,
    /// Minimum canvas height.
    pub min_height: f64,
    /// Inset from node center to the edge anchor y coordinate.
    pub edge_anchor_inset: f64,
    /// Vertical spacing between expanded individual mail markers.
    pub mail_expand_step: f64,
    /// Agenda label scale used for `LineageLayout::width` (legacy `1 / zoom`
    /// clamped to `agenda_label_max_scale`; `1.0` at default zoom).
    pub label_scale: f64,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            node_width: DEFAULT_NODE_WIDTH,
            node_height: DEFAULT_NODE_HEIGHT,
            lane_height: DEFAULT_LANE_HEIGHT,
            depth_width: DEFAULT_DEPTH_WIDTH,
            margin: DEFAULT_MARGIN,
            agenda_group_padding: DEFAULT_AGENDA_GROUP_PADDING,
            agenda_band_gap: DEFAULT_AGENDA_BAND_GAP,
            agenda_label_max_scale: DEFAULT_AGENDA_LABEL_MAX_SCALE,
            agenda_label_char_width: DEFAULT_AGENDA_LABEL_CHAR_WIDTH,
            agenda_label_x: DEFAULT_AGENDA_LABEL_X,
            agenda_label_topic_gap: DEFAULT_AGENDA_LABEL_TOPIC_GAP,
            agenda_label_end_padding: DEFAULT_AGENDA_LABEL_END_PADDING,
            agenda_bottom_label_space: DEFAULT_AGENDA_BOTTOM_LABEL_SPACE,
            min_width: DEFAULT_MIN_WIDTH,
            min_height: DEFAULT_MIN_HEIGHT,
            edge_anchor_inset: DEFAULT_EDGE_ANCHOR_INSET,
            mail_expand_step: DEFAULT_MAIL_EXPAND_STEP,
            label_scale: 1.0,
        }
    }
}

impl LayoutOptions {
    /// Compute the legacy agenda label scale for a zoom factor:
    /// `min(1 / zoom, AGENDA_LABEL_MAX_SCALE)`.
    pub fn label_scale_for_zoom(&self, zoom: f64) -> f64 {
        if !zoom.is_finite() || zoom <= 0.0 {
            return self.agenda_label_max_scale;
        }
        (1.0 / zoom).min(self.agenda_label_max_scale)
    }

    fn effective_label_scale(&self) -> f64 {
        if !self.label_scale.is_finite() || self.label_scale < 0.0 {
            return 1.0;
        }
        if self.agenda_label_max_scale.is_finite() && self.agenda_label_max_scale > 0.0 {
            self.label_scale.min(self.agenda_label_max_scale)
        } else {
            self.label_scale
        }
    }
}

/// A 2D point in SVG canvas coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Static node flags consumed by the renderer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeFlags {
    pub is_draft: bool,
    pub is_tracked: bool,
    pub is_provisional: bool,
    pub is_hidden: bool,
    pub has_status: bool,
    pub has_notes: bool,
    pub has_badge: bool,
}

/// CSS class tokens for a node (matching legacy `LineageNodeGlyph`).
///
/// Runtime-only classes (`selected`, `new-file`, `recent`) are added by the
/// renderer and intentionally omitted here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStyles {
    /// Decision state class (`state-approved`, `state-merged`, `state-noted`,
    /// `state-idle` or `state-negative`).
    pub state_class: String,
    /// Status/note tint class (`status-tint-*`, `note-tint-note`), or empty.
    pub tint_class: String,
    /// Badge class (`status-badge-*`, `note-badge`), or empty.
    pub badge_class: String,
    /// Complete static `class` attribute tokens in legacy order.
    pub classes: Vec<String>,
}

/// A laid-out lineage node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionedNode {
    /// Node id (`tdoc_number`, or `draft:<artifact_id>`).
    pub id: String,
    /// Legacy node kind (`tdoc` or `draft`).
    pub node_kind: String,
    /// Original lineage node payload.
    pub node: LineageNode,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Longest-path column (0-based).
    pub depth: usize,
    /// Global lane (0-based, contiguous across bands).
    pub lane: usize,
    /// Index into [`LineageLayout::bands`].
    pub band: usize,
    pub flags: NodeFlags,
    pub styles: NodeStyles,
}

/// One straight or cubic Bézier edge segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EdgeSegment {
    Line {
        start: Point,
        end: Point,
    },
    CubicBezier {
        start: Point,
        control1: Point,
        control2: Point,
        end: Point,
    },
}

/// Structured edge geometry plus the legacy SVG path string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeGeometry {
    /// Left-center anchor on the source node.
    pub start: Point,
    /// Left-center anchor on the target node.
    pub end: Point,
    /// Path segments (one line on the same lane, otherwise one cubic Bézier).
    pub segments: Vec<EdgeSegment>,
    /// Legacy SVG `d` attribute string matching `edgePath`.
    pub path: String,
    /// Midpoint used for collapsed/expanded mail envelopes.
    pub midpoint: Point,
}

/// CSS class tokens for an edge (matching legacy `LineageView` path classes).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeStyle {
    pub classes: Vec<String>,
}

/// One expanded individual mail marker position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandedMailMarker {
    pub id: i64,
    pub x: f64,
    pub y: f64,
    pub label: String,
}

/// Envelope marker geometry for an edge carrying mails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeMailMarker {
    /// Legacy `edgeMailKey` (`source->target:kind`).
    pub key: String,
    pub x: f64,
    pub y: f64,
    /// True when multiple mails collapse into one bulk envelope.
    pub bulk: bool,
    pub count: usize,
    /// Aria label for the collapsed envelope or single mail.
    pub label: String,
    pub mail_ids: Vec<i64>,
    /// Individual marker positions used when the bulk envelope is expanded,
    /// stacked top-to-bottom around `y` in edge-email order.
    pub expanded: Vec<ExpandedMailMarker>,
}

/// A laid-out lineage edge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionedEdge {
    /// Stable unique id (`key`, with `#n` suffix only for duplicate edges).
    pub id: String,
    /// Legacy `edgeMailKey` (`source->target:kind`).
    pub key: String,
    /// Input edge order.
    pub index: usize,
    pub source: String,
    pub target: String,
    pub kind: String,
    pub confidence: f64,
    pub verified: bool,
    pub active: bool,
    pub muted: bool,
    pub source_ref: Option<String>,
    /// Band index of the source node.
    pub source_band: usize,
    /// Band index of the target node.
    pub target_band: usize,
    pub geometry: EdgeGeometry,
    pub style: EdgeStyle,
    pub emails: Vec<MailSummary>,
    pub mail_marker: Option<EdgeMailMarker>,
}

/// An agenda band in layout order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaBand {
    /// Band index (same as its index in `LineageLayout::bands`).
    pub band: usize,
    /// Trimmed agenda item, or empty string for the unnamed band.
    pub agenda: String,
    /// Normalized first available topic in layout order.
    pub topic: Option<String>,
    /// Y coordinate of the band's first lane.
    pub y: f64,
    /// Total vertical extent of the band's lanes.
    pub height: f64,
    /// First global lane (inclusive).
    pub lane_start: usize,
    /// One past the last global lane (exclusive).
    pub lane_end: usize,
    /// Number of contiguous lanes owned by this band.
    pub lane_count: usize,
    /// Positioned node ids in layout order.
    pub node_ids: Vec<String>,
}

/// Bounding box for one non-empty agenda item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaGroupBox {
    /// Index into [`LineageLayout::bands`].
    pub band: usize,
    pub agenda: String,
    pub topic: Option<String>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// First global lane in this box (inclusive).
    pub lane_start: usize,
    /// One past the last global lane in this box (exclusive).
    pub lane_end: usize,
    /// Number of lanes covered by this box.
    pub lane_count: usize,
    /// Node ids covered by this box in layout order.
    pub node_ids: Vec<String>,
}

/// Complete deterministic layout for one lineage graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineageLayout {
    /// Positioned nodes in band order and `(depth, id)` order within each band.
    pub nodes: Vec<PositionedNode>,
    /// Positioned edges in input order.
    pub edges: Vec<PositionedEdge>,
    /// Agenda group boxes in band order (unnamed bands have no box).
    pub agenda_groups: Vec<AgendaGroupBox>,
    /// All bands including the unnamed band.
    pub bands: Vec<AgendaBand>,
    /// Final canvas width including agenda label reservation at the effective
    /// `label_scale` (legacy `agendaCanvasWidth`).
    pub width: f64,
    /// Canvas height (legacy `layoutLineage().height`).
    pub height: f64,
    /// Width before agenda label reservation (legacy `layoutLineage().width`).
    pub base_width: f64,
}

/// Lay out a visible lineage graph with default legacy constants.
pub fn layout_lineage(lineage: &LineageResponse) -> LineageLayout {
    layout_lineage_with_options(lineage, &LayoutOptions::default())
}

/// Lay out a visible lineage graph with explicit constants.
pub fn layout_lineage_with_options(
    lineage: &LineageResponse,
    options: &LayoutOptions,
) -> LineageLayout {
    let by_id: HashMap<&str, usize> = lineage
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.tdoc_number.as_str(), index))
        .collect();

    // Keep only edges whose endpoints both exist, preserving input order.
    let mut edges: Vec<(usize, &crate::repository::lineage::LineageEdge)> = Vec::new();
    for (index, edge) in lineage.edges.iter().enumerate() {
        if by_id.contains_key(edge.source.as_str()) && by_id.contains_key(edge.target.as_str()) {
            edges.push((index, edge));
        }
    }

    let mut incoming: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut outgoing: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut indegree: HashMap<&str, usize> = HashMap::new();
    for node in &lineage.nodes {
        indegree.insert(node.tdoc_number.as_str(), 0);
    }
    for (edge_index, (_, edge)) in edges.iter().enumerate() {
        incoming
            .entry(edge.target.as_str())
            .or_default()
            .push(edge_index);
        outgoing
            .entry(edge.source.as_str())
            .or_default()
            .push(edge_index);
        if edge.source != edge.target {
            if let Some(degree) = indegree.get_mut(edge.target.as_str()) {
                *degree += 1;
            }
        }
    }

    // Kahn longest-path pass. The stack order mirrors legacy `queue.pop()`;
    // longest-path depths are independent of any topological processing order.
    let mut depth: HashMap<&str, usize> = HashMap::new();
    let mut stack: Vec<&str> = Vec::new();
    for node in &lineage.nodes {
        let id = node.tdoc_number.as_str();
        depth.insert(id, 0);
        if indegree.get(id).copied().unwrap_or(0) == 0 {
            stack.push(id);
        }
    }
    while let Some(id) = stack.pop() {
        let current_depth = depth.get(id).copied().unwrap_or(0);
        let next_depth = current_depth + 1;
        if let Some(outgoing_edges) = outgoing.get(id) {
            for &edge_index in outgoing_edges {
                let edge = edges[edge_index].1;
                if edge.source == edge.target {
                    continue;
                }
                let target = edge.target.as_str();
                let target_depth = depth.entry(target).or_insert(0);
                if next_depth > *target_depth {
                    *target_depth = next_depth;
                }
                if let Some(remaining) = indegree.get_mut(target) {
                    *remaining = remaining.saturating_sub(1);
                    if *remaining == 0 {
                        stack.push(target);
                    }
                }
            }
        }
    }

    // Group nodes by trimmed agenda item in first-seen order, then order bands
    // numerically and case-insensitively (numeric compare_agenda).
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut group_positions: HashMap<String, usize> = HashMap::new();
    for (index, node) in lineage.nodes.iter().enumerate() {
        let agenda = node
            .agenda_item
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        match group_positions.get(&agenda) {
            Some(&position) => groups[position].1.push(index),
            None => {
                let position = groups.len();
                group_positions.insert(agenda.clone(), position);
                groups.push((agenda, vec![index]));
            }
        }
    }
    groups.sort_by(|left, right| compare_agenda(&left.0, &right.0));

    let mut positioned_nodes: Vec<PositionedNode> = Vec::with_capacity(lineage.nodes.len());
    let mut bands: Vec<AgendaBand> = Vec::with_capacity(groups.len());
    let mut lane_cursor = 0usize;
    let mut band_offset = 0.0f64;

    for (band_index, (agenda, group_node_indices)) in groups.iter().enumerate() {
        let in_group: HashSet<&str> = group_node_indices
            .iter()
            .map(|&index| lineage.nodes[index].tdoc_number.as_str())
            .collect();
        let mut ordered: Vec<usize> = group_node_indices.clone();
        ordered.sort_by(|&left, &right| {
            let left_node = &lineage.nodes[left];
            let right_node = &lineage.nodes[right];
            let left_depth = depth
                .get(left_node.tdoc_number.as_str())
                .copied()
                .unwrap_or(0);
            let right_depth = depth
                .get(right_node.tdoc_number.as_str())
                .copied()
                .unwrap_or(0);
            left_depth
                .cmp(&right_depth)
                .then_with(|| left_node.tdoc_number.cmp(&right_node.tdoc_number))
        });

        let mut relative_lane: HashMap<&str, usize> = HashMap::new();
        let mut next_lane = 0usize;
        let mut band_lanes = 0usize;
        for &node_index in &ordered {
            let node = &lineage.nodes[node_index];
            let node_id = node.tdoc_number.as_str();
            let incoming_edges: Vec<&crate::repository::lineage::LineageEdge> = incoming
                .get(node_id)
                .map(|edge_indices| {
                    edge_indices
                        .iter()
                        .filter_map(|&edge_index| {
                            let edge = edges[edge_index].1;
                            in_group.contains(edge.source.as_str()).then_some(edge)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let baseline_edges: Vec<&crate::repository::lineage::LineageEdge> = incoming_edges
                .iter()
                .copied()
                .filter(|edge| edge.kind == "revision_of")
                .collect();
            let preferred_edges = if baseline_edges.is_empty() {
                incoming_edges
            } else {
                baseline_edges
            };
            let predecessors: Vec<usize> = preferred_edges
                .iter()
                .filter_map(|edge| relative_lane.get(edge.source.as_str()).copied())
                .collect();
            let lane = if predecessors.is_empty() {
                let lane = next_lane;
                next_lane += 1;
                lane
            } else {
                predecessors.into_iter().min().unwrap_or(0)
            };
            relative_lane.insert(node_id, lane);
            band_lanes = band_lanes.max(lane + 1);
        }

        let band_first_node = positioned_nodes.len();
        for &node_index in &ordered {
            let node = &lineage.nodes[node_index];
            let node_id = node.tdoc_number.as_str();
            let lane = relative_lane.get(node_id).copied().unwrap_or(0);
            let node_depth = depth.get(node_id).copied().unwrap_or(0);
            let flags = node_flags(node);
            let styles = node_styles(node);
            positioned_nodes.push(PositionedNode {
                id: node.tdoc_number.clone(),
                node_kind: node.node_kind.clone(),
                node: node.clone(),
                x: options.margin + node_depth as f64 * options.depth_width,
                y: options.margin + band_offset + lane as f64 * options.lane_height,
                width: options.node_width,
                height: options.node_height,
                depth: node_depth,
                lane: lane_cursor + lane,
                band: band_index,
                flags,
                styles,
            });
        }
        let band_slice = &positioned_nodes[band_first_node..];
        let topic = group_topic(band_slice.iter());
        let node_ids = band_slice
            .iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        bands.push(AgendaBand {
            band: band_index,
            agenda: agenda.clone(),
            topic,
            y: options.margin + band_offset,
            height: band_lanes as f64 * options.lane_height,
            lane_start: lane_cursor,
            lane_end: lane_cursor + band_lanes,
            lane_count: band_lanes,
            node_ids,
        });

        lane_cursor += band_lanes;
        band_offset += band_lanes as f64 * options.lane_height + options.agenda_band_gap;
    }

    let agenda_groups = agenda_group_boxes(&positioned_nodes, options);

    let mut base_width = options.min_width;
    for node in &positioned_nodes {
        base_width = base_width.max(node.x + options.node_width + options.margin);
    }
    let mut height = options.min_height;
    for node in &positioned_nodes {
        height = height.max(node.y + options.lane_height);
    }
    for group in &agenda_groups {
        height = height.max(group.y + group.height + options.agenda_bottom_label_space);
    }
    let width = agenda_canvas_width(
        &agenda_groups,
        base_width,
        options.effective_label_scale(),
        options,
    );

    let positioned_by_id: HashMap<&str, usize> = positioned_nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.as_str(), index))
        .collect();

    let mut positioned_edges: Vec<PositionedEdge> = Vec::new();
    let mut edge_keys: HashMap<String, usize> = HashMap::new();
    for (input_index, edge) in lineage.edges.iter().enumerate() {
        let (Some(&source_index), Some(&target_index)) = (
            positioned_by_id.get(edge.source.as_str()),
            positioned_by_id.get(edge.target.as_str()),
        ) else {
            continue;
        };
        let source = &positioned_nodes[source_index];
        let target = &positioned_nodes[target_index];
        let key = format!("{}->{}:{}", edge.source, edge.target, edge.kind);
        let occurrence = edge_keys.entry(key.clone()).or_insert(0);
        *occurrence += 1;
        let id = if *occurrence == 1 {
            key.clone()
        } else {
            format!("{key}#{occurrence}")
        };
        let geometry = edge_geometry(source, target, options);
        let mail_marker = if edge.emails.is_empty() {
            None
        } else {
            Some(mail_marker(edge, &key, geometry.midpoint, options))
        };
        let mut classes = vec![
            "edge".to_owned(),
            edge.kind.clone(),
            if edge.verified {
                "verified".to_owned()
            } else {
                "unverified".to_owned()
            },
        ];
        if !edge.active || edge.muted {
            classes.push("muted".to_owned());
        }
        positioned_edges.push(PositionedEdge {
            id,
            key,
            index: input_index,
            source: edge.source.clone(),
            target: edge.target.clone(),
            kind: edge.kind.clone(),
            confidence: edge.confidence,
            verified: edge.verified,
            active: edge.active,
            muted: edge.muted,
            source_ref: edge.source_ref.clone(),
            source_band: source.band,
            target_band: target.band,
            geometry,
            style: EdgeStyle { classes },
            emails: edge.emails.clone(),
            mail_marker,
        });
    }

    LineageLayout {
        nodes: positioned_nodes,
        edges: positioned_edges,
        agenda_groups,
        bands,
        width,
        height,
        base_width,
    }
}

/// Filter and chain a lineage response with S6-31 helpers, then lay it out.
pub fn layout_visible_lineage(
    lineage: &LineageResponse,
    filters: &LineageFilters,
) -> LineageLayout {
    layout_visible_lineage_with_options(lineage, filters, &LayoutOptions::default())
}

/// Same as [`layout_visible_lineage`] with explicit layout constants.
pub fn layout_visible_lineage_with_options(
    lineage: &LineageResponse,
    filters: &LineageFilters,
    options: &LayoutOptions,
) -> LineageLayout {
    let visible = visible_lineage(lineage, filters);
    layout_lineage_with_options(&visible, options)
}

/// Compute agenda group boxes over positioned nodes, matching legacy
/// `agendaGroupBoxes`.
///
/// Nodes with missing/empty trimmed agenda items are skipped. Boxes appear in
/// first-seen order and wrap the nodes' `(x, y, node_width, node_height)` with
/// `agenda_group_padding`. Topic is the first normalized non-empty topic in
/// node order; the lane range is the min/max global lane of the group's nodes.
pub fn agenda_group_boxes(
    nodes: &[PositionedNode],
    options: &LayoutOptions,
) -> Vec<AgendaGroupBox> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let agenda = node
            .node
            .agenda_item
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        if agenda.is_empty() {
            continue;
        }
        match positions.get(agenda) {
            Some(&position) => groups[position].1.push(index),
            None => {
                let position = groups.len();
                positions.insert(agenda.to_owned(), position);
                groups.push((agenda.to_owned(), vec![index]));
            }
        }
    }

    groups
        .into_iter()
        .map(|(agenda, indices)| {
            let first = &nodes[indices[0]];
            let mut left = f64::INFINITY;
            let mut top = f64::INFINITY;
            let mut right = f64::NEG_INFINITY;
            let mut bottom = f64::NEG_INFINITY;
            let mut lane_start = usize::MAX;
            let mut lane_end = 0usize;
            let mut node_ids = Vec::with_capacity(indices.len());
            for &index in &indices {
                let node = &nodes[index];
                left = left.min(node.x);
                top = top.min(node.y);
                right = right.max(node.x + options.node_width);
                bottom = bottom.max(node.y + options.node_height);
                lane_start = lane_start.min(node.lane);
                lane_end = lane_end.max(node.lane + 1);
                node_ids.push(node.id.clone());
            }
            let lane_count = lane_end.saturating_sub(lane_start);
            let padding = options.agenda_group_padding;
            AgendaGroupBox {
                band: first.band,
                agenda,
                topic: group_topic(indices.iter().map(|&index| &nodes[index])),
                x: left - padding,
                y: top - padding,
                width: right - left + padding * 2.0,
                height: bottom - top + padding * 2.0,
                lane_start,
                lane_end,
                lane_count,
                node_ids,
            }
        })
        .collect()
}

/// Legacy `agendaLabelWidth`: reserved horizontal width for a group label.
pub fn agenda_label_width(group: &AgendaGroupBox, options: &LayoutOptions) -> f64 {
    let agenda = js_string_len(&group.agenda) as f64 * options.agenda_label_char_width;
    let topic = match group.topic.as_deref() {
        Some(topic) if !topic.is_empty() => {
            options.agenda_label_topic_gap
                + js_string_len(topic) as f64 * options.agenda_label_char_width
        }
        _ => 0.0,
    };
    options.agenda_label_x + agenda + topic
}

/// Legacy `agendaCanvasWidth`: grow the base width to fit every agenda label.
pub fn agenda_canvas_width(
    groups: &[AgendaGroupBox],
    base_width: f64,
    label_scale: f64,
    options: &LayoutOptions,
) -> f64 {
    let mut width = base_width;
    for group in groups {
        let right = group.x
            + agenda_label_width(group, options) * label_scale
            + options.agenda_label_end_padding;
        if right > width {
            width = right;
        }
    }
    width
}

fn node_flags(node: &LineageNode) -> NodeFlags {
    let has_status = node
        .node_status
        .as_deref()
        .is_some_and(|status| !status.is_empty());
    let has_notes = node.notes_count > 0;
    NodeFlags {
        is_draft: node.node_kind == "draft",
        is_tracked: node.is_tracked,
        is_provisional: node.is_provisional,
        is_hidden: node.is_hidden,
        has_status,
        has_notes,
        has_badge: has_status || has_notes,
    }
}

fn node_styles(node: &LineageNode) -> NodeStyles {
    let state_class = decision_class(node.decision.as_deref()).to_owned();
    let has_status = node
        .node_status
        .as_deref()
        .is_some_and(|status| !status.is_empty());
    let tint_class = if has_status {
        format!(
            "status-tint-{}",
            node.node_status.as_deref().unwrap_or("").to_lowercase()
        )
    } else if node.notes_count > 0 {
        "note-tint-note".to_owned()
    } else {
        String::new()
    };
    let badge_class = if has_status {
        status_badge_class(node.node_status.as_deref()).to_owned()
    } else if node.notes_count > 0 {
        "note-badge".to_owned()
    } else {
        String::new()
    };
    let mut classes = vec!["node".to_owned(), state_class.clone()];
    if node.is_tracked {
        classes.push("tracked".to_owned());
    }
    if node.is_provisional {
        classes.push("provisional".to_owned());
    }
    if node.node_kind == "draft" {
        classes.push("draft".to_owned());
    }
    if node.is_hidden {
        classes.push("manually-hidden".to_owned());
    }
    if !tint_class.is_empty() {
        classes.push(tint_class.clone());
    }
    NodeStyles {
        state_class,
        tint_class,
        badge_class,
        classes,
    }
}

fn decision_class(decision: Option<&str>) -> &'static str {
    let normalized = decision.unwrap_or("").trim().to_lowercase();
    match normalized.as_str() {
        "approved" | "agreed" | "replied to" => "state-approved",
        "merged" | "revised" => "state-merged",
        "noted" | "postponed" => "state-noted",
        "not treated" | "not pursued" | "reserved" => "state-idle",
        "withdrawn" | "rejected" => "state-negative",
        _ => "state-idle",
    }
}

fn status_badge_class(status: Option<&str>) -> &'static str {
    let normalized = status.unwrap_or("").trim().to_lowercase();
    match normalized.as_str() {
        "object" => "status-badge-object",
        "support" => "status-badge-support",
        "clarify" => "status-badge-clarify",
        _ => "",
    }
}

fn group_topic<'a, I>(nodes: I) -> Option<String>
where
    I: IntoIterator<Item = &'a PositionedNode>,
{
    for node in nodes {
        if let Some(topic) = normalize_topic(node.node.topic.as_deref()) {
            return Some(topic);
        }
    }
    None
}

fn edge_geometry(
    source: &PositionedNode,
    target: &PositionedNode,
    options: &LayoutOptions,
) -> EdgeGeometry {
    let x1 = source.x + options.node_width;
    let y1 = source.y + options.lane_height / 2.0 - options.edge_anchor_inset;
    let x2 = target.x;
    let y2 = target.y + options.lane_height / 2.0 - options.edge_anchor_inset;
    let start = Point::new(x1, y1);
    let end = Point::new(x2, y2);
    let midpoint = Point::new(
        (x1 + x2) / 2.0,
        (source.y + target.y) / 2.0 + options.lane_height / 2.0 - options.edge_anchor_inset,
    );
    if source.lane == target.lane {
        EdgeGeometry {
            start,
            end,
            segments: vec![EdgeSegment::Line { start, end }],
            path: format!("M {} {} L {} {}", x1, y1, x2, y2),
            midpoint,
        }
    } else {
        let mid_x = (x1 + x2) / 2.0;
        let control1 = Point::new(mid_x, y1);
        let control2 = Point::new(mid_x, y2);
        EdgeGeometry {
            start,
            end,
            segments: vec![EdgeSegment::CubicBezier {
                start,
                control1,
                control2,
                end,
            }],
            path: format!(
                "M {} {} C {} {}, {} {}, {} {}",
                x1, y1, mid_x, y1, mid_x, y2, x2, y2
            ),
            midpoint,
        }
    }
}

fn mail_button_label(mail: &MailSummary) -> String {
    format!(
        "Mail: {} from {}",
        mail.subject.as_deref().unwrap_or("(no subject)"),
        mail.from_addr.as_deref().unwrap_or("unknown sender")
    )
}

fn mail_marker(
    edge: &crate::repository::lineage::LineageEdge,
    key: &str,
    midpoint: Point,
    options: &LayoutOptions,
) -> EdgeMailMarker {
    let mails = &edge.emails;
    let count = mails.len();
    let bulk = count > 1;
    let label = if bulk {
        format!("Mail bundle: {count} mails")
    } else {
        mail_button_label(&mails[0])
    };
    let mut expanded = Vec::with_capacity(count);
    for (index, mail) in mails.iter().enumerate() {
        let offset = (index as f64 - (count - 1) as f64 / 2.0) * options.mail_expand_step;
        expanded.push(ExpandedMailMarker {
            id: mail.id,
            x: midpoint.x,
            y: midpoint.y + offset,
            label: mail_button_label(mail),
        });
    }
    EdgeMailMarker {
        key: key.to_owned(),
        x: midpoint.x,
        y: midpoint.y,
        bulk,
        count,
        label,
        mail_ids: mails.iter().map(|mail| mail.id).collect(),
        expanded,
    }
}

/// JavaScript `String.prototype.length` (UTF-16 code units) for label sizing.
fn js_string_len(value: &str) -> usize {
    value.encode_utf16().count()
}
