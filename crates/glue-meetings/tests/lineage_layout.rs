//! Offline tests for Mirko lineage layout geometry (S6-32).
//!
//! Synthetic replays of legacy TypeScript layout cases in
//! `frontend/src/components/LineageView.test.tsx` and pure geometry checks for
//! depth, bands/lanes, styles, mail markers, option overrides, cycles and serde
//! determinism. No real meeting data, filesystem or network is used.

use std::collections::HashMap;

use glue_meetings::lineage::filter::{chain_drafts, LineageFilters};
use glue_meetings::lineage::layout::{
    agenda_canvas_width, agenda_group_boxes, agenda_label_width, layout_lineage,
    layout_lineage_with_options, layout_visible_lineage, layout_visible_lineage_with_options,
    EdgeSegment, LayoutOptions, LineageLayout, Point, PositionedNode, DEFAULT_AGENDA_BAND_GAP,
    DEFAULT_AGENDA_BOTTOM_LABEL_SPACE, DEFAULT_AGENDA_GROUP_PADDING, DEFAULT_DEPTH_WIDTH,
    DEFAULT_LANE_HEIGHT, DEFAULT_MARGIN, DEFAULT_NODE_HEIGHT, DEFAULT_NODE_WIDTH,
};
use glue_meetings::repository::lineage::{LineageEdge, LineageNode, LineageResponse};
use glue_meetings::repository::tdocs::MailSummary;

fn node(id: &str) -> LineageNode {
    LineageNode {
        tdoc_number: id.to_owned(),
        title: Some(format!("Title {id}")),
        decision: None,
        state_source: Some("html".to_owned()),
        agenda_item: None,
        topic: None,
        tdoc_type: None,
        source: None,
        is_tracked: false,
        is_provisional: false,
        first_seen_at: None,
        notes_count: 0,
        node_status: None,
        is_hidden: false,
        node_kind: "tdoc".to_owned(),
        attached_to: None,
        artifact_id: None,
        logical_path: None,
        status: None,
        remote_mtime: None,
        filename: None,
        kind: None,
        blob_hash: None,
        remote_size: None,
        is_ephemeral: None,
        merged_from: Vec::new(),
    }
}

fn draft_node(id: &str, parent: &str, artifact_id: i64) -> LineageNode {
    let mut draft = node(id);
    draft.title = Some(format!("draft {id}.docx"));
    draft.decision = Some("present".to_owned());
    draft.state_source = Some("artifact".to_owned());
    draft.tdoc_type = Some("working draft".to_owned());
    draft.node_kind = "draft".to_owned();
    draft.attached_to = Some(parent.to_owned());
    draft.artifact_id = Some(artifact_id);
    draft.status = Some("present".to_owned());
    draft
}

fn edge(source: &str, target: &str, kind: &str) -> LineageEdge {
    LineageEdge {
        source: source.to_owned(),
        target: target.to_owned(),
        kind: kind.to_owned(),
        confidence: 1.0,
        verified: true,
        source_ref: None,
        active: true,
        muted: false,
        emails: Vec::new(),
        assertion_id: None,
        assertion_source: None,
        observed_at: None,
        detail: None,
    }
}

fn mail(id: i64, subject: &str, from_addr: &str, date_utc: &str) -> MailSummary {
    MailSummary {
        id,
        message_id: format!("m{id}@example.test"),
        thread_id: Some(id),
        subject: Some(subject.to_owned()),
        from_addr: Some(from_addr.to_owned()),
        to_addrs: None,
        cc_addrs: None,
        date_utc: Some(date_utc.to_owned()),
        agenda_item: None,
        meeting_id: Some("SA3#130".to_owned()),
        ingested_at: date_utc.to_owned(),
        inference: None,
    }
}

fn node_map(layout: &LineageLayout) -> HashMap<&str, &PositionedNode> {
    layout
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect()
}

fn fixture_lineage() -> LineageResponse {
    let mut original = node("S3-264202");
    original.title = Some("Original CR".to_owned());
    original.decision = Some("revised".to_owned());
    original.agenda_item = Some("5.3.1.3".to_owned());
    original.topic = Some("Security".to_owned());
    original.tdoc_type = Some("CR".to_owned());
    original.source = Some("Huawei".to_owned());
    original.is_tracked = true;
    original.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    original.notes_count = 1;
    original.node_status = Some("Support".to_owned());

    let mut revised = node("S3-264203");
    revised.title = Some("Revised CR".to_owned());
    revised.decision = Some("agreed".to_owned());
    revised.agenda_item = Some("5.3.1.3".to_owned());
    revised.topic = Some("Security".to_owned());
    revised.tdoc_type = Some("CR".to_owned());
    revised.source = Some("Huawei".to_owned());
    revised.first_seen_at = Some("2026-10-16T10:05:00.000000Z".to_owned());

    let mut revision = edge("S3-264202", "S3-264203", "revision_of");
    revision.source_ref = Some("agenda".to_owned());
    revision.emails = vec![
        mail(
            1,
            "[SA3#130][S3-264202] CR on QUIC",
            "Alice <alice@example.org>",
            "2026-10-16T12:00:00.000000Z",
        ),
        mail(
            2,
            "[SA3#130][S3-264202] Revised draft available",
            "Bob <bob@example.org>",
            "2026-10-16T12:30:00.000000Z",
        ),
    ];

    LineageResponse {
        nodes: vec![original, revised],
        edges: vec![revision],
    }
}

#[test]
fn fixture_layout_matches_legacy_geometry_exactly() {
    let layout = layout_lineage(&fixture_lineage());

    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-264202", "S3-264203"]
    );

    let first = &layout.nodes[0];
    assert_eq!(first.id, "S3-264202");
    assert_eq!(first.node_kind, "tdoc");
    assert_eq!(first.x, 52.0);
    assert_eq!(first.y, 52.0);
    assert_eq!(first.width, DEFAULT_NODE_WIDTH);
    assert_eq!(first.height, DEFAULT_NODE_HEIGHT);
    assert_eq!(first.depth, 0);
    assert_eq!(first.lane, 0);
    assert_eq!(first.band, 0);
    assert!(first.flags.is_tracked);
    assert!(!first.flags.is_draft);
    assert!(first.flags.has_status);
    assert!(first.flags.has_notes);
    assert!(first.flags.has_badge);
    assert_eq!(first.styles.state_class, "state-merged");
    assert_eq!(first.styles.tint_class, "status-tint-support");
    assert_eq!(first.styles.badge_class, "status-badge-support");
    assert_eq!(
        first.styles.classes,
        vec!["node", "state-merged", "tracked", "status-tint-support"]
    );

    let second = &layout.nodes[1];
    assert_eq!(second.id, "S3-264203");
    assert_eq!(second.x, 282.0);
    assert_eq!(second.y, 52.0);
    assert_eq!(second.depth, 1);
    assert_eq!(second.lane, 0);
    assert_eq!(second.band, 0);
    assert!(!second.flags.is_tracked);
    assert!(!second.flags.has_badge);
    assert_eq!(second.styles.state_class, "state-approved");
    assert_eq!(second.styles.tint_class, "");
    assert_eq!(second.styles.badge_class, "");
    assert_eq!(second.styles.classes, vec!["node", "state-approved"]);

    assert_eq!(layout.bands.len(), 1);
    let band = &layout.bands[0];
    assert_eq!(band.band, 0);
    assert_eq!(band.agenda, "5.3.1.3");
    assert_eq!(band.topic.as_deref(), Some("Security"));
    assert_eq!(band.y, 52.0);
    assert_eq!(band.height, 76.0);
    assert_eq!(band.lane_start, 0);
    assert_eq!(band.lane_end, 1);
    assert_eq!(band.lane_count, 1);
    assert_eq!(band.node_ids, vec!["S3-264202", "S3-264203"]);

    assert_eq!(layout.agenda_groups.len(), 1);
    let group = &layout.agenda_groups[0];
    assert_eq!(group.band, 0);
    assert_eq!(group.agenda, "5.3.1.3");
    assert_eq!(group.topic.as_deref(), Some("Security"));
    assert_eq!(group.x, 36.0);
    assert_eq!(group.y, 36.0);
    assert_eq!(group.width, 452.0);
    assert_eq!(group.height, 96.0);
    assert_eq!(group.lane_start, 0);
    assert_eq!(group.lane_end, 1);
    assert_eq!(group.lane_count, 1);
    assert_eq!(group.node_ids, vec!["S3-264202", "S3-264203"]);

    assert_eq!(layout.base_width, 524.0);
    assert_eq!(layout.width, 524.0);
    assert_eq!(layout.height, 180.0);

    assert_eq!(layout.edges.len(), 1);
    let positioned = &layout.edges[0];
    assert_eq!(positioned.id, "S3-264202->S3-264203:revision_of");
    assert_eq!(positioned.key, "S3-264202->S3-264203:revision_of");
    assert_eq!(positioned.index, 0);
    assert_eq!(positioned.source, "S3-264202");
    assert_eq!(positioned.target, "S3-264203");
    assert_eq!(positioned.kind, "revision_of");
    assert_eq!(positioned.source_band, 0);
    assert_eq!(positioned.target_band, 0);
    assert_eq!(
        positioned.style.classes,
        vec!["edge", "revision_of", "verified"]
    );
    assert_eq!(positioned.geometry.start, Point::new(242.0, 82.0));
    assert_eq!(positioned.geometry.end, Point::new(282.0, 82.0));
    assert_eq!(positioned.geometry.path, "M 242 82 L 282 82");
    assert_eq!(positioned.geometry.midpoint, Point::new(262.0, 82.0));
    assert_eq!(
        positioned.geometry.segments,
        vec![EdgeSegment::Line {
            start: Point::new(242.0, 82.0),
            end: Point::new(282.0, 82.0),
        }]
    );

    let marker = positioned.mail_marker.as_ref().expect("mail marker");
    assert_eq!(marker.key, "S3-264202->S3-264203:revision_of");
    assert_eq!((marker.x, marker.y), (262.0, 82.0));
    assert!(marker.bulk);
    assert_eq!(marker.count, 2);
    assert_eq!(marker.label, "Mail bundle: 2 mails");
    assert_eq!(marker.mail_ids, vec![1, 2]);
    assert_eq!(
        marker
            .expanded
            .iter()
            .map(|mail| (mail.id, mail.x, mail.y))
            .collect::<Vec<_>>(),
        vec![(1, 262.0, 70.0), (2, 262.0, 94.0)]
    );
    assert_eq!(
        marker.expanded[0].label,
        "Mail: [SA3#130][S3-264202] CR on QUIC from Alice <alice@example.org>"
    );
    assert_eq!(
        marker.expanded[1].label,
        "Mail: [SA3#130][S3-264202] Revised draft available from Bob <bob@example.org>"
    );
    assert_eq!(positioned.emails.len(), 2);
    assert_eq!(positioned.emails[0].id, 1);
    assert_eq!(positioned.emails[1].id, 2);
}

#[test]
fn isolated_agenda_nodes_get_ordered_non_overlapping_bands() {
    let ids = ["S3-264300", "S3-264301", "S3-264302"];
    let nodes = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let mut node = node(id);
            node.agenda_item = Some((index + 1).to_string());
            node
        })
        .collect();
    let layout = layout_lineage(&LineageResponse {
        nodes,
        edges: Vec::new(),
    });

    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node.lane, node.depth, node.y))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264300", 0, 0, 52.0),
            ("S3-264301", 1, 0, 232.0),
            ("S3-264302", 2, 0, 412.0),
        ]
    );

    let boxes = &layout.agenda_groups;
    assert_eq!(
        boxes
            .iter()
            .map(|group| group.agenda.as_str())
            .collect::<Vec<_>>(),
        vec!["1", "2", "3"]
    );
    for index in 1..boxes.len() {
        let previous = &boxes[index - 1];
        let gap = boxes[index].y - (previous.y + previous.height);
        assert!(gap > 48.0);
    }
    for node in &layout.nodes {
        let group = boxes
            .iter()
            .find(|group| group.agenda == node.node.agenda_item.as_deref().unwrap())
            .expect("box exists");
        assert!(group.x <= node.x);
        assert!(group.y <= node.y);
        assert!(group.x + group.width >= node.x + 190.0);
        assert!(group.y + group.height >= node.y + 64.0);
        assert!(group.lane_start <= node.lane && node.lane < group.lane_end);
    }
    let lowest = boxes.last().expect("box");
    assert!(layout.height - (lowest.y + lowest.height) >= 32.0);
    assert_eq!(layout.base_width, 320.0);
    assert_eq!(layout.width, 320.0);
    assert_eq!(layout.height, 532.0);
    assert_eq!(
        layout
            .bands
            .iter()
            .map(|band| (band.lane_start, band.lane_end, band.y, band.height))
            .collect::<Vec<_>>(),
        vec![(0, 1, 52.0, 76.0), (1, 2, 232.0, 76.0), (2, 3, 412.0, 76.0),]
    );
}

#[test]
fn merge_lane_follows_revised_baseline_predecessor() {
    let mut merged = node("S3-264300");
    merged.agenda_item = Some("1".to_owned());
    let mut baseline = node("S3-264301");
    baseline.agenda_item = Some("1".to_owned());
    let mut target = node("S3-264302");
    target.agenda_item = Some("1".to_owned());

    let layout = layout_lineage(&LineageResponse {
        nodes: vec![merged, baseline, target],
        edges: vec![
            edge("S3-264300", "S3-264302", "merged_into"),
            edge("S3-264301", "S3-264302", "revision_of"),
        ],
    });
    let nodes = node_map(&layout);
    assert_eq!(nodes["S3-264300"].lane, 0);
    assert_eq!(nodes["S3-264301"].lane, 1);
    assert_eq!(nodes["S3-264302"].lane, 1);
    assert_ne!(nodes["S3-264302"].lane, nodes["S3-264300"].lane);
    assert_eq!(nodes["S3-264300"].depth, 0);
    assert_eq!(nodes["S3-264301"].depth, 0);
    assert_eq!(nodes["S3-264302"].depth, 1);
    assert_eq!(nodes["S3-264302"].x, 282.0);
    assert_eq!(nodes["S3-264301"].y, 128.0);
    assert_eq!(nodes["S3-264302"].y, 128.0);

    assert_eq!(layout.bands[0].lane_start, 0);
    assert_eq!(layout.bands[0].lane_end, 2);
    assert_eq!(layout.bands[0].lane_count, 2);
    assert_eq!(layout.bands[0].height, 152.0);
    assert_eq!(
        layout.bands[0].node_ids,
        vec!["S3-264300", "S3-264301", "S3-264302"]
    );
    assert_eq!(layout.agenda_groups[0].lane_start, 0);
    assert_eq!(layout.agenda_groups[0].lane_end, 2);
    assert_eq!(layout.agenda_groups[0].lane_count, 2);
    assert_eq!(layout.agenda_groups[0].x, 36.0);
    assert_eq!(layout.agenda_groups[0].y, 36.0);
    assert_eq!(layout.agenda_groups[0].width, 452.0);
    assert_eq!(layout.agenda_groups[0].height, 172.0);

    let merged_edge = &layout.edges[0];
    assert_eq!(merged_edge.kind, "merged_into");
    assert_eq!(merged_edge.source_band, 0);
    assert_eq!(merged_edge.target_band, 0);
    assert_eq!(merged_edge.geometry.start, Point::new(242.0, 82.0));
    assert_eq!(merged_edge.geometry.end, Point::new(282.0, 158.0));
    assert_eq!(
        merged_edge.geometry.path,
        "M 242 82 C 262 82, 262 158, 282 158"
    );
    assert_eq!(merged_edge.geometry.midpoint, Point::new(262.0, 120.0));
    assert_eq!(
        merged_edge.geometry.segments,
        vec![EdgeSegment::CubicBezier {
            start: Point::new(242.0, 82.0),
            control1: Point::new(262.0, 82.0),
            control2: Point::new(262.0, 158.0),
            end: Point::new(282.0, 158.0),
        }]
    );

    let baseline_edge = &layout.edges[1];
    assert_eq!(baseline_edge.kind, "revision_of");
    assert_eq!(baseline_edge.geometry.start, Point::new(242.0, 158.0));
    assert_eq!(baseline_edge.geometry.end, Point::new(282.0, 158.0));
    assert_eq!(baseline_edge.geometry.path, "M 242 158 L 282 158");
    assert_eq!(baseline_edge.geometry.midpoint, Point::new(262.0, 158.0));
}

#[test]
fn agenda_bands_sort_numerically_and_keep_contiguous_lanes() {
    let mut tenth = node("S3-264310");
    tenth.agenda_item = Some("5.1.10".to_owned());
    tenth.topic = Some("  Tenth   topic ".to_owned());
    let mut second = node("S3-264311");
    second.agenda_item = Some("5.1.2".to_owned());
    second.topic = Some("Second".to_owned());
    let mut first = node("S3-264312");
    first.agenda_item = Some("5.1.1".to_owned());
    let mut first_with_topic = node("S3-264313");
    first_with_topic.agenda_item = Some("5.1.1".to_owned());
    first_with_topic.topic = Some(" First   topic ".to_owned());
    let unnamed = node("S3-264320");

    let layout = layout_lineage(&LineageResponse {
        nodes: vec![tenth, second, first, first_with_topic, unnamed],
        edges: Vec::new(),
    });

    assert_eq!(
        layout
            .bands
            .iter()
            .map(|band| band.agenda.as_str())
            .collect::<Vec<_>>(),
        vec!["", "5.1.1", "5.1.2", "5.1.10"]
    );
    assert_eq!(
        layout
            .bands
            .iter()
            .map(|band| band.topic.as_deref())
            .collect::<Vec<_>>(),
        vec![
            None,
            Some("First topic"),
            Some("Second"),
            Some("Tenth topic")
        ]
    );
    assert_eq!(
        layout
            .bands
            .iter()
            .map(|band| (
                band.band,
                band.y,
                band.height,
                band.lane_start,
                band.lane_end,
                band.lane_count
            ))
            .collect::<Vec<_>>(),
        vec![
            (0, 52.0, 76.0, 0, 1, 1),
            (1, 232.0, 152.0, 1, 3, 2),
            (2, 488.0, 76.0, 3, 4, 1),
            (3, 668.0, 76.0, 4, 5, 1),
        ]
    );
    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (
                node.id.as_str(),
                node.band,
                node.lane,
                node.depth,
                node.x,
                node.y
            ))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264320", 0, 0, 0, 52.0, 52.0),
            ("S3-264312", 1, 1, 0, 52.0, 232.0),
            ("S3-264313", 1, 2, 0, 52.0, 308.0),
            ("S3-264311", 2, 3, 0, 52.0, 488.0),
            ("S3-264310", 3, 4, 0, 52.0, 668.0),
        ]
    );

    // Unnamed bands have no group box.
    assert_eq!(
        layout
            .agenda_groups
            .iter()
            .map(|group| (group.band, group.agenda.as_str(), group.topic.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            (1, "5.1.1", Some("First topic")),
            (2, "5.1.2", Some("Second")),
            (3, "5.1.10", Some("Tenth topic")),
        ]
    );
    let first_group = &layout.agenda_groups[0];
    assert_eq!(first_group.x, 36.0);
    assert_eq!(first_group.y, 216.0);
    assert_eq!(first_group.width, 222.0);
    assert_eq!(first_group.height, 172.0);
    assert_eq!(first_group.lane_start, 1);
    assert_eq!(first_group.lane_end, 3);
    assert_eq!(first_group.lane_count, 2);
    assert_eq!(first_group.node_ids, vec!["S3-264312", "S3-264313"]);
    assert_eq!(layout.agenda_groups[1].y, 472.0);
    assert_eq!(layout.agenda_groups[1].x, 36.0);
    assert_eq!(layout.agenda_groups[1].width, 222.0);
    assert_eq!(layout.agenda_groups[1].height, 96.0);
    assert_eq!(layout.agenda_groups[2].y, 652.0);

    assert_eq!(layout.base_width, 320.0);
    assert_eq!(layout.width, 320.0);
    // Lowest box bottom 748 plus AGENDA_BOTTOM_LABEL_SPACE (40).
    assert_eq!(layout.height, 788.0);
    assert_eq!(
        layout.height,
        layout.agenda_groups[2].y
            + layout.agenda_groups[2].height
            + DEFAULT_AGENDA_BOTTOM_LABEL_SPACE
    );
}

#[test]
fn disconnected_components_isolated_nodes_and_dangling_edges() {
    let ids = [
        "S3-264400",
        "S3-264401",
        "S3-264402",
        "S3-264403",
        "S3-264404",
    ];
    let nodes = ids
        .iter()
        .map(|id| {
            let mut node = node(id);
            node.agenda_item = Some("1".to_owned());
            node
        })
        .collect();
    let layout = layout_lineage(&LineageResponse {
        nodes,
        edges: vec![
            edge("S3-264400", "S3-264402", "revision_of"),
            edge("S3-264401", "S3-264403", "revision_of"),
            edge("S3-264404", "S3-999999", "revision_of"),
            edge("S3-999998", "S3-264400", "revision_of"),
        ],
    });

    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node.depth, node.lane, node.x, node.y))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264400", 0, 0, 52.0, 52.0),
            ("S3-264401", 0, 1, 52.0, 128.0),
            ("S3-264404", 0, 2, 52.0, 204.0),
            ("S3-264402", 1, 0, 282.0, 52.0),
            ("S3-264403", 1, 1, 282.0, 128.0),
        ]
    );
    assert_eq!(layout.edges.len(), 2);
    assert_eq!(
        layout
            .edges
            .iter()
            .map(|edge| (
                edge.source.as_str(),
                edge.target.as_str(),
                edge.geometry.path.as_str(),
                edge.geometry.midpoint.x,
                edge.geometry.midpoint.y
            ))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264400", "S3-264402", "M 242 82 L 282 82", 262.0, 82.0),
            (
                "S3-264401",
                "S3-264403",
                "M 242 158 L 282 158",
                262.0,
                158.0
            ),
        ]
    );
    assert_eq!(layout.bands[0].lane_start, 0);
    assert_eq!(layout.bands[0].lane_end, 3);
    assert_eq!(layout.bands[0].lane_count, 3);
    assert_eq!(layout.bands[0].height, 228.0);
    let group = &layout.agenda_groups[0];
    assert_eq!((group.x, group.y), (36.0, 36.0));
    assert_eq!((group.width, group.height), (452.0, 248.0));
    assert_eq!((group.lane_start, group.lane_end), (0, 3));
    assert_eq!(layout.base_width, 524.0);
    assert_eq!(layout.width, 524.0);
    assert_eq!(layout.height, 324.0);
}

#[test]
fn cyclic_dependencies_keep_bounded_acyclic_depths() {
    let chain = ["S3-264500", "S3-264501", "S3-264502"];
    let cycle = ["S3-264510", "S3-264511", "S3-264512"];
    let ids: Vec<&str> = chain.iter().copied().chain(cycle.iter().copied()).collect();
    let nodes = ids
        .iter()
        .map(|id| {
            let mut node = node(id);
            node.agenda_item = Some("5.3.1.3".to_owned());
            node
        })
        .collect();
    let edges = vec![
        edge(chain[0], chain[1], "revision_of"),
        edge(chain[1], chain[2], "revision_of"),
        edge(chain[2], cycle[0], "revision_of"),
        edge(cycle[0], cycle[1], "revision_of"),
        edge(cycle[1], cycle[2], "revision_of"),
        edge(cycle[2], cycle[0], "revision_of"),
    ];
    let layout = layout_lineage(&LineageResponse { nodes, edges });
    let nodes = node_map(&layout);
    // Exact legacy expectations from LineageView.test.tsx.
    assert_eq!(nodes[cycle[0]].depth, 3);
    assert_eq!(nodes[cycle[1]].depth, 0);
    assert_eq!(nodes[cycle[2]].depth, 0);
    assert_eq!(nodes[chain[0]].depth, 0);
    assert_eq!(nodes[chain[1]].depth, 1);
    assert_eq!(nodes[chain[2]].depth, 2);
    for node in &layout.nodes {
        assert!(node.depth < 6);
    }
    // Lanes stay finite and contiguous in the single band.
    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node.depth, node.lane))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264500", 0, 0),
            ("S3-264511", 0, 1),
            ("S3-264512", 0, 1),
            ("S3-264501", 1, 0),
            ("S3-264502", 2, 0),
            ("S3-264510", 3, 0),
        ]
    );
    assert_eq!(layout.bands[0].lane_count, 2);
    assert_eq!(layout.edges.len(), 6);
}

#[test]
fn self_loop_is_ignored_for_depth_and_terminates() {
    let mut lone = node("S3-264520");
    lone.agenda_item = Some("1".to_owned());
    let layout = layout_lineage(&LineageResponse {
        nodes: vec![lone],
        edges: vec![edge("S3-264520", "S3-264520", "revision_of")],
    });
    assert_eq!(layout.nodes.len(), 1);
    assert_eq!(layout.nodes[0].depth, 0);
    assert_eq!(layout.nodes[0].lane, 0);
    assert_eq!(layout.bands[0].lane_count, 1);
    assert_eq!(layout.edges.len(), 1);
    assert_eq!(layout.edges[0].geometry.start, Point::new(242.0, 82.0));
    assert_eq!(layout.edges[0].geometry.end, Point::new(52.0, 82.0));
    assert_eq!(layout.edges[0].geometry.path, "M 242 82 L 52 82");
    assert_eq!(layout.edges[0].geometry.midpoint, Point::new(147.0, 82.0));
}

#[test]
fn empty_graph_uses_legacy_minimum_canvas() {
    let layout = layout_lineage(&LineageResponse::default());
    assert!(layout.nodes.is_empty());
    assert!(layout.edges.is_empty());
    assert!(layout.agenda_groups.is_empty());
    assert!(layout.bands.is_empty());
    assert_eq!(layout.base_width, 320.0);
    assert_eq!(layout.width, 320.0);
    assert_eq!(layout.height, 180.0);
}

#[test]
fn drafts_chain_into_depth_lanes_and_split_mail_markers() {
    let mut source = node("S3-264202");
    source.agenda_item = Some("5.3.1.3".to_owned());
    source.topic = Some("Security".to_owned());
    source.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    let mut target = node("S3-264203");
    target.agenda_item = Some("5.3.1.3".to_owned());
    target.topic = Some("Security".to_owned());
    target.first_seen_at = Some("2026-10-16T10:10:00.000000Z".to_owned());

    let mut draft_one = draft_node("draft:1", "S3-264203", 1);
    draft_one.agenda_item = Some("5.3.1.3".to_owned());
    draft_one.topic = Some("Security".to_owned());
    draft_one.remote_mtime = Some("2026-10-16T10:02:00.000000Z".to_owned());
    let mut draft_two = draft_node("draft:2", "S3-264203", 2);
    draft_two.agenda_item = Some("5.3.1.3".to_owned());
    draft_two.topic = Some("Security".to_owned());
    draft_two.remote_mtime = Some("2026-10-16T10:07:00.000000Z".to_owned());

    let mails = vec![
        mail(
            11,
            "Before draft 1",
            "Alice <alice@example.test>",
            "2026-10-16T10:01:00.000000Z",
        ),
        mail(
            12,
            "Between drafts",
            "Alice <alice@example.test>",
            "2026-10-16T10:04:00.000000Z",
        ),
        mail(
            13,
            "Before revised",
            "Alice <alice@example.test>",
            "2026-10-16T10:09:00.000000Z",
        ),
    ];
    let mut original_edge = edge("S3-264202", "S3-264203", "revision_of");
    original_edge.emails = mails;
    let raw = LineageResponse {
        nodes: vec![source, draft_one, draft_two, target],
        edges: vec![original_edge],
    };
    let chained = chain_drafts(&raw);
    let layout = layout_lineage(&chained);

    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node.depth, node.lane, node.x, node.y))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264202", 0, 0, 52.0, 52.0),
            ("draft:1", 1, 0, 282.0, 52.0),
            ("draft:2", 2, 0, 512.0, 52.0),
            ("S3-264203", 3, 0, 742.0, 52.0),
        ]
    );
    let nodes = node_map(&layout);
    assert!(nodes["draft:1"].flags.is_draft);
    assert!(nodes["draft:1"]
        .styles
        .classes
        .contains(&"draft".to_owned()));
    assert_eq!(nodes["draft:1"].styles.state_class, "state-idle");
    assert!(!nodes["S3-264202"].flags.is_draft);

    assert_eq!(layout.edges.len(), 3);
    assert_eq!(
        layout
            .edges
            .iter()
            .map(|edge| (
                edge.source.as_str(),
                edge.target.as_str(),
                edge.kind.as_str(),
                edge.emails.iter().map(|mail| mail.id).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264202", "draft:1", "revision_of", vec![11]),
            ("draft:1", "draft:2", "has_draft", vec![12]),
            ("draft:2", "S3-264203", "revision_of", vec![13]),
        ]
    );
    assert_eq!(
        layout
            .edges
            .iter()
            .map(|edge| (
                edge.geometry.path.as_str(),
                edge.geometry.midpoint.x,
                edge.geometry.midpoint.y
            ))
            .collect::<Vec<_>>(),
        vec![
            ("M 242 82 L 282 82", 262.0, 82.0),
            ("M 472 82 L 512 82", 492.0, 82.0),
            ("M 702 82 L 742 82", 722.0, 82.0),
        ]
    );
    assert!(layout.edges[1]
        .style
        .classes
        .contains(&"has_draft".to_owned()));
    assert!(layout.edges[1]
        .style
        .classes
        .contains(&"verified".to_owned()));

    let first_marker = layout.edges[0].mail_marker.as_ref().expect("marker");
    assert_eq!(
        (
            first_marker.x,
            first_marker.y,
            first_marker.bulk,
            first_marker.count
        ),
        (262.0, 82.0, false, 1)
    );
    assert_eq!(
        first_marker.label,
        "Mail: Before draft 1 from Alice <alice@example.test>"
    );
    assert_eq!(first_marker.mail_ids, vec![11]);
    assert_eq!(
        first_marker.expanded,
        vec![glue_meetings::lineage::layout::ExpandedMailMarker {
            id: 11,
            x: 262.0,
            y: 82.0,
            label: "Mail: Before draft 1 from Alice <alice@example.test>".to_owned(),
        }]
    );

    let group = &layout.agenda_groups[0];
    assert_eq!((group.x, group.y), (36.0, 36.0));
    assert_eq!((group.width, group.height), (912.0, 96.0));
    assert_eq!(layout.base_width, 984.0);
    assert_eq!(layout.width, 984.0);
    assert_eq!(layout.height, 180.0);

    // Convenience pipeline: filtering without drafts removes draft chaining.
    let tdoc_only = layout_visible_lineage(
        &raw,
        &LineageFilters {
            include_ephemeral: false,
            ..LineageFilters::default()
        },
    );
    assert_eq!(
        tdoc_only
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-264202", "S3-264203"]
    );
    assert_eq!(tdoc_only.edges.len(), 1);
    assert_eq!(tdoc_only.edges[0].source, "S3-264202");
    assert_eq!(tdoc_only.edges[0].target, "S3-264203");
    assert_eq!(tdoc_only.edges[0].emails.len(), 3);
    assert_eq!(tdoc_only.edges[0].mail_marker.as_ref().unwrap().count, 3);

    // Default filters keep drafts chained, same as direct chain_drafts + layout.
    let default_visible = layout_visible_lineage_with_options(
        &raw,
        &LineageFilters::default(),
        &LayoutOptions::default(),
    );
    assert_eq!(default_visible, layout);
}

#[test]
fn node_and_edge_styles_flags_and_mail_expansion() {
    let mut support = node("S3-264600");
    support.agenda_item = Some("1".to_owned());
    support.decision = Some("agreed".to_owned());
    support.node_status = Some("Support".to_owned());
    support.is_tracked = true;
    let mut note = node("S3-264601");
    note.agenda_item = Some("1".to_owned());
    note.decision = Some("revised".to_owned());
    note.notes_count = 1;
    note.is_hidden = true;
    let mut draft = draft_node("draft:7", "S3-264600", 7);
    draft.agenda_item = Some("1".to_owned());
    draft.node_status = Some("Object".to_owned());
    let mut reserved = node("S3-264603");
    reserved.agenda_item = Some("1".to_owned());
    reserved.decision = Some("reserved".to_owned());
    reserved.node_status = Some(String::new());
    reserved.is_provisional = true;
    let mut withdrawn = node("S3-264604");
    withdrawn.agenda_item = Some("1".to_owned());
    withdrawn.decision = Some("withdrawn".to_owned());
    let mut replied = node("S3-264605");
    replied.agenda_item = Some("1".to_owned());
    replied.decision = Some("replied to".to_owned());

    let mut muted = edge("S3-264600", "S3-264601", "based_on");
    muted.verified = false;
    muted.active = false;
    muted.muted = true;

    let layout = layout_lineage(&LineageResponse {
        nodes: vec![support, note, draft, reserved, withdrawn, replied],
        edges: vec![edge("S3-264600", "S3-264601", "revision_of"), muted],
    });
    let nodes = node_map(&layout);

    let support = nodes["S3-264600"];
    assert_eq!(support.styles.state_class, "state-approved");
    assert_eq!(support.styles.tint_class, "status-tint-support");
    assert_eq!(support.styles.badge_class, "status-badge-support");
    assert_eq!(
        support.styles.classes,
        vec!["node", "state-approved", "tracked", "status-tint-support"]
    );
    assert!(support.flags.is_tracked);
    assert!(support.flags.has_status);
    assert!(support.flags.has_badge);

    let note = nodes["S3-264601"];
    assert_eq!(note.styles.state_class, "state-merged");
    assert_eq!(note.styles.tint_class, "note-tint-note");
    assert_eq!(note.styles.badge_class, "note-badge");
    assert_eq!(
        note.styles.classes,
        vec!["node", "state-merged", "manually-hidden", "note-tint-note"]
    );
    assert!(note.flags.is_hidden);
    assert!(!note.flags.has_status);
    assert!(note.flags.has_notes);
    assert!(note.flags.has_badge);

    let draft = nodes["draft:7"];
    assert_eq!(draft.node_kind, "draft");
    assert_eq!(draft.styles.state_class, "state-idle");
    assert_eq!(draft.styles.tint_class, "status-tint-object");
    assert_eq!(draft.styles.badge_class, "status-badge-object");
    assert_eq!(
        draft.styles.classes,
        vec!["node", "state-idle", "draft", "status-tint-object"]
    );
    assert!(draft.flags.is_draft);

    let reserved = nodes["S3-264603"];
    assert_eq!(reserved.styles.state_class, "state-idle");
    assert_eq!(reserved.styles.tint_class, "");
    assert_eq!(reserved.styles.badge_class, "");
    assert_eq!(
        reserved.styles.classes,
        vec!["node", "state-idle", "provisional"]
    );
    assert!(!reserved.flags.has_status);
    assert!(!reserved.flags.has_badge);

    assert_eq!(nodes["S3-264604"].styles.state_class, "state-negative");
    assert_eq!(nodes["S3-264605"].styles.state_class, "state-approved");
    assert_eq!(
        layout.edges[0].style.classes,
        vec!["edge", "revision_of", "verified"]
    );
    assert_eq!(
        layout.edges[1].style.classes,
        vec!["edge", "based_on", "unverified", "muted"]
    );
    assert!(!layout.edges[1].verified);
    assert!(!layout.edges[1].active);
    assert!(layout.edges[1].muted);
}

#[test]
fn custom_options_override_dimensions_and_geometry() {
    let mut first = node("S3-264700");
    first.agenda_item = Some("1".to_owned());
    let mut second = node("S3-264701");
    second.agenda_item = Some("1".to_owned());
    let mut link = edge("S3-264700", "S3-264701", "revision_of");
    link.emails = vec![
        mail(1, "One", "A", "2026-10-16T10:00:00Z"),
        mail(2, "Two", "B", "2026-10-16T10:01:00Z"),
    ];
    let options = LayoutOptions {
        node_width: 100.0,
        node_height: 40.0,
        lane_height: 60.0,
        depth_width: 120.0,
        margin: 10.0,
        agenda_group_padding: 5.0,
        agenda_band_gap: 20.0,
        agenda_label_char_width: 10.0,
        agenda_label_x: 1.0,
        agenda_label_topic_gap: 4.0,
        agenda_label_end_padding: 6.0,
        agenda_bottom_label_space: 12.0,
        min_width: 50.0,
        min_height: 50.0,
        edge_anchor_inset: 5.0,
        mail_expand_step: 10.0,
        label_scale: 2.0,
        ..LayoutOptions::default()
    };
    let layout = layout_lineage_with_options(
        &LineageResponse {
            nodes: vec![first, second],
            edges: vec![link],
        },
        &options,
    );
    assert_eq!(
        layout
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node.x, node.y, node.width, node.height))
            .collect::<Vec<_>>(),
        vec![
            ("S3-264700", 10.0, 10.0, 100.0, 40.0),
            ("S3-264701", 130.0, 10.0, 100.0, 40.0),
        ]
    );
    let group = &layout.agenda_groups[0];
    assert_eq!((group.x, group.y), (5.0, 5.0));
    assert_eq!((group.width, group.height), (230.0, 50.0));
    assert_eq!(layout.base_width, 240.0);
    assert_eq!(layout.height, 70.0);
    assert_eq!(layout.width, 240.0);
    let edge = &layout.edges[0];
    assert_eq!(edge.geometry.start, Point::new(110.0, 35.0));
    assert_eq!(edge.geometry.end, Point::new(130.0, 35.0));
    assert_eq!(edge.geometry.path, "M 110 35 L 130 35");
    let marker = edge.mail_marker.as_ref().expect("marker");
    assert_eq!(
        marker
            .expanded
            .iter()
            .map(|mail| (mail.id, mail.y))
            .collect::<Vec<_>>(),
        vec![(1, 30.0), (2, 40.0)]
    );

    // Defaults and helpers match legacy constants.
    let defaults = LayoutOptions::default();
    assert_eq!(defaults.node_width, DEFAULT_NODE_WIDTH);
    assert_eq!(defaults.node_height, DEFAULT_NODE_HEIGHT);
    assert_eq!(defaults.lane_height, DEFAULT_LANE_HEIGHT);
    assert_eq!(defaults.depth_width, DEFAULT_DEPTH_WIDTH);
    assert_eq!(defaults.margin, DEFAULT_MARGIN);
    assert_eq!(defaults.agenda_group_padding, DEFAULT_AGENDA_GROUP_PADDING);
    assert_eq!(defaults.agenda_band_gap, DEFAULT_AGENDA_BAND_GAP);
    assert_eq!(defaults.label_scale_for_zoom(0.5), 2.0);
    assert_eq!(defaults.label_scale_for_zoom(0.1), 2.2);
    assert_eq!(defaults.label_scale_for_zoom(2.0), 0.5);
    assert_eq!(defaults.label_scale_for_zoom(0.0), 2.2);
}

#[test]
fn agenda_label_width_expands_canvas_and_scales_with_zoom() {
    let topic = "Security architecture and protocols for the next generation of systems";
    let mut single = node("S3-264900");
    single.agenda_item = Some("5.3.1.3".to_owned());
    single.topic = Some(topic.to_owned());
    let lineage = LineageResponse {
        nodes: vec![single],
        edges: Vec::new(),
    };
    let layout = layout_lineage(&lineage);
    assert_eq!(layout.base_width, 320.0);
    assert_eq!(layout.agenda_groups.len(), 1);
    let group = &layout.agenda_groups[0];
    assert_eq!(group.x, 36.0);
    assert_eq!(group.y, 36.0);
    let options = LayoutOptions::default();
    let label = agenda_label_width(group, &options);
    let expected = (group.x + label + 34.0_f64).max(320.0);
    assert!(expected > 320.0);
    assert_eq!(layout.width, expected);
    assert_eq!(
        layout.width,
        agenda_canvas_width(&layout.agenda_groups, layout.base_width, 1.0, &options)
    );
    assert_eq!(layout.height, 180.0);

    // Scaling labels (as when zooming out) grows the reserved canvas width.
    let zoomed_options = LayoutOptions {
        label_scale: 2.2,
        ..LayoutOptions::default()
    };
    let zoomed = layout_lineage_with_options(&lineage, &zoomed_options);
    assert_eq!(zoomed.base_width, layout.base_width);
    assert_eq!(
        zoomed.width,
        group.x + label * 2.2 + 34.0,
        "zoomed canvas includes scaled label width"
    );
    assert!(zoomed.width > layout.width);

    // Explicit label scale above the legacy clamp is capped at 2.2.
    let clamped = layout_lineage_with_options(
        &lineage,
        &LayoutOptions {
            label_scale: 5.0,
            ..LayoutOptions::default()
        },
    );
    assert_eq!(clamped.width, zoomed.width);

    // Group box helper over already-positioned nodes matches layout boxes.
    assert_eq!(
        agenda_group_boxes(&layout.nodes, &options),
        layout.agenda_groups
    );
}

#[test]
fn layout_is_deterministic_and_serde_roundtrips() {
    let mut late = node("S3-264800");
    late.agenda_item = Some("5.1.10".to_owned());
    late.topic = Some("Late".to_owned());
    late.decision = Some("agreed".to_owned());
    let mut source = node("S3-264801");
    source.agenda_item = Some("5.1.2".to_owned());
    source.topic = Some("Early".to_owned());
    source.decision = Some("revised".to_owned());
    source.first_seen_at = Some("2026-10-16T10:00:00Z".to_owned());
    let mut target = node("S3-264802");
    target.agenda_item = Some("5.1.2".to_owned());
    target.topic = Some("Early".to_owned());
    target.first_seen_at = Some("2026-10-16T10:10:00Z".to_owned());
    let mut draft = draft_node("draft:9", "S3-264802", 9);
    draft.agenda_item = Some("5.1.2".to_owned());
    draft.topic = Some("Early".to_owned());
    draft.remote_mtime = Some("2026-10-16T10:05:00Z".to_owned());
    let mut link = edge("S3-264801", "S3-264802", "revision_of");
    link.emails = vec![mail(
        21,
        "Subject",
        "Sender <sender@example.test>",
        "2026-10-16T10:06:00Z",
    )];
    let raw = LineageResponse {
        nodes: vec![late, draft, source, target],
        edges: vec![link],
    };
    let layout_one = layout_lineage(&chain_drafts(&raw));
    let layout_two = layout_lineage(&chain_drafts(&raw));
    assert_eq!(layout_one, layout_two);

    let json = serde_json::to_string(&layout_one).expect("serialize");
    let back: LineageLayout = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, layout_one);
    assert_eq!(serde_json::to_string(&back).expect("serialize back"), json);
    let value = serde_json::to_value(&layout_one).expect("value");
    assert!(value.get("nodes").is_some());
    assert!(value.get("edges").is_some());
    assert!(value.get("agenda_groups").is_some());
    assert!(value.get("bands").is_some());
    assert!(value.get("width").is_some());
    assert!(value.get("height").is_some());
}
