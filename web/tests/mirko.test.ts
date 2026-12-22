import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  agendaLabelScaleForZoom,
  agendaLabelTransform,
  basePathFromLocation,
  buildAgendaBandModels,
  buildAgendaGroupModels,
  buildEdgeModel,
  buildGraphModel,
  buildMailMarkerModels,
  buildMailPreviewModel,
  buildNodeModel,
  buildViewLinkModels,
  cameraViewBox,
  clampCamera,
  clampZoom,
  edgePathFromGeometry,
  formatSvgNumber,
  initMirko,
  isNodeHovered,
  isNodeSelected,
  lineageViewHref,
  mailApiUrl,
  mailDetailHref,
  nodeDetailHref,
  normalizeBasePath,
  panCameraByPixels,
  parseMirkoLayout,
  parseMirkoTabs,
  parseSelection,
  selectionForNode,
  updateHoveredNode,
  viewBoxAttribute,
  zoomCameraAt,
  zoomCameraByStep,
  zoomCameraByWheel,
  type MirkoEdgeGeometry,
  type MirkoLineageLayout,
  type MirkoLineageNode,
  type MirkoMailSummary,
  type MirkoPositionedEdge,
  type MirkoPositionedNode,
} from "../src/mirko.js";

function lineNode(overrides: Partial<MirkoLineageNode> = {}): MirkoLineageNode {
  return {
    tdoc_number: "S3-264202",
    title: "A very long title that should be truncated in the node label",
    decision: "approved",
    state_source: "html",
    agenda_item: "5.3.1.3",
    topic: "Security",
    type: "CR",
    source: "Huawei",
    is_tracked: true,
    is_provisional: false,
    first_seen_at: null,
    notes_count: 0,
    node_status: "Support",
    is_hidden: false,
    node_kind: "tdoc",
    attached_to: null,
    artifact_id: null,
    logical_path: null,
    status: null,
    remote_mtime: null,
    filename: null,
    kind: null,
    blob_hash: null,
    remote_size: null,
    is_ephemeral: null,
    merged_from: [],
    ...overrides,
  };
}

function draftLineNode(overrides: Partial<MirkoLineageNode> = {}): MirkoLineageNode {
  return lineNode({
    tdoc_number: "draft:7",
    title: "draft S3-264202.docx",
    decision: "present",
    state_source: "artifact",
    type: "working draft",
    is_tracked: false,
    node_status: null,
    node_kind: "draft",
    attached_to: "S3-264202",
    artifact_id: 7,
    status: "present",
    filename: "S3-264202.docx",
    kind: "working_draft",
    ...overrides,
  });
}

function positionedNode(
  id: string,
  node: MirkoLineageNode = lineNode(),
  overrides: Partial<MirkoPositionedNode> = {},
): MirkoPositionedNode {
  const draft = node.node_kind === "draft";
  return {
    id,
    node_kind: node.node_kind,
    node,
    x: 52,
    y: 52,
    width: 190,
    height: 64,
    depth: 0,
    lane: 0,
    band: 0,
    flags: {
      is_draft: draft,
      is_tracked: node.is_tracked,
      is_provisional: node.is_provisional,
      is_hidden: node.is_hidden,
      has_status: Boolean(node.node_status),
      has_notes: node.notes_count > 0,
      has_badge: Boolean(node.node_status) || node.notes_count > 0,
    },
    styles: {
      state_class: draft ? "state-idle" : "state-approved",
      tint_class: node.node_status ? "status-tint-support" : "",
      badge_class: node.node_status ? "status-badge-support" : "",
      classes: ["node", draft ? "state-idle" : "state-approved"],
    },
    ...overrides,
  };
}

function mail(id: number, subject: string | null = `Mail ${id}`, from = `a${id}@example.test`): MirkoMailSummary {
  return {
    id,
    message_id: `m${id}@example.test`,
    thread_id: null,
    subject,
    from_addr: from,
    to_addrs: null,
    cc_addrs: null,
    date_utc: `2026-10-16T12:0${id}:00Z`,
    agenda_item: null,
    meeting_id: "SA3#130",
    ingested_at: "2026-10-16T12:00:00Z",
    inference: null,
  };
}

function straightGeometry(path = "M 242 82 L 282 82"): MirkoEdgeGeometry {
  return {
    start: { x: 242, y: 82 },
    end: { x: 282, y: 82 },
    segments: [{ type: "line", start: { x: 242, y: 82 }, end: { x: 282, y: 82 } }],
    path,
    midpoint: { x: 262, y: 82 },
  };
}

function cubicGeometry(): MirkoEdgeGeometry {
  return {
    start: { x: 242, y: 82 },
    end: { x: 282, y: 158 },
    segments: [
      {
        type: "cubic_bezier",
        start: { x: 242, y: 82 },
        control1: { x: 262, y: 82 },
        control2: { x: 262, y: 158 },
        end: { x: 282, y: 158 },
      },
    ],
    path: "M 242 82 C 262 82, 262 158, 282 158",
    midpoint: { x: 262, y: 120 },
  };
}

function positionedEdge(overrides: Partial<MirkoPositionedEdge> = {}): MirkoPositionedEdge {
  return {
    id: "S3-264202->S3-264203:revision_of",
    key: "S3-264202->S3-264203:revision_of",
    index: 0,
    source: "S3-264202",
    target: "S3-264203",
    kind: "revision_of",
    confidence: 1,
    verified: true,
    active: true,
    muted: false,
    source_ref: null,
    source_band: 0,
    target_band: 0,
    geometry: straightGeometry(),
    style: { classes: ["edge", "revision_of", "verified"] },
    emails: [],
    mail_marker: null,
    ...overrides,
  };
}

function fixtureLayout(): MirkoLineageLayout {
  const first = positionedNode("S3-264202", lineNode(), { x: 52, y: 52, depth: 0, lane: 0 });
  const second = positionedNode(
    "S3-264203",
    lineNode({ tdoc_number: "S3-264203", decision: "revised", node_status: null, is_tracked: false }),
    { x: 282, y: 52, depth: 1, lane: 0, styles: { state_class: "state-merged", tint_class: "", badge_class: "", classes: ["node", "state-merged"] } },
  );
  const draft = positionedNode("draft:7", draftLineNode(), {
    x: 512,
    y: 52,
    depth: 2,
    lane: 0,
    flags: { is_draft: true, is_tracked: false, is_provisional: false, is_hidden: false, has_status: false, has_notes: true, has_badge: true },
    styles: { state_class: "state-idle", tint_class: "note-tint-note", badge_class: "note-badge", classes: ["node", "state-idle", "draft", "note-tint-note"] },
  });
  const emails = [mail(1, "Original mail", "Alice <alice@example.test>"), mail(2, "Reminder mail", "Bob <bob@example.test>")];
  const edge = positionedEdge({
    emails,
    mail_marker: {
      key: "S3-264202->S3-264203:revision_of",
      x: 262,
      y: 82,
      bulk: true,
      count: 2,
      label: "Mail bundle: 2 mails",
      mail_ids: [1, 2],
      expanded: [
        { id: 1, x: 262, y: 70, label: "Mail: Original mail from Alice <alice@example.test>" },
        { id: 2, x: 262, y: 94, label: "Mail: Reminder mail from Bob <bob@example.test>" },
      ],
    },
  });
  const draftEdge = positionedEdge({
    id: "S3-264203->draft:7:has_draft",
    key: "S3-264203->draft:7:has_draft",
    index: 1,
    source: "S3-264203",
    target: "draft:7",
    kind: "has_draft",
    source_ref: "agenda",
    geometry: cubicGeometry(),
    style: { classes: ["edge", "has_draft", "unverified"] },
    verified: false,
    active: false,
    muted: true,
    emails: [mail(3, null, "")],
    mail_marker: {
      key: "S3-264203->draft:7:has_draft",
      x: 262,
      y: 120,
      bulk: false,
      count: 1,
      label: "Mail: (no subject) from unknown sender",
      mail_ids: [3],
      expanded: [{ id: 3, x: 262, y: 120, label: "Mail: (no subject) from unknown sender" }],
    },
  });
  return {
    nodes: [first, second, draft],
    edges: [edge, draftEdge],
    agenda_groups: [
      {
        band: 0,
        agenda: "5.3.1.3",
        topic: "Security",
        x: 36,
        y: 36,
        width: 682,
        height: 96,
        lane_start: 0,
        lane_end: 1,
        lane_count: 1,
        node_ids: ["S3-264202", "S3-264203", "draft:7"],
      },
    ],
    bands: [
      {
        band: 0,
        agenda: "5.3.1.3",
        topic: "Security",
        y: 52,
        height: 76,
        lane_start: 0,
        lane_end: 1,
        lane_count: 1,
        node_ids: ["S3-264202", "S3-264203", "draft:7"],
      },
      {
        band: 1,
        agenda: "",
        topic: null,
        y: 232,
        height: 76,
        lane_start: 1,
        lane_end: 2,
        lane_count: 1,
        node_ids: [],
      },
    ],
    width: 740,
    height: 180,
    base_width: 740,
  };
}

describe("Mirko layout/tabs JSON parsing", () => {
  it("parses a complete Rust layout payload", () => {
    const raw = JSON.stringify(fixtureLayout());
    const layout = parseMirkoLayout(raw);
    assert.ok(layout);
    assert.equal(layout.nodes.length, 3);
    assert.equal(layout.nodes[0]?.id, "S3-264202");
    assert.equal(layout.edges[0]?.mail_marker?.count, 2);
    assert.equal(layout.agenda_groups[0]?.agenda, "5.3.1.3");
    assert.equal(layout.bands.length, 2);
    assert.equal(layout.width, 740);
  });

  it("returns null for missing, malformed or incomplete layout JSON", () => {
    assert.equal(parseMirkoLayout(null), null);
    assert.equal(parseMirkoLayout(""), null);
    assert.equal(parseMirkoLayout("   "), null);
    assert.equal(parseMirkoLayout("{not json"), null);
    assert.equal(parseMirkoLayout("{}"), null);
    assert.equal(parseMirkoLayout("null"), null);
    assert.equal(parseMirkoLayout("[]"), null);

    const noSegments = fixtureLayout() as unknown as {
      edges: Array<{ geometry: { segments: unknown[] } }>;
    };
    if (noSegments.edges[0]) noSegments.edges[0].geometry.segments = [];
    // Empty segments is still valid geometry; wrong shape is invalid.
    assert.ok(parseMirkoLayout(JSON.stringify(noSegments)));
    if (noSegments.edges[0]) noSegments.edges[0].geometry.segments = [{} as never];
    assert.equal(parseMirkoLayout(JSON.stringify(noSegments)), null);

    const badWidth = { ...fixtureLayout(), width: "740" };
    assert.equal(parseMirkoLayout(JSON.stringify(badWidth)), null);

    const missingFlags = fixtureLayout() as unknown as {
      nodes: Array<{ flags?: unknown }>;
    };
    if (missingFlags.nodes[0]) delete missingFlags.nodes[0].flags;
    assert.equal(parseMirkoLayout(JSON.stringify(missingFlags)), null);
  });

  it("parses lineage tabs with normalized filters and active fallback", () => {
    const tabs = parseMirkoTabs(
      JSON.stringify({
        views: [
          {
            id: "lineage-1",
            label: "Lineage",
            filters: { agenda: ["5.1"], type: ["CR"], include_ephemeral: false },
          },
          { id: "drafts", label: "Drafts" },
        ],
        active_id: "drafts",
      }),
    );
    assert.ok(tabs);
    assert.equal(tabs.activeId, "drafts");
    assert.equal(tabs.views.length, 2);
    assert.deepEqual(tabs.views[0]?.filters.agenda, ["5.1"]);
    assert.equal(tabs.views[0]?.filters.include_ephemeral, false);
    assert.deepEqual(tabs.views[1]?.filters.agenda, []);
    assert.equal(tabs.views[1]?.filters.include_ephemeral, true);

    const fallbackActive = parseMirkoTabs(
      JSON.stringify({ views: [{ id: "a", label: "A" }], active_id: "missing" }),
    );
    assert.equal(fallbackActive?.activeId, "a");

    assert.equal(parseMirkoTabs("not json"), null);
    assert.equal(parseMirkoTabs(JSON.stringify({ views: [{ id: 1 }] })), null);
    assert.equal(parseMirkoTabs(JSON.stringify({})), null);
  });
});

describe("Mirko camera, viewBox, zoom and pan helpers", () => {
  it("clamps zoom and preserves defaults for invalid values", () => {
    assert.equal(clampZoom(0.01), 0.2);
    assert.equal(clampZoom(10), 1.8);
    assert.equal(clampZoom(1), 1);
    assert.equal(clampZoom(Number.NaN), 1);
    assert.equal(formatSvgNumber(1.23456), "1.235");
    assert.equal(formatSvgNumber(-0), "0");
  });

  it("computes viewBox and clamps pan to layout bounds", () => {
    assert.deepEqual(cameraViewBox({ zoom: 1, x: 0, y: 0 }, 1000, 500, 500, 300), {
      x: 0,
      y: 0,
      width: 500,
      height: 300,
    });
    assert.deepEqual(clampCamera({ zoom: 1, x: 900, y: 900 }, 1000, 500, 500, 300), {
      zoom: 1,
      x: 500,
      y: 200,
    });
    assert.deepEqual(cameraViewBox({ zoom: 1.8, x: 1500, y: 800 }, 1800, 900, 900, 450), {
      x: 1300,
      y: 650,
      width: 500,
      height: 250,
    });
    assert.deepEqual(cameraViewBox({ zoom: 0.5, x: 100, y: 100 }, 1000, 500, 500, 300), {
      x: 0,
      y: 0,
      width: 1000,
      height: 600,
    });
    // Zero viewport falls back to layout dimensions.
    assert.deepEqual(cameraViewBox({ zoom: 1.8, x: 0, y: 0 }, 1800, 900, 0, 0), {
      x: 0,
      y: 0,
      width: 1000,
      height: 500,
    });
    assert.equal(
      viewBoxAttribute({ x: 0, y: 0, width: 500, height: 300 }),
      "0 0 500 300",
    );
    assert.equal(
      viewBoxAttribute({ x: 0.1234, y: 1, width: 500, height: 300 }),
      "0.123 1 500 300",
    );
  });

  it("pans by screen-pixel drag deltas and clamps", () => {
    assert.deepEqual(
      panCameraByPixels({ zoom: 1, x: 100, y: 100 }, 50, -25, 1000, 500, 500, 300),
      { zoom: 1, x: 50, y: 125 },
    );
    assert.deepEqual(
      panCameraByPixels({ zoom: 1, x: 100, y: 100 }, 5000, 5000, 1000, 500, 500, 300),
      { zoom: 1, x: 0, y: 0 },
    );
    assert.deepEqual(
      panCameraByPixels({ zoom: 1.8, x: 100, y: 100 }, 90, -36, 1800, 900, 900, 450),
      { zoom: 1.8, x: 50, y: 120 },
    );
    assert.deepEqual(
      panCameraByPixels({ zoom: 1.8, x: 100, y: 100 }, 9000, 9000, 1800, 900, 900, 450),
      { zoom: 1.8, x: 0, y: 0 },
    );
  });

  it("zooms at an anchor, by toolbar steps and by ctrl-wheel", () => {
    assert.deepEqual(
      zoomCameraAt({ zoom: 1, x: 0, y: 0 }, 1.5, 375, 225, 1500, 750, 750, 450),
      { zoom: 1.5, x: 125, y: 75 },
    );
    assert.deepEqual(
      zoomCameraAt({ zoom: 1, x: 0, y: 0 }, 1.5, 0, 0, 1500, 750, 750, 450),
      { zoom: 1.5, x: 0, y: 0 },
    );
    assert.equal(
      zoomCameraByStep({ zoom: 1, x: 0, y: 0 }, 1, 1000, 500, 500, 300).zoom,
      1.1,
    );
    assert.equal(
      zoomCameraByStep({ zoom: 1, x: 0, y: 0 }, -1, 1000, 500, 500, 300).zoom,
      0.9,
    );
    assert.equal(
      zoomCameraByStep({ zoom: 1.75, x: 0, y: 0 }, 1, 1000, 500, 500, 300).zoom,
      1.8,
    );
    assert.equal(
      zoomCameraByStep({ zoom: 0.25, x: 0, y: 0 }, -1, 1000, 500, 500, 300).zoom,
      0.2,
    );
    const wheelIn = zoomCameraByWheel(
      { zoom: 1, x: 100, y: 50 },
      -100,
      0,
      250,
      150,
      1000,
      500,
      500,
      300,
    );
    assert.ok(wheelIn.zoom > 1);
    const wheelPage = zoomCameraByWheel(
      { zoom: 1, x: 0, y: 0 },
      -1,
      1,
      250,
      150,
      1000,
      500,
      500,
      300,
    );
    assert.ok(wheelPage.zoom > 1);
    const wheelClamped = zoomCameraByWheel(
      { zoom: 1, x: 0, y: 0 },
      -100000,
      0,
      250,
      150,
      1000,
      500,
      500,
      300,
    );
    assert.equal(wheelClamped.zoom, 1.8);
  });

  it("computes agenda label scale and transforms", () => {
    assert.equal(agendaLabelScaleForZoom(1), 1);
    assert.equal(agendaLabelScaleForZoom(0.5), 2);
    assert.equal(agendaLabelScaleForZoom(0.1), 2.2);
    assert.equal(agendaLabelScaleForZoom(2), 0.5);
    assert.equal(agendaLabelScaleForZoom(0), 2.2);
    const group = { x: 36, y: 36, height: 96 };
    assert.equal(agendaLabelTransform(group, "top", 1), "translate(36, 36) scale(1)");
    assert.equal(agendaLabelTransform(group, "bottom", 2), "translate(36, 132) scale(2)");
  });
});

describe("Mirko SVG model and geometry helpers", () => {
  it("builds path strings for line, cubic and multi-segment geometry data", () => {
    const line: MirkoEdgeGeometry = straightGeometry("ignored");
    assert.equal(edgePathFromGeometry(line), "M 242 82 L 282 82");
    assert.equal(edgePathFromGeometry(cubicGeometry()), "M 242 82 C 262 82, 262 158, 282 158");

    const multi: MirkoEdgeGeometry = {
      start: { x: 1, y: 2 },
      end: { x: 9, y: 10 },
      segments: [
        { type: "line", start: { x: 1, y: 2 }, end: { x: 4, y: 2 } },
        {
          type: "cubic_bezier",
          start: { x: 4, y: 2 },
          control1: { x: 5, y: 2 },
          control2: { x: 6, y: 10 },
          end: { x: 7, y: 10 },
        },
        { type: "line", start: { x: 8, y: 10 }, end: { x: 9, y: 10 } },
      ],
      path: "ignored",
      midpoint: { x: 5, y: 6 },
    };
    assert.equal(
      edgePathFromGeometry(multi),
      "M 1 2 L 4 2 C 5 2, 6 10, 7 10 M 8 10 L 9 10",
    );

    const fallback: MirkoEdgeGeometry = {
      start: { x: 0, y: 0 },
      end: { x: 10, y: 20 },
      segments: [],
      path: "M 0 0 L 10 20",
      midpoint: { x: 5, y: 10 },
    };
    assert.equal(edgePathFromGeometry(fallback), "M 0 0 L 10 20");
    assert.equal(
      edgePathFromGeometry({ ...fallback, path: "" }),
      "M 0 0 L 10 20",
    );
  });

  it("maps Rust node flags/styles and selection into node models", () => {
    const node = positionedNode("S3-264202");
    const model = buildNodeModel(node, { selected: true });
    assert.ok(model.classes.includes("node"));
    assert.ok(model.classes.includes("state-approved"));
    assert.ok(model.classes.includes("selected"));
    assert.ok(model.classes.includes("tracked"));
    assert.ok(model.classes.includes("status-tint-support"));
    assert.equal(model.selected, true);
    assert.equal(model.draft, false);
    assert.equal(model.tracked, true);
    assert.equal(model.hasBadge, true);
    assert.equal(model.badgeClass, "status-badge-support");
    assert.equal(model.badgeGlyph, "✓");
    assert.equal(model.titleLabel.length, 26);
    assert.equal(model.title, "A very long title that should be truncated in the node label");
    assert.equal(model.titleLabel, "A very long title that sho");
    assert.equal(model.stateLabel, "approved");
    assert.equal(model.tdocLabel, "S3-264202");
    assert.equal(model.href, "/?tab=lineage&tdoc=S3-264202");
    assert.equal(
      buildNodeModel(node, { basePath: "/slug" }).href,
      "/slug/?tab=lineage&tdoc=S3-264202",
    );
    assert.match(model.ariaLabel, /^S3-264202 .* approved tracked$/);
    assert.match(model.preview, /S3-264202 — .* \(approved\) · 5\.3\.1\.3/);
    assert.equal(
      model.titleText,
      "S3-264202 — A very long title that should be truncated in the node label (approved) · 5.3.1.3",
    );

    const draftNode = positionedNode("draft:7", draftLineNode());
    const draftModel = buildNodeModel(draftNode, { selected: true });
    assert.equal(draftModel.draft, true);
    assert.ok(draftModel.classes.includes("draft"));
    assert.ok(draftModel.classes.includes("selected"));
    assert.equal(draftModel.tdocLabel, "DRAFT");
    assert.equal(draftModel.stateLabel, "present");
    assert.equal(draftModel.href, "/?tab=lineage&draft=7");
    assert.match(draftModel.ariaLabel, /^draft draft S3-264202\.docx for S3-264202 present$/);
    assert.equal(buildNodeModel(draftNode).hasBadge, false);

    const marked = positionedNode(
      "marked",
      lineNode({ notes_count: 2, node_status: null, is_hidden: true }),
    );
    marked.flags = {
      is_draft: false,
      is_tracked: false,
      is_provisional: false,
      is_hidden: true,
      has_status: false,
      has_notes: true,
      has_badge: true,
      has_conflict: true,
      has_notification: true,
    };
    marked.styles = {
      state_class: "state-approved",
      tint_class: "note-tint-note",
      badge_class: "note-badge",
      classes: ["node", "state-approved", "manually-hidden", "note-tint-note"],
    };
    const markedModel = buildNodeModel(marked, { selected: false });
    assert.ok(markedModel.classes.includes("manually-hidden"));
    assert.ok(markedModel.classes.includes("note-tint-note"));
    assert.ok(markedModel.classes.includes("has-conflict"));
    assert.ok(markedModel.classes.includes("has-notification"));
    assert.equal(markedModel.hasConflict, true);
    assert.equal(markedModel.hasNotification, true);
    assert.equal(markedModel.badgeClass, "note-badge");
    assert.equal(markedModel.badgeGlyph, "2");
    assert.match(markedModel.ariaLabel, /hidden conflict notified$/);
  });

  it("maps edge classes, paths, state and labels", () => {
    const active = buildEdgeModel(positionedEdge());
    assert.deepEqual(active.classes, ["edge", "revision_of", "verified"]);
    assert.equal(active.path, "M 242 82 L 282 82");
    assert.equal(active.state, "active");
    assert.equal(active.label, "");
    assert.match(active.title, /S3-264202 → S3-264203 \(revision_of, verified\)/);

    const muted = buildEdgeModel(
      positionedEdge({
        verified: false,
        active: false,
        muted: true,
        source_ref: "agenda",
        geometry: cubicGeometry(),
        style: { classes: ["edge", "has_draft", "unverified", "muted"] },
      }),
    );
    assert.ok(muted.classes.includes("muted"));
    assert.ok(muted.classes.includes("inactive"));
    assert.ok(muted.classes.includes("unverified"));
    assert.equal(muted.state, "muted");
    assert.equal(muted.label, "agenda");
    assert.equal(muted.path, "M 242 82 C 262 82, 262 158, 282 158");
    assert.match(muted.title, /inactive, muted.* · agenda$/);

    const inactive = buildEdgeModel(
      positionedEdge({ active: false, muted: false, style: { classes: ["edge"] } }),
    );
    assert.equal(inactive.state, "inactive");
    assert.ok(inactive.classes.includes("inactive"));
    assert.ok(inactive.classes.includes("muted"));
  });

  it("builds agenda group and band models with labels", () => {
    const layout = fixtureLayout();
    const groups = buildAgendaGroupModels(layout, 1);
    assert.equal(groups.length, 1);
    const group = groups[0];
    assert.ok(group);
    assert.equal(group.agenda, "5.3.1.3");
    assert.equal(group.topic, "Security");
    assert.equal(group.topTransform, "translate(36, 36) scale(1)");
    assert.equal(group.bottomTransform, "translate(36, 132) scale(1)");
    assert.deepEqual(group.classes, ["agenda-group"]);
    assert.equal(buildAgendaGroupModels(layout, 0.5)[0]?.topTransform, "translate(36, 36) scale(2)");
    assert.equal(buildAgendaGroupModels(layout, 2)[0]?.topTransform, "translate(36, 36) scale(0.5)");

    const bands = buildAgendaBandModels(layout);
    assert.equal(bands.length, 2);
    assert.equal(bands[0]?.unnamed, false);
    assert.equal(bands[0]?.label, "5.3.1.3");
    assert.equal(bands[1]?.unnamed, true);
    assert.equal(bands[1]?.label, "Unassigned");
    assert.deepEqual(bands[1]?.classes, ["agenda-band", "unnamed"]);
  });

  it("builds collapsed/expanded mail marker models and previews", () => {
    const layout = fixtureLayout();
    const collapsed = buildMailMarkerModels(layout, null);
    assert.equal(collapsed.length, 2);
    const bundle = collapsed[0];
    assert.ok(bundle);
    assert.equal(bundle.bulk, true);
    assert.equal(bundle.count, 2);
    assert.equal(bundle.x, 262);
    assert.equal(bundle.y, 82);
    assert.deepEqual(bundle.mailIds, [1, 2]);
    assert.equal(bundle.mails.length, 2);
    assert.equal(bundle.expandedMarker, false);

    const expanded = buildMailMarkerModels(layout, "S3-264202->S3-264203:revision_of");
    assert.equal(expanded.length, 3);
    assert.equal(expanded[0]?.bulk, false);
    assert.equal(expanded[0]?.expandedMarker, true);
    assert.equal(expanded[0]?.x, 262);
    assert.equal(expanded[0]?.y, 70);
    assert.equal(expanded[0]?.mails[0]?.id, 1);
    assert.equal(expanded[1]?.y, 94);
    assert.equal(expanded[1]?.mails[0]?.id, 2);
    assert.equal(expanded[2]?.count, 1);
    assert.equal(expanded[2]?.bulk, false);

    const preview = buildMailPreviewModel(
      Array.from({ length: 6 }, (_, index) =>
        mail(index + 1, index === 0 ? null : `Subject ${index + 1}`, index === 1 ? "" : `from${index}@example.test`),
      ),
    );
    assert.equal(preview.count, 6);
    assert.equal(preview.items.length, 4);
    assert.equal(preview.more, 2);
    assert.equal(preview.items[0]?.subject, "(no subject)");
    assert.equal(preview.items[1]?.from, "unknown sender");
    assert.equal(preview.items[1]?.subject, "Subject 2");
  });

  it("builds graph model, view links and selection", () => {
    const layout = fixtureLayout();
    const graph = buildGraphModel(layout, {
      selection: { tdoc: "S3-264202", draft: "" },
      zoom: 1,
      expandedEdgeKey: null,
      basePath: "/session",
    });
    assert.equal(graph.nodes.length, 3);
    assert.equal(graph.nodes[0]?.selected, true);
    assert.equal(graph.nodes[0]?.href, "/session/?tab=lineage&tdoc=S3-264202");
    assert.equal(graph.edges.length, 2);
    assert.equal(graph.agendaGroups.length, 1);
    assert.equal(graph.bands.length, 2);
    assert.equal(graph.mailMarkers.length, 2);

    const links = buildViewLinkModels(
      {
        views: [
          { id: "lineage-1", label: "Lineage", filters: parseMirkoTabs(JSON.stringify({ views: [{ id: "lineage-1", label: "Lineage" }] }))!.views[0]!.filters },
          { id: "drafts", label: "Drafts", filters: parseMirkoTabs(JSON.stringify({ views: [{ id: "drafts", label: "Drafts" }] }))!.views[0]!.filters },
        ],
        activeId: "drafts",
      },
      "/slug",
    );
    assert.equal(links[0]?.href, "/slug/?tab=lineage&view=lineage-1");
    assert.equal(links[1]?.active, true);
    assert.equal(lineageViewHref("a b", ""), "/?tab=lineage&view=a%20b");
    assert.deepEqual(buildViewLinkModels(null), []);
  });
});

describe("Mirko selection, hover and URL helpers", () => {
  it("normalizes selection and matches TDoc/draft nodes", () => {
    const selection = parseSelection("  S3-264202 ", "7");
    assert.deepEqual(selection, { tdoc: "S3-264202", draft: "7" });
    assert.deepEqual(parseSelection(null, "-1"), { tdoc: "", draft: "" });
    assert.deepEqual(parseSelection("S3-1", "0"), { tdoc: "S3-1", draft: "" });
    assert.deepEqual(parseSelection(undefined, undefined), { tdoc: "", draft: "" });

    const tdoc = positionedNode("S3-264202");
    const draft = positionedNode("draft:7", draftLineNode());
    assert.equal(isNodeSelected(tdoc, { tdoc: "S3-264202", draft: "" }), true);
    assert.equal(isNodeSelected(tdoc, { tdoc: "", draft: "7" }), false);
    assert.equal(isNodeSelected(draft, { tdoc: "", draft: "7" }), true);
    assert.equal(isNodeSelected(draft, { tdoc: "S3-264202", draft: "" }), false);
    assert.deepEqual(selectionForNode(tdoc), { tdoc: "S3-264202", draft: "" });
    assert.deepEqual(selectionForNode(draft), { tdoc: "", draft: "7" });
  });

  it("tracks hovered node ids", () => {
    assert.equal(updateHoveredNode(null, " S3-264202 "), "S3-264202");
    assert.equal(updateHoveredNode("S3-264202", "S3-264202"), "S3-264202");
    assert.equal(updateHoveredNode("S3-264202", " "), null);
    assert.equal(updateHoveredNode("S3-264202", null), null);
    assert.equal(isNodeHovered("S3-264202", "S3-264202"), true);
    assert.equal(isNodeHovered("S3-264202", null), false);
  });

  it("builds detail links and base-path aware URLs", () => {
    assert.equal(normalizeBasePath("/"), "");
    assert.equal(normalizeBasePath("/slug/"), "/slug");
    assert.equal(normalizeBasePath("slug"), "/slug");
    assert.equal(normalizeBasePath(""), "");
    assert.equal(basePathFromLocation("/"), "");
    assert.equal(basePathFromLocation("/slug/"), "/slug");
    assert.equal(basePathFromLocation("/slug"), "/slug");
    assert.equal(basePathFromLocation("/static/app.js"), "");
    assert.equal(basePathFromLocation(""), "");

    assert.equal(
      nodeDetailHref(lineNode({ tdoc_number: "S3 1/2" })),
      "/?tab=lineage&tdoc=S3%201%2F2",
    );
    assert.equal(
      nodeDetailHref(lineNode({ tdoc_number: "S3 1/2" }), "/slug/"),
      "/slug/?tab=lineage&tdoc=S3%201%2F2",
    );
    assert.equal(
      nodeDetailHref(draftLineNode({ artifact_id: 12, node_kind: "draft" })),
      "/?tab=lineage&draft=12",
    );
    assert.equal(
      nodeDetailHref(
        draftLineNode({ artifact_id: null, attached_to: "S3-9", tdoc_number: "draft:0" }),
      ),
      "/?tab=lineage&tdoc=S3-9",
    );
    assert.equal(
      nodeDetailHref(
        lineNode({
          node_kind: "draft",
          tdoc_number: "draft:no-artifact",
          artifact_id: null,
          attached_to: null,
        }),
      ),
      "/?tab=lineage&tdoc=draft%3Ano-artifact",
    );
    assert.equal(mailDetailHref(42), "/?tab=mail&mail=42");
    assert.equal(mailDetailHref(42, "/slug"), "/slug/?tab=mail&mail=42");
    assert.equal(mailApiUrl(42), "/api/v1/mail/42");
    assert.equal(mailApiUrl(42, "/slug/"), "/slug/api/v1/mail/42");
  });
});

describe("Mirko DOM island guards", () => {
  it("returns a no-op disposer when there is no document", () => {
    const dispose = initMirko();
    assert.equal(typeof dispose, "function");
    dispose();
  });

  it("returns a no-op disposer when the lineage hook is absent", () => {
    const doc = {
      querySelector: (_selector: string) => null,
    } as unknown as Document;
    const dispose = initMirko(doc);
    assert.equal(typeof dispose, "function");
    dispose();
  });

  it("leaves the SSR host and fallback untouched for invalid layout JSON", () => {
    let hostAttributeWrites = 0;
    let fallbackAttributeWrites = 0;
    const host = {
      getAttribute: (name: string) =>
        name === "data-layout" ? "{not json" : null,
      setAttribute: () => {
        hostAttributeWrites += 1;
      },
    };
    const fallback = {
      hidden: false,
      setAttribute: () => {
        fallbackAttributeWrites += 1;
      },
      removeAttribute: () => {},
    };
    const doc = {
      querySelector: (selector: string) => {
        if (selector.includes("lineageGraph")) return host;
        if (selector.includes("lineageFallback")) return fallback;
        return null;
      },
      querySelectorAll: () => [],
    } as unknown as Document;
    const dispose = initMirko(doc);
    assert.equal(typeof dispose, "function");
    assert.equal(fallback.hidden, false);
    assert.equal(hostAttributeWrites, 0);
    assert.equal(fallbackAttributeWrites, 0);
    dispose();
  });
});
