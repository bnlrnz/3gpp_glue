// Thin Mirko lineage SVG island (S6-34).
//
// Layout, filtering, draft chaining and geometry come from Rust
// (`glue_meetings::lineage::layout::LineageLayout`) via the session SSR
// `data-layout` hook. This module only parses/render-checks the JSON, turns the
// laid-out geometry into SVG elements with `createElementNS`, and handles local
// browser interaction (selection, hover previews, pan/zoom, mail markers and
// the mail dialog). No topology/filter/lane layout logic lives here.

// ---------------------------------------------------------------------------
// JSON model types (mirror `glue_meetings::lineage::layout` serde output)
// ---------------------------------------------------------------------------

export interface MirkoPoint {
  x: number;
  y: number;
}

export interface MirkoNodeFlags {
  is_draft: boolean;
  is_tracked: boolean;
  is_provisional: boolean;
  is_hidden: boolean;
  has_status: boolean;
  has_notes: boolean;
  has_badge: boolean;
  /** Optional forward-compatible markers (not emitted by S6-32 today). */
  has_conflict?: boolean;
  has_notification?: boolean;
}

export interface MirkoNodeStyles {
  state_class: string;
  tint_class: string;
  badge_class: string;
  classes: string[];
}

export interface MirkoLineageNode {
  tdoc_number: string;
  title: string | null;
  decision: string | null;
  state_source: string | null;
  agenda_item: string | null;
  topic: string | null;
  type: string | null;
  source: string | null;
  is_tracked: boolean;
  is_provisional: boolean;
  first_seen_at: string | null;
  notes_count: number;
  node_status: string | null;
  is_hidden: boolean;
  node_kind: string;
  attached_to: string | null;
  artifact_id: number | null;
  logical_path: string | null;
  status: string | null;
  remote_mtime: string | null;
  filename?: string | null;
  kind?: string | null;
  blob_hash?: string | null;
  remote_size?: number | null;
  is_ephemeral?: boolean | null;
  merged_from?: unknown[];
}

export interface MirkoPositionedNode {
  id: string;
  node_kind: string;
  node: MirkoLineageNode;
  x: number;
  y: number;
  width: number;
  height: number;
  depth: number;
  lane: number;
  band: number;
  flags: MirkoNodeFlags;
  styles: MirkoNodeStyles;
}

export interface MirkoLineSegment {
  type: "line";
  start: MirkoPoint;
  end: MirkoPoint;
}

export interface MirkoCubicSegment {
  type: "cubic_bezier";
  start: MirkoPoint;
  control1: MirkoPoint;
  control2: MirkoPoint;
  end: MirkoPoint;
}

export type MirkoEdgeSegment = MirkoLineSegment | MirkoCubicSegment;

export interface MirkoEdgeGeometry {
  start: MirkoPoint;
  end: MirkoPoint;
  segments: MirkoEdgeSegment[];
  path: string;
  midpoint: MirkoPoint;
}

export interface MirkoEdgeStyle {
  classes: string[];
}

export interface MirkoExpandedMailMarker {
  id: number;
  x: number;
  y: number;
  label: string;
}

export interface MirkoEdgeMailMarker {
  key: string;
  x: number;
  y: number;
  bulk: boolean;
  count: number;
  label: string;
  mail_ids: number[];
  expanded: MirkoExpandedMailMarker[];
}

export interface MirkoMailSummary {
  id: number;
  message_id: string;
  thread_id: number | null;
  subject: string | null;
  from_addr: string | null;
  to_addrs: string | null;
  cc_addrs: string | null;
  date_utc: string | null;
  agenda_item: string | null;
  meeting_id: string | null;
  ingested_at: string;
  inference: unknown;
}

export interface MirkoPositionedEdge {
  id: string;
  key: string;
  index: number;
  source: string;
  target: string;
  kind: string;
  confidence: number;
  verified: boolean;
  active: boolean;
  muted: boolean;
  source_ref: string | null;
  source_band: number;
  target_band: number;
  geometry: MirkoEdgeGeometry;
  style: MirkoEdgeStyle;
  emails: MirkoMailSummary[];
  mail_marker: MirkoEdgeMailMarker | null;
}

export interface MirkoAgendaBand {
  band: number;
  agenda: string;
  topic: string | null;
  y: number;
  height: number;
  lane_start: number;
  lane_end: number;
  lane_count: number;
  node_ids: string[];
}

export interface MirkoAgendaGroupBox {
  band: number;
  agenda: string;
  topic: string | null;
  x: number;
  y: number;
  width: number;
  height: number;
  lane_start: number;
  lane_end: number;
  lane_count: number;
  node_ids: string[];
}

export interface MirkoLineageLayout {
  nodes: MirkoPositionedNode[];
  edges: MirkoPositionedEdge[];
  agenda_groups: MirkoAgendaGroupBox[];
  bands: MirkoAgendaBand[];
  width: number;
  height: number;
  base_width: number;
}

export interface MirkoFilters {
  agenda: string[];
  type: string[];
  state: string[];
  source: string[];
  tracked: boolean;
  include_ephemeral: boolean;
  hide_withdrawn: boolean;
  hide_not_treated: boolean;
  hide_unknown: boolean;
  show_hidden: boolean;
}

export interface MirkoTabView {
  id: string;
  label: string;
  filters: MirkoFilters;
}

export interface MirkoTabs {
  views: MirkoTabView[];
  activeId: string;
}

// ---------------------------------------------------------------------------
// JSON parsing / validation
// ---------------------------------------------------------------------------

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === "string");
}

function isOptionalBoolean(value: unknown): boolean {
  return value === undefined || typeof value === "boolean";
}

function isPoint(value: unknown): value is MirkoPoint {
  return isRecord(value) && isFiniteNumber(value.x) && isFiniteNumber(value.y);
}

function isEdgeSegment(value: unknown): value is MirkoEdgeSegment {
  if (!isRecord(value) || typeof value.type !== "string") return false;
  if (value.type === "line") {
    return isPoint(value.start) && isPoint(value.end);
  }
  if (value.type === "cubic_bezier") {
    return (
      isPoint(value.start) &&
      isPoint(value.control1) &&
      isPoint(value.control2) &&
      isPoint(value.end)
    );
  }
  return false;
}

function isEdgeGeometry(value: unknown): value is MirkoEdgeGeometry {
  return (
    isRecord(value) &&
    isPoint(value.start) &&
    isPoint(value.end) &&
    isPoint(value.midpoint) &&
    typeof value.path === "string" &&
    Array.isArray(value.segments) &&
    value.segments.every(isEdgeSegment)
  );
}

function isNodeFlags(value: unknown): value is MirkoNodeFlags {
  if (!isRecord(value)) return false;
  return (
    typeof value.is_draft === "boolean" &&
    typeof value.is_tracked === "boolean" &&
    typeof value.is_provisional === "boolean" &&
    typeof value.is_hidden === "boolean" &&
    typeof value.has_status === "boolean" &&
    typeof value.has_notes === "boolean" &&
    typeof value.has_badge === "boolean" &&
    isOptionalBoolean(value.has_conflict) &&
    isOptionalBoolean(value.has_notification)
  );
}

function isNodeStyles(value: unknown): value is MirkoNodeStyles {
  return (
    isRecord(value) &&
    typeof value.state_class === "string" &&
    typeof value.tint_class === "string" &&
    typeof value.badge_class === "string" &&
    isStringArray(value.classes)
  );
}

function isLineageNode(value: unknown): value is MirkoLineageNode {
  if (!isRecord(value)) return false;
  return (
    typeof value.tdoc_number === "string" &&
    typeof value.node_kind === "string" &&
    typeof value.is_tracked === "boolean" &&
    typeof value.is_provisional === "boolean" &&
    typeof value.notes_count === "number" &&
    typeof value.is_hidden === "boolean"
  );
}

function isPositionedNode(value: unknown): value is MirkoPositionedNode {
  if (!isRecord(value)) return false;
  return (
    typeof value.id === "string" &&
    typeof value.node_kind === "string" &&
    isLineageNode(value.node) &&
    isFiniteNumber(value.x) &&
    isFiniteNumber(value.y) &&
    isFiniteNumber(value.width) &&
    value.width > 0 &&
    isFiniteNumber(value.height) &&
    value.height > 0 &&
    isFiniteNumber(value.depth) &&
    isFiniteNumber(value.lane) &&
    isFiniteNumber(value.band) &&
    isNodeFlags(value.flags) &&
    isNodeStyles(value.styles)
  );
}

function isMailSummary(value: unknown): value is MirkoMailSummary {
  return (
    isRecord(value) &&
    isFiniteNumber(value.id) &&
    typeof value.message_id === "string" &&
    typeof value.ingested_at === "string"
  );
}

function isExpandedMailMarker(value: unknown): value is MirkoExpandedMailMarker {
  return (
    isRecord(value) &&
    isFiniteNumber(value.id) &&
    isFiniteNumber(value.x) &&
    isFiniteNumber(value.y) &&
    typeof value.label === "string"
  );
}

function isMailMarker(value: unknown): value is MirkoEdgeMailMarker {
  return (
    isRecord(value) &&
    typeof value.key === "string" &&
    isFiniteNumber(value.x) &&
    isFiniteNumber(value.y) &&
    typeof value.bulk === "boolean" &&
    isFiniteNumber(value.count) &&
    typeof value.label === "string" &&
    Array.isArray(value.mail_ids) &&
    value.mail_ids.every((id) => isFiniteNumber(id)) &&
    Array.isArray(value.expanded) &&
    value.expanded.every(isExpandedMailMarker)
  );
}

function isPositionedEdge(value: unknown): value is MirkoPositionedEdge {
  if (!isRecord(value)) return false;
  return (
    typeof value.id === "string" &&
    typeof value.key === "string" &&
    isFiniteNumber(value.index) &&
    typeof value.source === "string" &&
    typeof value.target === "string" &&
    typeof value.kind === "string" &&
    isFiniteNumber(value.confidence) &&
    typeof value.verified === "boolean" &&
    typeof value.active === "boolean" &&
    typeof value.muted === "boolean" &&
    (value.source_ref === null || typeof value.source_ref === "string") &&
    isFiniteNumber(value.source_band) &&
    isFiniteNumber(value.target_band) &&
    isEdgeGeometry(value.geometry) &&
    isRecord(value.style) &&
    isStringArray(value.style.classes) &&
    Array.isArray(value.emails) &&
    value.emails.every(isMailSummary) &&
    (value.mail_marker === null || isMailMarker(value.mail_marker))
  );
}

function isAgendaBand(value: unknown): value is MirkoAgendaBand {
  return (
    isRecord(value) &&
    isFiniteNumber(value.band) &&
    typeof value.agenda === "string" &&
    (value.topic === null || typeof value.topic === "string") &&
    isFiniteNumber(value.y) &&
    isFiniteNumber(value.height) &&
    isFiniteNumber(value.lane_start) &&
    isFiniteNumber(value.lane_end) &&
    isFiniteNumber(value.lane_count) &&
    isStringArray(value.node_ids)
  );
}

function isAgendaGroupBox(value: unknown): value is MirkoAgendaGroupBox {
  return (
    isRecord(value) &&
    isFiniteNumber(value.band) &&
    typeof value.agenda === "string" &&
    (value.topic === null || typeof value.topic === "string") &&
    isFiniteNumber(value.x) &&
    isFiniteNumber(value.y) &&
    isFiniteNumber(value.width) &&
    isFiniteNumber(value.height) &&
    isFiniteNumber(value.lane_start) &&
    isFiniteNumber(value.lane_end) &&
    isFiniteNumber(value.lane_count) &&
    isStringArray(value.node_ids)
  );
}

/**
 * Parse and validate the Rust `LineageLayout` JSON from a `data-layout`
 * attribute. Returns `null` for missing, malformed, or incomplete payloads so
 * the no-JS fallback table stays visible.
 */
export function parseMirkoLayout(raw: string | null | undefined): MirkoLineageLayout | null {
  if (typeof raw !== "string" || !raw.trim()) return null;
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(value)) return null;
  if (
    !Array.isArray(value.nodes) ||
    !value.nodes.every(isPositionedNode) ||
    !Array.isArray(value.edges) ||
    !value.edges.every(isPositionedEdge) ||
    !Array.isArray(value.agenda_groups) ||
    !value.agenda_groups.every(isAgendaGroupBox) ||
    !Array.isArray(value.bands) ||
    !value.bands.every(isAgendaBand) ||
    !isFiniteNumber(value.width) ||
    value.width <= 0 ||
    !isFiniteNumber(value.height) ||
    value.height <= 0 ||
    !isFiniteNumber(value.base_width) ||
    value.base_width <= 0
  ) {
    return null;
  }
  return value as unknown as MirkoLineageLayout;
}

function parseStringList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const result: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item) result.push(item);
  }
  return result;
}

function parseBool(value: unknown, fallback: boolean): boolean {
  return typeof value === "boolean" ? value : fallback;
}

function parseMirkoFilters(value: unknown): MirkoFilters {
  const raw = isRecord(value) ? value : {};
  return {
    agenda: parseStringList(raw.agenda),
    type: parseStringList(raw.type),
    state: parseStringList(raw.state),
    source: parseStringList(raw.source),
    tracked: parseBool(raw.tracked, false),
    include_ephemeral: parseBool(raw.include_ephemeral, true),
    hide_withdrawn: parseBool(raw.hide_withdrawn, false),
    hide_not_treated: parseBool(raw.hide_not_treated, false),
    hide_unknown: parseBool(raw.hide_unknown, false),
    show_hidden: parseBool(raw.show_hidden, false),
  };
}

/**
 * Parse the `{views, active_id}` JSON from `data-tabs` (or
 * `/api/v1/lineage-views`). Returns `null` on malformed input.
 */
export function parseMirkoTabs(raw: string | null | undefined): MirkoTabs | null {
  if (typeof raw !== "string" || !raw.trim()) return null;
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(value) || !Array.isArray(value.views)) return null;
  const views: MirkoTabView[] = [];
  for (const item of value.views) {
    if (!isRecord(item) || typeof item.id !== "string" || typeof item.label !== "string") {
      return null;
    }
    views.push({
      id: item.id,
      label: item.label,
      filters: parseMirkoFilters(item.filters),
    });
  }
  const requested =
    typeof value.active_id === "string" ? value.active_id : "";
  const activeId =
    requested && views.some((view) => view.id === requested)
      ? requested
      : views[0]?.id ?? "";
  return { views, activeId };
}

// ---------------------------------------------------------------------------
// Numeric / formatting helpers
// ---------------------------------------------------------------------------

/** Deterministic compact number formatting for SVG attributes and paths. */
export function formatSvgNumber(value: number): string {
  if (!Number.isFinite(value)) return "0";
  const rounded = Math.round(value * 1000) / 1000;
  if (Object.is(rounded, -0)) return "0";
  return String(rounded);
}

function clampNumber(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  return Math.min(max, Math.max(min, value));
}

// ---------------------------------------------------------------------------
// SVG geometry helpers
// ---------------------------------------------------------------------------

function pointPair(point: MirkoPoint): string {
  return `${formatSvgNumber(point.x)} ${formatSvgNumber(point.y)}`;
}

/**
 * Build the SVG `d` string from the Rust `EdgeGeometry.segments` data
 * (straight `line` or `cubic_bezier`). Falls back to `geometry.path` when no
 * segments are present, and finally to a straight line from start to end.
 */
export function edgePathFromGeometry(geometry: MirkoEdgeGeometry): string {
  const segments = geometry.segments;
  if (segments.length === 0) {
    if (typeof geometry.path === "string" && geometry.path.trim()) return geometry.path.trim();
    return `M ${pointPair(geometry.start)} L ${pointPair(geometry.end)}`;
  }

  let path = "";
  let last: MirkoPoint | null = null;
  for (const segment of segments) {
    if (segment.type === "line") {
      if (!last || last.x !== segment.start.x || last.y !== segment.start.y) {
        path += `${path ? " " : ""}M ${pointPair(segment.start)}`;
      }
      path += ` L ${pointPair(segment.end)}`;
      last = segment.end;
    } else {
      if (!last || last.x !== segment.start.x || last.y !== segment.start.y) {
        path += `${path ? " " : ""}M ${pointPair(segment.start)}`;
      }
      path +=
        ` C ${pointPair(segment.control1)}, ${pointPair(segment.control2)}, ` +
        pointPair(segment.end);
      last = segment.end;
    }
  }
  return path.trim();
}

/**
 * Compute the agenda label scale for a zoom factor, matching legacy
 * `Math.min(1 / zoom, 2.2)` (`LayoutOptions::label_scale_for_zoom`).
 */
export function agendaLabelScaleForZoom(zoom: number): number {
  if (!Number.isFinite(zoom) || zoom <= 0) return MIRKO_AGENDA_LABEL_MAX_SCALE;
  return Math.min(1 / zoom, MIRKO_AGENDA_LABEL_MAX_SCALE);
}

/** SVG transform for an agenda label at the top or bottom of its group box. */
export function agendaLabelTransform(
  group: Pick<MirkoAgendaGroupBox, "x" | "y" | "height">,
  placement: "top" | "bottom",
  labelScale: number,
): string {
  const y = placement === "bottom" ? group.y + group.height : group.y;
  const scale = Number.isFinite(labelScale) ? labelScale : 1;
  return `translate(${formatSvgNumber(group.x)}, ${formatSvgNumber(y)}) scale(${formatSvgNumber(scale)})`;
}

// ---------------------------------------------------------------------------
// Camera / viewBox / zoom / pan
// ---------------------------------------------------------------------------

export const MIRKO_MIN_ZOOM = 0.2;
export const MIRKO_MAX_ZOOM = 1.8;
export const MIRKO_ZOOM_STEP = 0.1;
export const MIRKO_WHEEL_ZOOM_FACTOR = 0.0015;
export const MIRKO_AGENDA_LABEL_MAX_SCALE = 2.2;

export interface MirkoCamera {
  zoom: number;
  x: number;
  y: number;
}

export interface MirkoViewBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** Clamp zoom to the legacy range, defaulting invalid values to 1. */
export function clampZoom(zoom: number): number {
  if (!Number.isFinite(zoom)) return 1;
  return Math.min(MIRKO_MAX_ZOOM, Math.max(MIRKO_MIN_ZOOM, zoom));
}

function viewportSize(
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): { width: number; height: number } {
  const layoutW = isFiniteNumber(layoutWidth) && layoutWidth > 0 ? layoutWidth : 320;
  const layoutH = isFiniteNumber(layoutHeight) && layoutHeight > 0 ? layoutHeight : 180;
  return {
    width: isFiniteNumber(viewportWidth) && viewportWidth > 0 ? viewportWidth : layoutW,
    height: isFiniteNumber(viewportHeight) && viewportHeight > 0 ? viewportHeight : layoutH,
  };
}

/** Clamp zoom and pan (viewBox origin in content coordinates) to canvas bounds. */
export function clampCamera(
  camera: MirkoCamera,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoCamera {
  const layoutW = isFiniteNumber(layoutWidth) && layoutWidth > 0 ? layoutWidth : 320;
  const layoutH = isFiniteNumber(layoutHeight) && layoutHeight > 0 ? layoutHeight : 180;
  const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const zoom = clampZoom(camera.zoom);
  const viewWidth = viewport.width / zoom;
  const viewHeight = viewport.height / zoom;
  const maxX = Math.max(0, layoutW - viewWidth);
  const maxY = Math.max(0, layoutH - viewHeight);
  return {
    zoom,
    x: clampNumber(camera.x, 0, maxX),
    y: clampNumber(camera.y, 0, maxY),
  };
}

/** Compute the SVG viewBox for the camera at the current viewport size. */
export function cameraViewBox(
  camera: MirkoCamera,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoViewBox {
  const clamped = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  return {
    x: clamped.x,
    y: clamped.y,
    width: viewport.width / clamped.zoom,
    height: viewport.height / clamped.zoom,
  };
}

export function viewBoxAttribute(viewBox: MirkoViewBox): string {
  return [
    formatSvgNumber(viewBox.x),
    formatSvgNumber(viewBox.y),
    formatSvgNumber(viewBox.width),
    formatSvgNumber(viewBox.height),
  ].join(" ");
}

/** Pan the camera by screen-pixel drag deltas (content follows the pointer). */
export function panCameraByPixels(
  camera: MirkoCamera,
  deltaX: number,
  deltaY: number,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoCamera {
  const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const dx = Number.isFinite(deltaX) ? deltaX : 0;
  const dy = Number.isFinite(deltaY) ? deltaY : 0;
  return clampCamera(
    {
      zoom: current.zoom,
      x: current.x - dx / current.zoom,
      y: current.y - dy / current.zoom,
    },
    layoutWidth,
    layoutHeight,
    viewportWidth,
    viewportHeight,
  );
}

/**
 * Zoom while keeping the content point under a viewport-relative anchor
 * (`anchorX`, `anchorY` in CSS pixels from the viewport top-left) fixed.
 */
export function zoomCameraAt(
  camera: MirkoCamera,
  nextZoom: number,
  anchorX: number,
  anchorY: number,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoCamera {
  const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const zoom = clampZoom(nextZoom);
  const fractionX = clampNumber(anchorX / viewport.width, 0, 1);
  const fractionY = clampNumber(anchorY / viewport.height, 0, 1);
  const contentX = current.x + fractionX * (viewport.width / current.zoom);
  const contentY = current.y + fractionY * (viewport.height / current.zoom);
  return clampCamera(
    {
      zoom,
      x: contentX - fractionX * (viewport.width / zoom),
      y: contentY - fractionY * (viewport.height / zoom),
    },
    layoutWidth,
    layoutHeight,
    viewportWidth,
    viewportHeight,
  );
}

export function zoomCameraByStep(
  camera: MirkoCamera,
  direction: number,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoCamera {
  const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const step = direction > 0 ? 1 : direction < 0 ? -1 : 0;
  const nextZoom = clampZoom(
    Math.round((current.zoom + step * MIRKO_ZOOM_STEP) * 1000) / 1000,
  );
  return zoomCameraAt(
    current,
    nextZoom,
    viewport.width / 2,
    viewport.height / 2,
    layoutWidth,
    layoutHeight,
    viewportWidth,
    viewportHeight,
  );
}

export function zoomCameraByWheel(
  camera: MirkoCamera,
  deltaY: number,
  deltaMode: number,
  anchorX: number,
  anchorY: number,
  layoutWidth: number,
  layoutHeight: number,
  viewportWidth: number,
  viewportHeight: number,
): MirkoCamera {
  const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
  const delta = deltaMode === 1 ? deltaY * 16 : deltaY;
  const factor = Math.exp(-delta * MIRKO_WHEEL_ZOOM_FACTOR);
  const nextZoom = clampZoom(current.zoom * factor);
  return zoomCameraAt(
    current,
    nextZoom,
    anchorX,
    anchorY,
    layoutWidth,
    layoutHeight,
    viewportWidth,
    viewportHeight,
  );
}

// ---------------------------------------------------------------------------
// Selection / hover / URL helpers
// ---------------------------------------------------------------------------

export interface MirkoSelection {
  tdoc: string;
  draft: string;
}

/** Normalize `data-selected-tdoc` / `data-selected-draft` values. */
export function parseSelection(
  selectedTdoc: string | null | undefined,
  selectedDraft: string | null | undefined,
): MirkoSelection {
  const tdoc = typeof selectedTdoc === "string" ? selectedTdoc.trim() : "";
  const draftText = typeof selectedDraft === "string" ? selectedDraft.trim() : "";
  const draft = /^[1-9]\d*$/.test(draftText) ? draftText : "";
  return { tdoc, draft };
}

/** True when the Rust-positioned node matches the current detail selection. */
export function isNodeSelected(node: MirkoPositionedNode, selection: MirkoSelection): boolean {
  if (node.node.node_kind === "draft" || node.flags.is_draft) {
    return (
      selection.draft !== "" &&
      node.node.artifact_id !== null &&
      node.node.artifact_id !== undefined &&
      String(node.node.artifact_id) === selection.draft
    );
  }
  return selection.tdoc !== "" && node.node.tdoc_number === selection.tdoc;
}

export function selectionForNode(node: MirkoPositionedNode): MirkoSelection {
  if (node.node.node_kind === "draft" && node.node.artifact_id != null) {
    return { tdoc: "", draft: String(node.node.artifact_id) };
  }
  return { tdoc: node.node.tdoc_number, draft: "" };
}

/** Normalize the hovered-node id helper (empty -> null). */
export function updateHoveredNode(current: string | null, next: string | null): string | null {
  const normalized = typeof next === "string" ? next.trim() : "";
  if (!normalized) return null;
  return normalized === current ? current : normalized;
}

export function isNodeHovered(nodeId: string, hoveredId: string | null): boolean {
  return hoveredId !== null && hoveredId === nodeId;
}

/** Normalize an optional application base path (for gateway prefixing). */
export function normalizeBasePath(basePath: string | null | undefined): string {
  if (typeof basePath !== "string") return "";
  const trimmed = basePath.trim();
  if (!trimmed || trimmed === "/") return "";
  const prefixed = trimmed.startsWith("/") ? trimmed : `/${trimmed}`;
  return prefixed.replace(/\/+$/, "");
}

/**
 * Derive an application base path from `location.pathname`. The session UI is
 * served at `/` today; the gateway can mount it at `/<slug>/` later.
 */
export function basePathFromLocation(pathname: string | null | undefined): string {
  if (typeof pathname !== "string" || !pathname) return "";
  if (pathname === "/") return "";
  if (pathname.endsWith("/")) return normalizeBasePath(pathname.slice(0, -1));
  if (!pathname.includes(".")) return normalizeBasePath(pathname);
  return "";
}

/** Detail URL for a lineage node (TDoc number or draft artifact id). */
export function nodeDetailHref(node: MirkoLineageNode, basePath = ""): string {
  const prefix = normalizeBasePath(basePath);
  if (node.node_kind === "draft") {
    if (node.artifact_id != null && Number.isInteger(node.artifact_id) && node.artifact_id > 0) {
      return `${prefix}/?tab=lineage&draft=${node.artifact_id}`;
    }
    const fallback = (node.attached_to ?? "").trim() || node.tdoc_number;
    return `${prefix}/?tab=lineage&tdoc=${encodeURIComponent(fallback)}`;
  }
  return `${prefix}/?tab=lineage&tdoc=${encodeURIComponent(node.tdoc_number)}`;
}

export function mailDetailHref(mailId: number, basePath = ""): string {
  return `${normalizeBasePath(basePath)}/?tab=mail&mail=${mailId}`;
}

export function mailApiUrl(mailId: number, basePath = ""): string {
  return `${normalizeBasePath(basePath)}/api/v1/mail/${mailId}`;
}

/** Partial SSR URL that renders only the selected node detail panel. */
export function detailFragmentUrl(
  selection: MirkoSelection,
  viewId = "",
  basePath = "",
): string {
  const params: string[] = [];
  if (selection.tdoc) {
    params.push(`tdoc=${encodeURIComponent(selection.tdoc)}`);
  } else if (selection.draft) {
    params.push(`draft=${encodeURIComponent(selection.draft)}`);
  }
  if (viewId) {
    params.push(`view=${encodeURIComponent(viewId)}`);
  }
  const query = params.length > 0 ? `?${params.join("&")}` : "";
  return `${normalizeBasePath(basePath)}/ui/detail${query}`;
}

export function lineageViewHref(viewId: string, basePath = ""): string {
  return `${normalizeBasePath(basePath)}/?tab=lineage&view=${encodeURIComponent(viewId)}`;
}

// ---------------------------------------------------------------------------
// Model builders for SVG rendering
// ---------------------------------------------------------------------------

export function truncateLabel(value: string, maxChars: number): string {
  if (!Number.isFinite(maxChars) || maxChars <= 0) return "";
  return value.length > maxChars ? value.slice(0, Math.max(0, maxChars - 1)) + "…" : value;
}

export interface MirkoNodeModel {
  id: string;
  nodeKind: string;
  tdocNumber: string;
  title: string;
  x: number;
  y: number;
  width: number;
  height: number;
  depth: number;
  lane: number;
  band: number;
  classes: string[];
  selected: boolean;
  draft: boolean;
  tracked: boolean;
  provisional: boolean;
  hidden: boolean;
  hasStatus: boolean;
  hasNotes: boolean;
  hasBadge: boolean;
  hasConflict: boolean;
  hasNotification: boolean;
  badgeClass: string;
  badgeTitle: string;
  badgeGlyph: string;
  stateClass: string;
  stateLabel: string;
  tdocLabel: string;
  titleLabel: string;
  ariaLabel: string;
  titleText: string;
  preview: string;
  href: string;
  attachmentId: number | null;
  selection: MirkoSelection;
}

export interface MirkoNodeModelOptions {
  selected?: boolean;
  basePath?: string;
}

function statusGlyph(status: string | null | undefined, notesCount: number): string {
  const normalized = (status ?? "").trim().toLowerCase();
  if (normalized === "support") return "✓";
  if (normalized === "object") return "✕";
  if (normalized === "clarify") return "?";
  if (normalized !== "") return "•";
  if (notesCount > 9) return "9+";
  return notesCount > 0 ? String(notesCount) : "";
}

function buildNodeAriaLabel(
  node: MirkoLineageNode,
  conflict: boolean,
  notification: boolean,
): string {
  if (node.node_kind === "draft") {
    return (
      `draft ${node.title ?? ""} for ${node.attached_to ?? ""} ` +
      `${node.status ?? "unknown"}${node.is_tracked ? " tracked" : ""}` +
      `${node.is_hidden ? " hidden" : ""}` +
      `${conflict ? " conflict" : ""}${notification ? " notified" : ""}`
    );
  }
  return (
    `${node.tdoc_number} ${node.title ?? ""} ${node.decision ?? "unknown"}` +
    `${node.is_tracked ? " tracked" : ""}${
      node.is_provisional ? " provisional" : ""
    }${node.is_hidden ? " hidden" : ""}` +
    `${conflict ? " conflict" : ""}${notification ? " notified" : ""}`
  );
}

export function buildNodeModel(
  node: MirkoPositionedNode,
  options: MirkoNodeModelOptions = {},
): MirkoNodeModel {
  const raw = node.node;
  const flags = node.flags;
  const draft = node.node_kind === "draft" || flags.is_draft;
  const conflict = flags.has_conflict === true;
  const notification = flags.has_notification === true;
  const classes: string[] = [];
  const pushClass = (token: string): void => {
    if (token && !classes.includes(token)) classes.push(token);
  };
  for (const token of node.styles.classes) pushClass(token);
  pushClass("node");
  if (node.styles.state_class) pushClass(node.styles.state_class);
  if (flags.is_tracked) pushClass("tracked");
  if (flags.is_provisional) pushClass("provisional");
  if (draft) pushClass("draft");
  if (flags.is_hidden) pushClass("manually-hidden");
  if (node.styles.tint_class) pushClass(node.styles.tint_class);
  if (conflict) pushClass("has-conflict");
  if (notification) pushClass("has-notification");
  if (options.selected) pushClass("selected");

  const title = raw.title?.trim() || "Untitled";
  const state = raw.status?.trim() || raw.decision?.trim() || "unknown";
  const badgeTitle = flags.has_status
    ? `${raw.node_status ?? ""} status`
    : `${raw.notes_count} ${raw.notes_count === 1 ? "note" : "notes"}`;
  const badgeGlyph = flags.has_badge
    ? statusGlyph(flags.has_status ? raw.node_status : null, raw.notes_count)
    : "";
  const tdocText = draft ? "DRAFT" : raw.tdoc_number;
  const preview =
    `${draft ? `Draft ${raw.tdoc_number.replace(/^draft:/, "")}` : raw.tdoc_number} — ${title}` +
    ` (${state})${raw.agenda_item ? ` · ${raw.agenda_item}` : ""}`;
  const titleText =
    `${raw.tdoc_number} — ${title} (${state})${raw.agenda_item ? ` · ${raw.agenda_item}` : ""}`;

  return {
    id: node.id,
    nodeKind: node.node_kind,
    tdocNumber: raw.tdoc_number,
    title,
    x: node.x,
    y: node.y,
    width: node.width,
    height: node.height,
    depth: node.depth,
    lane: node.lane,
    band: node.band,
    classes,
    selected: Boolean(options.selected),
    draft,
    tracked: flags.is_tracked,
    provisional: flags.is_provisional,
    hidden: flags.is_hidden,
    hasStatus: flags.has_status,
    hasNotes: flags.has_notes,
    hasBadge: flags.has_badge,
    hasConflict: conflict,
    hasNotification: notification,
    badgeClass: flags.has_badge ? node.styles.badge_class : "",
    badgeTitle,
    badgeGlyph,
    stateClass: node.styles.state_class,
    stateLabel: truncateLabel(state, 22),
    tdocLabel: truncateLabel(tdocText, 20),
    titleLabel: title.slice(0, 26),
    ariaLabel: buildNodeAriaLabel(raw, conflict, notification),
    titleText,
    preview,
    href: nodeDetailHref(raw, options.basePath ?? ""),
    attachmentId: raw.artifact_id ?? null,
    selection: selectionForNode(node),
  };
}

export interface MirkoEdgeModel {
  id: string;
  key: string;
  source: string;
  target: string;
  kind: string;
  classes: string[];
  path: string;
  start: MirkoPoint;
  end: MirkoPoint;
  midpoint: MirkoPoint;
  verified: boolean;
  active: boolean;
  muted: boolean;
  inactive: boolean;
  sourceRef: string;
  label: string;
  title: string;
  state: "active" | "inactive" | "muted";
}

export function buildEdgeModel(edge: MirkoPositionedEdge): MirkoEdgeModel {
  const classes: string[] = [];
  const pushClass = (token: string): void => {
    if (token && !classes.includes(token)) classes.push(token);
  };
  for (const token of edge.style.classes) pushClass(token);
  pushClass("edge");
  pushClass(edge.kind);
  pushClass(edge.verified ? "verified" : "unverified");
  if (!edge.active || edge.muted) pushClass("muted");
  if (!edge.active) pushClass("inactive");
  const sourceRef = (edge.source_ref ?? "").trim();
  const state = edge.muted ? "muted" : edge.active ? "active" : "inactive";
  return {
    id: edge.id,
    key: edge.key,
    source: edge.source,
    target: edge.target,
    kind: edge.kind,
    classes,
    path: edgePathFromGeometry(edge.geometry),
    start: edge.geometry.start,
    end: edge.geometry.end,
    midpoint: edge.geometry.midpoint,
    verified: edge.verified,
    active: edge.active,
    muted: edge.muted,
    inactive: !edge.active,
    sourceRef,
    label: sourceRef,
    title:
      `${edge.source} → ${edge.target} (${edge.kind}, ` +
      `${edge.verified ? "verified" : "unverified"}` +
      `${!edge.active ? ", inactive" : ""}${edge.muted ? ", muted" : ""})` +
      `${sourceRef ? ` · ${sourceRef}` : ""}`,
    state,
  };
}

export interface MirkoAgendaGroupModel {
  band: number;
  agenda: string;
  topic: string | null;
  x: number;
  y: number;
  width: number;
  height: number;
  laneStart: number;
  laneEnd: number;
  laneCount: number;
  classes: string[];
  labelScale: number;
  topTransform: string;
  bottomTransform: string;
}

export function buildAgendaGroupModels(
  layout: Pick<MirkoLineageLayout, "agenda_groups">,
  zoom: number,
): MirkoAgendaGroupModel[] {
  const labelScale = agendaLabelScaleForZoom(zoom);
  return layout.agenda_groups.map((group) => ({
    band: group.band,
    agenda: group.agenda,
    topic: group.topic,
    x: group.x,
    y: group.y,
    width: group.width,
    height: group.height,
    laneStart: group.lane_start,
    laneEnd: group.lane_end,
    laneCount: group.lane_count,
    classes: ["agenda-group"],
    labelScale,
    topTransform: agendaLabelTransform(group, "top", labelScale),
    bottomTransform: agendaLabelTransform(group, "bottom", labelScale),
  }));
}

export interface MirkoBandModel {
  band: number;
  agenda: string;
  topic: string | null;
  y: number;
  height: number;
  laneStart: number;
  laneEnd: number;
  laneCount: number;
  unnamed: boolean;
  label: string;
  classes: string[];
}

export function buildAgendaBandModels(
  layout: Pick<MirkoLineageLayout, "bands">,
): MirkoBandModel[] {
  return layout.bands.map((band) => {
    const agenda = band.agenda.trim();
    const unnamed = agenda === "";
    return {
      band: band.band,
      agenda,
      topic: band.topic,
      y: band.y,
      height: band.height,
      laneStart: band.lane_start,
      laneEnd: band.lane_end,
      laneCount: band.lane_count,
      unnamed,
      label: unnamed ? "Unassigned" : agenda,
      classes: unnamed ? ["agenda-band", "unnamed"] : ["agenda-band"],
    };
  });
}

export interface MirkoMailMarkerModel {
  id: string;
  edgeKey: string;
  x: number;
  y: number;
  bulk: boolean;
  count: number;
  label: string;
  mailIds: number[];
  mails: MirkoMailSummary[];
  expandedMarker: boolean;
}

export function buildMailMarkerModels(
  layout: Pick<MirkoLineageLayout, "edges">,
  expandedEdgeKey: string | null = null,
): MirkoMailMarkerModel[] {
  const markers: MirkoMailMarkerModel[] = [];
  for (const edge of layout.edges) {
    const marker = edge.mail_marker;
    if (!marker) continue;
    const byId = new Map<number, MirkoMailSummary>();
    for (const mail of edge.emails) byId.set(mail.id, mail);
    if (expandedEdgeKey !== null && expandedEdgeKey === edge.key && marker.count > 1) {
      for (const expanded of marker.expanded) {
        const mail = byId.get(expanded.id);
        markers.push({
          id: `${edge.key}:${edge.id}:${expanded.id}`,
          edgeKey: edge.key,
          x: expanded.x,
          y: expanded.y,
          bulk: false,
          count: 1,
          label: expanded.label,
          mailIds: [expanded.id],
          mails: mail ? [mail] : [],
          expandedMarker: true,
        });
      }
      continue;
    }
    let mails: MirkoMailSummary[] = [];
    if (marker.mail_ids.length > 0) {
      mails = marker.mail_ids
        .map((id) => byId.get(id))
        .filter((mail): mail is MirkoMailSummary => mail !== undefined);
    } else {
      mails = edge.emails.slice();
    }
    markers.push({
      id: `${edge.key}:${edge.id}`,
      edgeKey: edge.key,
      x: marker.x,
      y: marker.y,
      bulk: marker.bulk,
      count: marker.count,
      label: marker.label,
      mailIds: marker.mail_ids.slice(),
      mails,
      expandedMarker: false,
    });
  }
  return markers;
}

export interface MirkoMailPreviewItem {
  id: number;
  subject: string;
  from: string;
  date: string;
}

export interface MirkoMailPreviewModel {
  count: number;
  items: MirkoMailPreviewItem[];
  more: number;
}

export function mailSubject(mail: Pick<MirkoMailSummary, "subject">): string {
  const subject = (mail.subject ?? "").trim();
  return subject || "(no subject)";
}

export function mailFrom(mail: Pick<MirkoMailSummary, "from_addr">): string {
  const from = (mail.from_addr ?? "").trim();
  return from || "unknown sender";
}

export function mailDate(mail: Pick<MirkoMailSummary, "date_utc" | "ingested_at">): string {
  return (mail.date_utc ?? mail.ingested_at ?? "").trim();
}

export function buildMailPreviewModel(
  mails: readonly MirkoMailSummary[],
  maxItems = 4,
): MirkoMailPreviewModel {
  const limit = Math.max(0, Math.floor(maxItems));
  return {
    count: mails.length,
    items: mails.slice(0, limit).map((mail) => ({
      id: mail.id,
      subject: mailSubject(mail),
      from: mailFrom(mail),
      date: mailDate(mail),
    })),
    more: Math.max(0, mails.length - limit),
  };
}

export interface MirkoViewLinkModel {
  id: string;
  label: string;
  href: string;
  active: boolean;
}

export function buildViewLinkModels(
  tabs: MirkoTabs | null,
  basePath = "",
): MirkoViewLinkModel[] {
  if (!tabs) return [];
  return tabs.views.map((view) => ({
    id: view.id,
    label: view.label,
    href: lineageViewHref(view.id, basePath),
    active: view.id === tabs.activeId,
  }));
}

export interface MirkoGraphModel {
  layout: MirkoLineageLayout;
  nodes: MirkoNodeModel[];
  edges: MirkoEdgeModel[];
  agendaGroups: MirkoAgendaGroupModel[];
  bands: MirkoBandModel[];
  mailMarkers: MirkoMailMarkerModel[];
}

export interface MirkoGraphModelOptions {
  selection?: MirkoSelection;
  zoom?: number;
  expandedEdgeKey?: string | null;
  basePath?: string;
}

export function buildGraphModel(
  layout: MirkoLineageLayout,
  options: MirkoGraphModelOptions = {},
): MirkoGraphModel {
  const selection = options.selection ?? { tdoc: "", draft: "" };
  const zoom = options.zoom ?? 1;
  const basePath = options.basePath ?? "";
  return {
    layout,
    nodes: layout.nodes.map((node) =>
      buildNodeModel(node, {
        selected: isNodeSelected(node, selection),
        basePath,
      }),
    ),
    edges: layout.edges.map(buildEdgeModel),
    agendaGroups: buildAgendaGroupModels(layout, zoom),
    bands: buildAgendaBandModels(layout),
    mailMarkers: buildMailMarkerModels(layout, options.expandedEdgeKey ?? null),
  };
}

// ---------------------------------------------------------------------------
// DOM island
// ---------------------------------------------------------------------------

const SVG_NS = "http://www.w3.org/2000/svg";

type SvgAttrs = Record<string, string | number | undefined>;

function svgElement(
  doc: Document,
  tag: string,
  attrs: SvgAttrs = {},
  text?: string,
): SVGElement {
  const element = doc.createElementNS(SVG_NS, tag) as SVGElement;
  for (const [name, value] of Object.entries(attrs)) {
    if (value !== undefined) element.setAttribute(name, String(value));
  }
  if (text !== undefined) element.textContent = text;
  return element;
}

function htmlElement(
  doc: Document,
  tag: string,
  className?: string,
  text?: string,
): HTMLElement {
  const element = doc.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

function listen(
  target: EventTarget,
  type: string,
  listener: EventListener,
  disposers: Array<() => void>,
  options?: AddEventListenerOptions | boolean,
): void {
  target.addEventListener(type, listener, options);
  disposers.push(() => target.removeEventListener(type, listener, options));
}

function closestElement(target: EventTarget | null, selector: string): Element | null {
  if (target === null || target === undefined) return null;
  const candidate = target as unknown as {
    closest?: (selectors: string) => Element | null;
  };
  if (typeof candidate.closest !== "function") return null;
  return candidate.closest(selector);
}

function eventTarget(event: Event): EventTarget | null {
  return event.target ?? null;
}

function windowOf(doc: Document): Window | null {
  return doc.defaultView ?? (typeof window !== "undefined" ? window : null);
}

function locationOf(doc: Document): Location | null {
  const win = windowOf(doc);
  if (win?.location) return win.location;
  const maybe = (doc as unknown as { location?: Location }).location;
  return maybe ?? null;
}

/** Read the current viewport size of an element, falling back to layout dims. */
function elementSize(
  element: HTMLElement,
  fallbackWidth: number,
  fallbackHeight: number,
): { width: number; height: number; left: number; top: number } {
  const rect =
    typeof element.getBoundingClientRect === "function"
      ? element.getBoundingClientRect()
      : null;
  const width =
    rect && Number.isFinite(rect.width) && rect.width > 0
      ? rect.width
      : element.clientWidth > 0
        ? element.clientWidth
        : fallbackWidth;
  const height =
    rect && Number.isFinite(rect.height) && rect.height > 0
      ? rect.height
      : element.clientHeight > 0
        ? element.clientHeight
        : fallbackHeight;
  return {
    width,
    height,
    left: rect && Number.isFinite(rect.left) ? rect.left : 0,
    top: rect && Number.isFinite(rect.top) ? rect.top : 0,
  };
}

/**
 * Thin progressive-enhancement island for the Mirko lineage SVG graph.
 *
 * Reads `#lineageGraph[data-mirko-lineage]` (`data-layout`, `data-tabs`,
 * `data-selected-tdoc`, `data-selected-draft`, optional `data-base-path`).
 * The Rust layout is the single source of positions, lanes, classes and mail
 * markers. Returns a disposer; absent hooks or invalid/missing layout are
 * no-ops and leave the server-rendered fallback table untouched.
 */
export function initMirko(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  if (!doc) return () => {};
  const host =
    doc.querySelector<HTMLElement>("#lineageGraph[data-mirko-lineage]") ??
    doc.querySelector<HTMLElement>("[data-mirko-lineage]");
  if (!host) return () => {};
  if (host.getAttribute("data-mirko-state") === "ready") return () => {};

  const layout = parseMirkoLayout(host.getAttribute("data-layout"));
  if (!layout) return () => {};

  const tabs = parseMirkoTabs(host.getAttribute("data-tabs"));
  const selection = parseSelection(
    host.getAttribute("data-selected-tdoc"),
    host.getAttribute("data-selected-draft"),
  );
  const explicitBase = host.getAttribute("data-base-path");
  const basePath =
    explicitBase !== null && explicitBase !== undefined
      ? normalizeBasePath(explicitBase)
      : basePathFromLocation(locationOf(doc)?.pathname ?? "");

  const disposers: Array<() => void> = [];
  let closed = false;
  const originalChildren: Node[] = [];
  for (let index = 0; index < host.childNodes.length; index += 1) {
    const child = host.childNodes.item(index);
    if (child) originalChildren.push(child);
  }
  const fallback =
    doc.querySelector<HTMLElement>("#lineageFallback") ??
    doc.querySelector<HTMLElement>("[data-mirko-lineage-fallback]");
  let hidFallback = false;
  let dialogCleanup: (() => void) | null = null;
  let previewHide: (() => void) | null = null;

  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    previewHide?.();
    dialogCleanup?.();
    dialogCleanup = null;
    while (disposers.length > 0) {
      const dispose = disposers.pop();
      try {
        dispose?.();
      } catch {
        // Ignore listener cleanup failures on detached nodes.
      }
    }
    const wrapper = host.querySelector(".mirko-lineage");
    if (wrapper && wrapper.parentElement === host) {
      wrapper.remove();
    }
    while (host.firstChild) host.removeChild(host.firstChild);
    for (const child of originalChildren) {
      host.appendChild(child);
    }
    if (hidFallback && fallback) {
      fallback.hidden = false;
      fallback.removeAttribute("hidden");
    }
    host.removeAttribute("data-mirko-state");
  };

  try {
    const render = createMirkoRenderer(
      doc,
      host,
      layout,
      tabs,
      selection,
      basePath,
      disposers,
    );
    previewHide = render.hidePreview;
    dialogCleanup = render.closeDialog;

    const wrapper = render.wrapper;
    // Swap only after the full detached tree has been built successfully.
    while (host.firstChild) host.removeChild(host.firstChild);
    host.appendChild(wrapper);
    host.setAttribute("data-mirko-state", "ready");
    render.refresh();
    if (fallback) {
      fallback.hidden = true;
      fallback.setAttribute("hidden", "");
      hidFallback = true;
    }

    const win = windowOf(doc);
    if (win) {
      const onResize = (): void => render.refresh();
      listen(win, "resize", onResize, disposers);
    }
    return cleanup;
  } catch {
    // Build failed before swapping: keep the SSR placeholder and table visible.
    while (disposers.length > 0) {
      const dispose = disposers.pop();
      try {
        dispose?.();
      } catch {
        // Ignore partial setup cleanup failures.
      }
    }
    return () => {};
  }
}

interface MirkoRenderer {
  wrapper: HTMLElement;
  refresh: () => void;
  hidePreview: () => void;
  closeDialog: () => void;
}

function createMirkoRenderer(
  doc: Document,
  host: HTMLElement,
  layout: MirkoLineageLayout,
  tabs: MirkoTabs | null,
  initialSelection: MirkoSelection,
  basePath: string,
  disposers: Array<() => void>,
): MirkoRenderer {
  let selection: MirkoSelection = initialSelection;
  let camera: MirkoCamera = { zoom: 1, x: 0, y: 0 };
  let expandedEdgeKey: string | null = null;
  let hoveredNodeId: string | null = null;
  let activeDialogMarker: Element | null = null;
  let activeDialogAbort: AbortController | null = null;
  let detailAbort: AbortController | null = null;
  let detailRequest = 0;
  const viewId = host.getAttribute("data-view-id") ?? "";
  const csrfToken =
    host.getAttribute("data-csrf-token") ??
    doc.querySelector<HTMLElement>(".mirko-session")?.getAttribute("data-csrf-token") ??
    "";
  let tabsState = tabs;

  const saveViewLabel = async (targetId: string, label: string): Promise<void> => {
    if (!tabsState) return;
    const trimmed = label.trim().slice(0, 80);
    if (!trimmed) return;
    const views = tabsState.views.map((view) => ({
      id: view.id,
      label: view.id === targetId ? trimmed : view.label,
      filters: view.filters,
    }));
    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (!fetchImpl) throw new Error("fetch unavailable");
    const url = `${basePath}/api/v1/lineage-views?_csrf=${encodeURIComponent(csrfToken)}`;
    const response = await fetchImpl(url, {
      method: "PUT",
      headers: {
        "Content-Type": "application/json",
        Accept: "application/json",
        "X-CSRF-Token": csrfToken,
      },
      body: JSON.stringify({
        views,
        active_id: tabsState.activeId || targetId,
      }),
    });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const updated = tabsState.views.find((view) => view.id === targetId);
    if (updated) updated.label = trimmed;
  };

  const beginViewRename = (
    wrapper: HTMLElement,
    anchor: HTMLElement,
    viewIdToRename: string,
    currentLabel: string,
    editButton: HTMLElement | null,
  ): void => {
    if (wrapper.querySelector(".mirko-view-rename")) return;
    const input = htmlElement(doc, "input", "mirko-view-rename") as HTMLInputElement;
    input.type = "text";
    input.value = currentLabel;
    input.maxLength = 80;
    input.setAttribute("aria-label", `Rename ${currentLabel}`);
    anchor.hidden = true;
    if (editButton) editButton.hidden = true;
    wrapper.insertBefore(input, anchor);
    input.focus();
    input.select();
    let finished = false;
    const cleanup = (): void => {
      input.remove();
      anchor.hidden = false;
      if (editButton) editButton.hidden = false;
    };
    const finish = (save: boolean): void => {
      if (finished) return;
      finished = true;
      const nextLabel = input.value.trim();
      if (!save || !nextLabel || nextLabel === currentLabel) {
        cleanup();
        return;
      }
      void saveViewLabel(viewIdToRename, nextLabel)
        .then(() => {
          anchor.textContent = nextLabel;
          if (editButton) {
            editButton.setAttribute("aria-label", `Rename ${nextLabel}`);
            editButton.setAttribute("title", `Rename ${nextLabel}`);
          }
          cleanup();
        })
        .catch(() => {
          cleanup();
          if (typeof win?.alert === "function") {
            win.alert(`Could not rename lineage view ${currentLabel}.`);
          }
        });
    };
    input.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        finish(true);
      } else if (event.key === "Escape") {
        event.preventDefault();
        finish(false);
      }
    });
    input.addEventListener("blur", () => finish(true));
  };

  const wrapper = htmlElement(doc, "div", "mirko-lineage");
  const toolbar = htmlElement(doc, "div", "mirko-toolbar");
  const counts = htmlElement(
    doc,
    "span",
    "mirko-count",
    `${layout.nodes.length} node(s) · ${layout.edges.length} edge(s)`,
  );
  toolbar.appendChild(counts);

  const tabLinks = buildViewLinkModels(tabsState, basePath);
  if (tabLinks.length > 0) {
    const nav = htmlElement(doc, "nav", "mirko-view-tabs");
    nav.setAttribute("aria-label", "Lineage views");
    for (const link of tabLinks) {
      const tabWrapper = htmlElement(doc, "span", "mirko-view-tab");
      const anchor = htmlElement(doc, "a", undefined, link.label);
      anchor.setAttribute("href", link.href);
      anchor.setAttribute("data-view-id", link.id);
      if (link.active) anchor.setAttribute("aria-current", "page");
      let editButton: HTMLElement | null = null;
      if (link.active) {
        editButton = htmlElement(doc, "button", "mirko-view-edit", "✎");
        editButton.setAttribute("type", "button");
        editButton.setAttribute("aria-label", `Rename ${link.label}`);
        editButton.setAttribute("title", `Rename ${link.label}`);
        editButton.addEventListener("click", (event) => {
          event.preventDefault();
          event.stopPropagation();
          const currentLabel = anchor.textContent?.trim() || link.label;
          beginViewRename(tabWrapper, anchor, link.id, currentLabel, editButton);
        });
      }
      tabWrapper.append(anchor);
      if (editButton) tabWrapper.append(editButton);
      nav.appendChild(tabWrapper);
    }
    toolbar.appendChild(nav);
  }
  const newViewTemplate = doc.querySelector<HTMLTemplateElement>("#mirkoNewViewTemplate");
  const newViewControls = newViewTemplate?.content.querySelector(".mirko-new-view");
  if (newViewControls) {
    toolbar.appendChild(newViewControls.cloneNode(true));
  }

  const zoomControls = htmlElement(doc, "span", "mirko-zoom-controls");
  const zoomOut = htmlElement(doc, "button", "btn btn-secondary btn-sm", "−");
  zoomOut.setAttribute("type", "button");
  zoomOut.setAttribute("aria-label", "Zoom out");
  const zoomLevel = htmlElement(doc, "span", "mirko-zoom-level", "100%");
  zoomLevel.setAttribute("aria-live", "polite");
  const zoomIn = htmlElement(doc, "button", "btn btn-secondary btn-sm", "+");
  zoomIn.setAttribute("type", "button");
  zoomIn.setAttribute("aria-label", "Zoom in");
  const zoomReset = htmlElement(doc, "button", "btn btn-secondary btn-sm", "Reset");
  zoomReset.setAttribute("type", "button");
  zoomReset.setAttribute("aria-label", "Reset zoom");
  zoomControls.append(zoomOut, zoomLevel, zoomIn, zoomReset);
  toolbar.appendChild(zoomControls);

  const hoverStatus = htmlElement(doc, "span", "mirko-hover-status");
  hoverStatus.setAttribute("role", "status");
  hoverStatus.setAttribute("aria-live", "polite");
  toolbar.appendChild(hoverStatus);
  wrapper.appendChild(toolbar);

  const viewport = htmlElement(doc, "div", "mirko-viewport");
  viewport.setAttribute("data-mirko-viewport", "");
  const svg = svgElement(doc, "svg", {
    class: "mirko-svg",
    role: "img",
    "aria-label": `TDoc lineage graph: ${layout.nodes.length} node(s), ${layout.edges.length} edge(s)`,
    viewBox: viewBoxAttribute(
      cameraViewBox(camera, layout.width, layout.height, layout.width, layout.height),
    ),
    preserveAspectRatio: "xMinYMin meet",
  });
  viewport.appendChild(svg);
  wrapper.appendChild(viewport);

  const previewCard = htmlElement(doc, "div", "mirko-mail-preview");
  previewCard.setAttribute("role", "tooltip");
  previewCard.setAttribute("data-mirko-mail-preview", "");
  previewCard.hidden = true;
  wrapper.appendChild(previewCard);

  // -- SVG static layers ---------------------------------------------------
  const defs = svgElement(doc, "defs");
  const arrowMarker = svgElement(doc, "marker", {
    id: "mirko-edge-arrow",
    viewBox: "0 0 10 10",
    refX: "9",
    refY: "5",
    markerWidth: "6",
    markerHeight: "6",
    orient: "auto-start-reverse",
  });
  arrowMarker.appendChild(
    svgElement(doc, "path", {
      d: "M 0 0 L 10 5 L 0 10 z",
      class: "mirko-edge-arrow",
    }),
  );
  defs.appendChild(arrowMarker);
  svg.appendChild(defs);

  const graphModel = buildGraphModel(layout, {
    selection,
    zoom: camera.zoom,
    expandedEdgeKey,
    basePath,
  });

  // Layout bands stay in the model for vertical structure/lane ownership, but
  // are not drawn: their backgrounds overlap the agenda-group boxes.

  const groupsLayer = svgElement(doc, "g", {
    class: "agenda-groups",
    "aria-hidden": "true",
  });
  for (const group of graphModel.agendaGroups) {
    const groupElement = svgElement(doc, "g", {
      class: group.classes.join(" "),
      "data-agenda": group.agenda,
      "data-band": String(group.band),
    });
    groupElement.appendChild(
      svgElement(doc, "rect", {
        x: formatSvgNumber(group.x),
        y: formatSvgNumber(group.y),
        width: formatSvgNumber(group.width),
        height: formatSvgNumber(group.height),
        rx: "10",
        "vector-effect": "non-scaling-stroke",
      }),
    );
    for (const placement of ["top", "bottom"] as const) {
      const labelGroup = svgElement(doc, "g", {
        "data-mirko-agenda-label": placement,
        "data-agenda-x": formatSvgNumber(group.x),
        "data-agenda-y": formatSvgNumber(group.y),
        "data-agenda-height": formatSvgNumber(group.height),
        transform:
          placement === "top" ? group.topTransform : group.bottomTransform,
      });
      const label = svgElement(doc, "text", {
        class: "agenda-group-label",
        x: "2",
        y: placement === "top" ? "-6" : "14",
      });
      label.textContent = group.agenda;
      if (group.topic) {
        label.appendChild(
          svgElement(doc, "tspan", {
            class: "agenda-group-topic",
            dx: "8",
          }, group.topic),
        );
      }
      labelGroup.appendChild(label);
      groupElement.appendChild(labelGroup);
    }
    groupsLayer.appendChild(groupElement);
  }
  svg.appendChild(groupsLayer);

  const edgesLayer = svgElement(doc, "g", {
    class: "edges",
    "aria-hidden": "true",
  });
  for (const edge of graphModel.edges) {
    const edgeGroup = svgElement(doc, "g", {
      class: "edge-group",
      "data-mirko-edge": edge.id,
    });
    edgeGroup.appendChild(svgElement(doc, "title", {}, edge.title));
    edgeGroup.appendChild(
      svgElement(doc, "path", {
        class: edge.classes.join(" "),
        d: edge.path,
        "data-edge-id": edge.id,
        "data-source": edge.source,
        "data-target": edge.target,
        "data-kind": edge.kind,
        "data-edge-state": edge.state,
        "marker-end": "url(#mirko-edge-arrow)",
      }),
    );
    // Edges intentionally have no inline text labels: old Mirko shows the
    // edge semantics through the path style, the hover title and mail markers.
    // Drawing source_ref at the midpoint overlaps nodes/other edges on dense
    // graphs (and is already available in the edge table fallback).
    edgesLayer.appendChild(edgeGroup);
  }
  svg.appendChild(edgesLayer);

  const mailLayer = svgElement(doc, "g", {
    class: "edge-mails",
    "data-mirko-mail-layer": "",
  });
  svg.appendChild(mailLayer);

  const nodesLayer = svgElement(doc, "g", { class: "nodes" });
  const nodeById = new Map<string, MirkoNodeModel>();
  const nodesByIdRaw = new Map<string, MirkoPositionedNode>();
  for (const rawNode of layout.nodes) nodesByIdRaw.set(rawNode.id, rawNode);
  for (const node of graphModel.nodes) {
    nodeById.set(node.id, node);
    const nodeElement = svgElement(doc, "g", {
      class: node.classes.join(" "),
      role: "button",
      tabindex: "0",
      "aria-label": node.ariaLabel,
      "aria-current": node.selected ? "true" : undefined,
      transform: `translate(${formatSvgNumber(node.x)}, ${formatSvgNumber(node.y)})`,
      "data-mirko-node": node.id,
      "data-node-kind": node.nodeKind,
      "data-node-href": node.href,
    });
    nodeElement.appendChild(
      svgElement(doc, "rect", {
        width: formatSvgNumber(node.width),
        height: formatSvgNumber(node.height),
        rx: "9",
      }),
    );
    if (!node.draft) {
      nodeElement.appendChild(
        svgElement(doc, "circle", {
          cx: "18",
          cy: "18",
          r: "7",
          class: "state-bubble",
        }),
      );
    }
    nodeElement.appendChild(svgElement(doc, "title", {}, node.titleText));
    nodeElement.appendChild(
      svgElement(doc, "text", {
        x: node.draft ? "12" : "32",
        y: "22",
        class: "node-id",
      }, node.tdocLabel),
    );
    if (node.tracked && !node.draft) {
      nodeElement.appendChild(
        svgElement(doc, "text", {
          x: formatSvgNumber(node.hasBadge ? node.width - 40 : node.width - 16),
          y: "23",
          class: "node-star",
        }, "★"),
      );
    }
    if (node.hasBadge) {
      const badge = svgElement(doc, "g", {
        class: `node-note-badge node-badge-icon ${node.badgeClass}`.trim(),
        "data-badge": node.hasStatus ? "status" : "notes",
      });
      badge.appendChild(svgElement(doc, "title", {}, node.badgeTitle));
      badge.appendChild(
        svgElement(doc, "circle", {
          cx: formatSvgNumber(node.width - 17),
          cy: "17",
          r: "8",
          class: "node-badge-bg",
        }),
      );
      badge.appendChild(
        svgElement(doc, "text", {
          x: formatSvgNumber(node.width - 17),
          y: "21",
          "text-anchor": "middle",
          class: "node-badge-glyph",
        }, node.badgeGlyph),
      );
      nodeElement.appendChild(badge);
    }
    if (node.hasConflict) {
      nodeElement.appendChild(
        svgElement(doc, "text", {
          x: formatSvgNumber(node.width - 40),
          y: "23",
          class: "node-marker node-marker-conflict",
          "aria-hidden": "true",
        }, "!"),
      );
    }
    if (node.hasNotification) {
      nodeElement.appendChild(
        svgElement(doc, "circle", {
          cx: formatSvgNumber(node.width - 13),
          cy: "48",
          r: "4",
          class: "node-marker node-marker-notification",
          "aria-hidden": "true",
        }),
      );
    }
    nodeElement.appendChild(
      svgElement(doc, "text", {
        x: "14",
        y: "45",
        class: "node-title",
      }, node.titleLabel),
    );
    nodeElement.appendChild(
      svgElement(doc, "text", {
        x: formatSvgNumber(node.width - 12),
        y: "58",
        class: "node-state",
        "text-anchor": "end",
      }, node.stateLabel),
    );
    nodesLayer.appendChild(nodeElement);
  }
  if (graphModel.nodes.length === 0) {
    nodesLayer.appendChild(
      svgElement(
        doc,
        "text",
        { class: "mirko-empty", x: "16", y: "32" },
        "No nodes match the current filters.",
      ),
    );
  }
  svg.appendChild(nodesLayer);

  // -- Mail marker layer ---------------------------------------------------
  let mailMarkersById = new Map<string, MirkoMailMarkerModel>();

  const renderMailMarkers = (): void => {
    while (mailLayer.firstChild) mailLayer.removeChild(mailLayer.firstChild);
    const markers = buildMailMarkerModels(layout, expandedEdgeKey);
    mailMarkersById = new Map();
    for (const marker of markers) {
      mailMarkersById.set(marker.id, marker);
      const markerElement = svgElement(doc, "g", {
        class: `edge-mail${marker.bulk ? " bulk" : ""}`,
        role: "button",
        tabindex: "0",
        "aria-label": marker.label,
        transform: `translate(${formatSvgNumber(marker.x)}, ${formatSvgNumber(marker.y)})`,
        "data-mirko-mail": marker.id,
        "data-mail-edge-key": marker.edgeKey,
      });
      markerElement.appendChild(svgElement(doc, "title", {}, marker.label));
      markerElement.appendChild(
        svgElement(doc, "circle", { class: "edge-mail-bg", r: "12" }),
      );
      const icon = svgElement(doc, "g", {
        class: "edge-mail-icon",
        "aria-hidden": "true",
      });
      icon.appendChild(
        svgElement(doc, "rect", {
          x: "-8",
          y: "-6",
          width: "16",
          height: "12",
          rx: "1.5",
          fill: "none",
          stroke: "currentColor",
          "stroke-width": "1.4",
        }),
      );
      icon.appendChild(
        svgElement(doc, "path", {
          d: "M -8 -5 L 0 1 L 8 -5",
          fill: "none",
          stroke: "currentColor",
          "stroke-width": "1.4",
          "stroke-linecap": "round",
          "stroke-linejoin": "round",
        }),
      );
      markerElement.appendChild(icon);
      if (marker.bulk) {
        const count = svgElement(doc, "g", {
          class: "edge-mail-count",
          transform: "translate(11, -11)",
          "aria-hidden": "true",
        });
        count.appendChild(svgElement(doc, "circle", { r: "7" }));
        count.appendChild(
          svgElement(doc, "text", {
            x: "0",
            y: "3",
            "text-anchor": "middle",
          }, String(marker.count)),
        );
        markerElement.appendChild(count);
      }
      mailLayer.appendChild(markerElement);
    }
  };
  renderMailMarkers();

  // -- Camera / viewport refresh -------------------------------------------
  const win = windowOf(doc);
  const nowMs = (): number =>
    typeof win?.performance?.now === "function" ? win.performance.now() : Date.now();
  const requestFrame = (callback: (time: number) => void): number => {
    if (typeof win?.requestAnimationFrame === "function") {
      return win.requestAnimationFrame(callback);
    }
    return setTimeout(() => callback(nowMs()), 16) as unknown as number;
  };
  const cancelFrame = (handle: number): void => {
    if (typeof win?.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(handle);
    } else {
      clearTimeout(handle as unknown as ReturnType<typeof setTimeout>);
    }
  };

  let refreshFrame: number | null = null;
  let stopped = false;

  const refresh = (): void => {
    const size = elementSize(viewport, layout.width, layout.height);
    const viewBox = cameraViewBox(camera, layout.width, layout.height, size.width, size.height);
    svg.setAttribute("viewBox", viewBoxAttribute(viewBox));
    zoomLevel.textContent = `${Math.round(camera.zoom * 100)}%`;
    const labelScale = agendaLabelScaleForZoom(camera.zoom);
    const labels = svg.querySelectorAll("[data-mirko-agenda-label]");
    for (let index = 0; index < labels.length; index += 1) {
      const label = labels.item(index) as Element;
      const placement = label.getAttribute("data-mirko-agenda-label");
      const x = Number(label.getAttribute("data-agenda-x") ?? "0");
      const y = Number(label.getAttribute("data-agenda-y") ?? "0");
      const height = Number(label.getAttribute("data-agenda-height") ?? "0");
      label.setAttribute(
        "transform",
        agendaLabelTransform(
          { x, y, height },
          placement === "bottom" ? "bottom" : "top",
          labelScale,
        ),
      );
    }
  };

  // Coalesce pointer/wheel updates into one SVG viewBox write per frame. This
  // keeps zoom and panning responsive on large graphs (matching old Mirko's
  // scroll-based feel) instead of mutating the DOM on every raw event.
  const scheduleRefresh = (): void => {
    if (stopped || refreshFrame !== null) return;
    refreshFrame = requestFrame(() => {
      refreshFrame = null;
      if (!stopped) refresh();
    });
  };
  disposers.push(() => {
    stopped = true;
    if (refreshFrame !== null) {
      cancelFrame(refreshFrame);
      refreshFrame = null;
    }
  });
  interface ResizeObserverLike {
    observe(target: Element): void;
    disconnect(): void;
  }
  type ResizeObserverLikeCtor = new (callback: () => void) => ResizeObserverLike;
  const winApis = win as unknown as {
    ResizeObserver?: ResizeObserverLikeCtor;
  } | null;
  const globalApi = globalThis as unknown as {
    ResizeObserver?: ResizeObserverLikeCtor;
  };
  const ResizeObserverCtor =
    typeof winApis?.ResizeObserver === "function"
      ? winApis.ResizeObserver
      : typeof globalApi.ResizeObserver === "function"
        ? globalApi.ResizeObserver
        : null;
  if (ResizeObserverCtor) {
    const observer = new ResizeObserverCtor(() => scheduleRefresh());
    observer.observe(viewport);
    disposers.push(() => observer.disconnect());
  }

  // -- Mail preview / dialog -----------------------------------------------
  const hidePreview = (): void => {
    previewCard.hidden = true;
    previewCard.setAttribute("hidden", "");
    while (previewCard.firstChild) previewCard.removeChild(previewCard.firstChild);
  };

  const showPreview = (marker: MirkoMailMarkerModel, markerElement: Element): void => {
    while (previewCard.firstChild) previewCard.removeChild(previewCard.firstChild);
    const preview = buildMailPreviewModel(marker.mails, 4);
    if (preview.count === 0) {
      hidePreview();
      return;
    }
    if (preview.count > 1) {
      previewCard.appendChild(
        htmlElement(doc, "div", "mirko-mail-preview-count", `${preview.count} mails`),
      );
    }
    for (const item of preview.items) {
      const row = htmlElement(doc, "div", "mirko-mail-preview-item");
      row.appendChild(htmlElement(doc, "strong", undefined, item.subject));
      row.appendChild(htmlElement(doc, "span", undefined, item.from));
      previewCard.appendChild(row);
    }
    if (preview.more > 0) {
      previewCard.appendChild(
        htmlElement(doc, "div", "mirko-mail-preview-more", `+${preview.more} more`),
      );
    }
    previewCard.hidden = false;
    previewCard.removeAttribute("hidden");
    const rect =
      typeof markerElement.getBoundingClientRect === "function"
        ? markerElement.getBoundingClientRect()
        : null;
    const win = windowOf(doc);
    const innerWidth = win?.innerWidth ?? 1280;
    const centerX = rect ? rect.left + rect.width / 2 : 170;
    const top = rect ? rect.bottom + 8 : 160;
    previewCard.style.left = `${Math.round(Math.max(170, Math.min(centerX, innerWidth - 170)))}px`;
    previewCard.style.top = `${Math.round(Math.max(8, top))}px`;
  };

  const closeDialog = (): void => {
    activeDialogAbort?.abort();
    activeDialogAbort = null;
    const existing = wrapper.querySelector("[data-mirko-mail-dialog]");
    if (existing) existing.remove();
    const focusBack = activeDialogMarker;
    activeDialogMarker = null;
    if (focusBack && typeof (focusBack as HTMLElement).focus === "function") {
      if (wrapper.contains(focusBack)) (focusBack as HTMLElement).focus();
    }
  };

  const openMailDialog = (mail: MirkoMailSummary, markerElement: Element): void => {
    closeDialog();
    const backdrop = htmlElement(doc, "div", "mirko-mail-backdrop");
    backdrop.setAttribute("data-mirko-mail-dialog", "");
    const dialog = htmlElement(doc, "section", "mirko-mail-dialog");
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-modal", "true");
    dialog.setAttribute("aria-label", `Mail: ${mailSubject(mail)}`);

    const header = htmlElement(doc, "header", "mirko-mail-dialog-header");
    const titleWrap = htmlElement(doc, "div");
    titleWrap.appendChild(htmlElement(doc, "h2", undefined, mailSubject(mail)));
    titleWrap.appendChild(
      htmlElement(
        doc,
        "p",
        undefined,
        `${mailFrom(mail)}${mail.date_utc ? ` · ${mail.date_utc}` : ""}`,
      ),
    );
    const closeButton = htmlElement(doc, "button", "btn btn-secondary btn-sm", "Close");
    closeButton.setAttribute("type", "button");
    header.append(titleWrap, closeButton);
    dialog.appendChild(header);

    const actions = htmlElement(doc, "p", "mirko-mail-dialog-links");
    const openLink = htmlElement(doc, "a", undefined, "Open in mail viewer");
    openLink.setAttribute("href", mailDetailHref(mail.id, basePath));
    actions.appendChild(openLink);
    dialog.appendChild(actions);

    const bodyContainer = htmlElement(
      doc,
      "div",
      "mirko-mail-dialog-body",
    );
    const loading = htmlElement(doc, "p", "muted", "Loading mail body…");
    bodyContainer.appendChild(loading);
    dialog.appendChild(bodyContainer);
    backdrop.appendChild(dialog);

    const onBackdropDown = (event: Event): void => {
      if (event.target === backdrop) closeDialog();
    };
    backdrop.addEventListener("mousedown", onBackdropDown);
    closeButton.addEventListener("click", () => closeDialog());
    backdrop.addEventListener("keydown", (event) => {
      if ((event as KeyboardEvent).key === "Escape") {
        event.preventDefault();
        closeDialog();
      }
    });

    activeDialogMarker = markerElement;
    wrapper.appendChild(backdrop);
    closeButton.focus?.();

    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (fetchImpl) {
      const abort = typeof AbortController !== "undefined" ? new AbortController() : null;
      activeDialogAbort = abort;
      void fetchImpl(mailApiUrl(mail.id, basePath), {
        headers: { Accept: "application/json" },
        signal: abort?.signal,
      })
        .then(async (response) => {
          if (!response.ok) throw new Error(`HTTP ${response.status}`);
          const data: unknown = await response.json();
          if (activeDialogAbort !== abort) return;
          const body =
            isRecord(data) && typeof data.body === "string" ? data.body : "";
          loading.remove();
          const pre = htmlElement(
            doc,
            "pre",
            "mirko-mail-body",
            body.trim() ? body : "No plain-text body available.",
          );
          bodyContainer.appendChild(pre);
        })
        .catch(() => {
          if (activeDialogAbort !== abort) return;
          loading.textContent = "Could not load mail body. Use the mail viewer link above.";
        });
    } else {
      loading.textContent = "Mail body unavailable in this view. Use the mail viewer link above.";
    }
  };

  // -- Events --------------------------------------------------------------
  const setNodeSelectionVisual = (nodeElement: Element | null): void => {
    const previous = svg.querySelectorAll(".node.selected");
    for (let index = 0; index < previous.length; index += 1) {
      const element = previous.item(index);
      if (element !== nodeElement) {
        element.classList.remove("selected");
        element.removeAttribute("aria-current");
      }
    }
    if (nodeElement && (nodeElement as SVGElement).classList) {
      nodeElement.classList.add("selected");
      nodeElement.setAttribute("aria-current", "true");
    }
  };

  const bindDetailConfirmForms = (panel: Element): void => {
    const forms = panel.querySelectorAll("form[data-confirm]");
    for (let index = 0; index < forms.length; index += 1) {
      const form = forms.item(index) as HTMLFormElement;
      if (form.dataset.mirkoConfirmBound === "1") continue;
      form.dataset.mirkoConfirmBound = "1";
      form.addEventListener("submit", (event) => {
        const raw = (form.getAttribute("data-confirm") ?? "").trim();
        const message =
          raw === "" || raw === "true"
            ? "Are you sure you want to continue?"
            : raw;
        const confirmFn = win?.confirm;
        if (typeof confirmFn === "function" && !confirmFn.call(win, message)) {
          event.preventDefault();
          event.stopPropagation();
        }
      });
    }
  };

  const removeDetailPanel = (): void => {
    const workspace = doc.querySelector<HTMLElement>(".mirko-workspace");
    if (!workspace) return;
    const existing = workspace.querySelector<HTMLElement>(".detail-panel");
    if (existing) existing.remove();
    workspace.classList.remove("has-detail");
    scheduleRefresh();
  };

  const navigateTo = (href: string): void => {
    const location = locationOf(doc);
    if (!location) return;
    if (typeof location.assign === "function") location.assign(href);
    else location.href = href;
  };

  const loadDetailPanel = (
    nextSelection: MirkoSelection,
    href: string,
    options: { pushHistory: boolean },
  ): void => {
    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (!fetchImpl) {
      navigateTo(href);
      return;
    }
    detailAbort?.abort();
    const abort =
      typeof AbortController !== "undefined" ? new AbortController() : null;
    detailAbort = abort;
    const requestId = ++detailRequest;
    const url = detailFragmentUrl(nextSelection, viewId, basePath);
    void fetchImpl(url, {
      headers: { Accept: "text/html" },
      signal: abort?.signal,
    })
      .then(async (response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        const html = await response.text();
        if (requestId !== detailRequest) return;
        const holder = doc.createElement("template");
        holder.innerHTML = html;
        const panel = holder.content.querySelector<HTMLElement>(".detail-panel");
        const workspace = doc.querySelector<HTMLElement>(".mirko-workspace");
        if (!panel) throw new Error("detail fragment missing panel");
        if (!workspace) throw new Error("workspace missing");
        bindDetailConfirmForms(panel);
        const existing = workspace.querySelector<HTMLElement>(".detail-panel");
        if (existing) {
          existing.replaceWith(panel);
        } else {
          workspace.appendChild(panel);
          workspace.classList.add("has-detail");
        }
        // Adding/removing the detail column changes the viewport width. Refresh
        // the viewBox after layout so the apparent zoom stays unchanged.
        scheduleRefresh();
        requestFrame(() => refresh());
        const location = locationOf(doc);
        if (options.pushHistory && location) {
          const history = win?.history;
          if (history && typeof history.pushState === "function") {
            try {
              history.pushState({ mirkoDetail: true }, "", href);
            } catch {
              // History can reject cross-origin or sandboxed URLs; keep page state.
            }
          } else if (typeof location.assign === "function") {
            location.assign(href);
          }
        }
      })
      .catch(() => {
        if (requestId !== detailRequest) return;
        navigateTo(href);
      });
  };

  const activateNode = (nodeElement: Element): void => {
    const id = nodeElement.getAttribute("data-mirko-node");
    if (!id) return;
    const model = nodeById.get(id);
    if (!model) return;
    selection = model.selection;
    host.setAttribute("data-selected-tdoc", selection.tdoc);
    host.setAttribute("data-selected-draft", selection.draft);
    setNodeSelectionVisual(nodeElement);
    loadDetailPanel(selection, model.href, { pushHistory: true });
  };

  const onPopState = (): void => {
    const location = locationOf(doc);
    if (!location) return;
    const rawSearch = location.search.startsWith("?")
      ? location.search.slice(1)
      : location.search;
    const params = new Map<string, string>();
    for (const pair of rawSearch.split("&")) {
      if (!pair) continue;
      const parts = pair.split("=");
      const key = parts[0] ?? "";
      const value = parts[1] ?? "";
      try {
        params.set(decodeURIComponent(key), decodeURIComponent(value.replace(/\+/g, " ")));
      } catch {
        // Ignore malformed query pairs.
      }
    }
    const tab = params.get("tab") ?? "";
    if (tab !== "" && tab !== "lineage") {
      win?.location?.reload();
      return;
    }
    const nextSelection = parseSelection(params.get("tdoc") ?? "", params.get("draft") ?? "");
    selection = nextSelection;
    host.setAttribute("data-selected-tdoc", selection.tdoc);
    host.setAttribute("data-selected-draft", selection.draft);
    if (!selection.tdoc && !selection.draft) {
      detailRequest += 1;
      detailAbort?.abort();
      detailAbort = null;
      removeDetailPanel();
      setNodeSelectionVisual(null);
      return;
    }
    let matchedElement: Element | null = null;
    for (const node of Array.from(svg.querySelectorAll("[data-mirko-node]"))) {
      const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
      if (
        model &&
        model.selection.tdoc === selection.tdoc &&
        model.selection.draft === selection.draft
      ) {
        matchedElement = node;
        break;
      }
    }
    setNodeSelectionVisual(matchedElement);
    const href = `${location.pathname}${location.search}`;
    loadDetailPanel(selection, href, { pushHistory: false });
  };
  if (win) {
    listen(win, "popstate", onPopState, disposers);
  }
  disposers.push(() => {
    detailRequest += 1;
    detailAbort?.abort();
    detailAbort = null;
  });

  const activateMail = (markerElement: Element): void => {
    const id = markerElement.getAttribute("data-mirko-mail") ?? "";
    const marker = mailMarkersById.get(id);
    if (!marker) return;
    hidePreview();
    if (marker.bulk) {
      expandedEdgeKey = expandedEdgeKey === marker.edgeKey ? null : marker.edgeKey;
      renderMailMarkers();
      return;
    }
    const mail = marker.mails[0];
    if (mail) openMailDialog(mail, markerElement);
  };

  const onClick = (event: Event): void => {
    const target = eventTarget(event);
    const marker = closestElement(target, "[data-mirko-mail]");
    if (marker && svg.contains(marker)) {
      event.preventDefault();
      event.stopPropagation();
      activateMail(marker);
      return;
    }
    const node = closestElement(target, "[data-mirko-node]");
    if (node && svg.contains(node)) {
      event.preventDefault();
      activateNode(node);
    }
  };
  listen(wrapper, "click", onClick, disposers);

  const onKeyDown = (event: Event): void => {
    const keyEvent = event as KeyboardEvent;
    if (keyEvent.key === "Escape") {
      if (wrapper.querySelector("[data-mirko-mail-dialog]")) {
        keyEvent.preventDefault();
        closeDialog();
        return;
      }
      hidePreview();
      return;
    }
    if (keyEvent.key !== "Enter" && keyEvent.key !== " ") return;
    const target = eventTarget(event);
    const marker = closestElement(target, "[data-mirko-mail]");
    if (marker && svg.contains(marker)) {
      keyEvent.preventDefault();
      keyEvent.stopPropagation();
      activateMail(marker);
      return;
    }
    const node = closestElement(target, "[data-mirko-node]");
    if (node && svg.contains(node)) {
      keyEvent.preventDefault();
      activateNode(node);
    }
  };
  listen(wrapper, "keydown", onKeyDown, disposers);

  const markerFromTarget = (target: EventTarget | null): Element | null => {
    const marker = closestElement(target, "[data-mirko-mail]");
    return marker && svg.contains(marker) ? marker : null;
  };

  const onPointerOver = (event: Event): void => {
    const marker = markerFromTarget(eventTarget(event));
    if (marker) {
      const model = mailMarkersById.get(marker.getAttribute("data-mirko-mail") ?? "");
      if (model) showPreview(model, marker);
      return;
    }
    const node = closestElement(eventTarget(event), "[data-mirko-node]");
    if (node && svg.contains(node)) {
      const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
      if (model) {
        hoveredNodeId = updateHoveredNode(hoveredNodeId, model.id);
        hoverStatus.textContent = model.preview;
      }
    }
  };
  const onPointerOut = (event: Event): void => {
    const related = (event as MouseEvent).relatedTarget ?? null;
    const marker = markerFromTarget(eventTarget(event));
    if (marker) {
      if (!related || !marker.contains(related as Node)) hidePreview();
      return;
    }
    const node = closestElement(eventTarget(event), "[data-mirko-node]");
    if (node) {
      if (related && node.contains(related as Node)) return;
      hoveredNodeId = updateHoveredNode(hoveredNodeId, null);
      hoverStatus.textContent = "";
    }
  };
  const onFocusIn = (event: Event): void => {
    const marker = markerFromTarget(eventTarget(event));
    if (marker) {
      const model = mailMarkersById.get(marker.getAttribute("data-mirko-mail") ?? "");
      if (model) showPreview(model, marker);
      return;
    }
    const node = closestElement(eventTarget(event), "[data-mirko-node]");
    if (node && svg.contains(node)) {
      const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
      if (model) {
        hoveredNodeId = updateHoveredNode(hoveredNodeId, model.id);
        hoverStatus.textContent = model.preview;
      }
    }
  };
  const onFocusOut = (event: Event): void => {
    const related = (event as FocusEvent).relatedTarget ?? null;
    const marker = markerFromTarget(eventTarget(event));
    if (marker) {
      if (!related || !marker.contains(related as Node)) hidePreview();
      return;
    }
    const node = closestElement(eventTarget(event), "[data-mirko-node]");
    if (node) {
      if (related && node.contains(related as Node)) return;
      hoveredNodeId = updateHoveredNode(hoveredNodeId, null);
      hoverStatus.textContent = "";
    }
  };
  listen(wrapper, "pointerover", onPointerOver, disposers);
  listen(wrapper, "pointerout", onPointerOut, disposers);
  listen(wrapper, "focusin", onFocusIn, disposers);
  listen(wrapper, "focusout", onFocusOut, disposers);

  // -- Zoom / pan ----------------------------------------------------------
  const runZoomStep = (direction: number): void => {
    stopFling();
    const size = elementSize(viewport, layout.width, layout.height);
    camera = zoomCameraByStep(
      camera,
      direction,
      layout.width,
      layout.height,
      size.width,
      size.height,
    );
    refresh();
  };
  listen(zoomOut, "click", () => runZoomStep(-1), disposers);
  listen(zoomIn, "click", () => runZoomStep(1), disposers);
  listen(
    zoomReset,
    "click",
    () => {
      stopFling();
      camera = { zoom: 1, x: 0, y: 0 };
      refresh();
    },
    disposers,
  );

  const onWheel = (event: Event): void => {
    const wheel = event as WheelEvent;
    const size = elementSize(viewport, layout.width, layout.height);
    if (wheel.ctrlKey || wheel.metaKey) {
      // Ctrl/Cmd+wheel zooms around the pointer.
      wheel.preventDefault();
      stopFling();
      camera = zoomCameraByWheel(
        camera,
        wheel.deltaY,
        wheel.deltaMode ?? 0,
        wheel.clientX - size.left,
        wheel.clientY - size.top,
        layout.width,
        layout.height,
        size.width,
        size.height,
      );
      scheduleRefresh();
      return;
    }
    // Plain wheel scrolls the graph (vertical, horizontal or Shift+wheel).
    wheel.preventDefault();
    stopFling();
    const unit =
      wheel.deltaMode === 1
        ? 16
        : wheel.deltaMode === 2
          ? size.height
          : 1;
    let dx = (wheel.deltaX ?? 0) * unit;
    let dy = (wheel.deltaY ?? 0) * unit;
    if (wheel.shiftKey && dx === 0) {
      dx = dy;
      dy = 0;
    }
    if (dx === 0 && dy === 0) return;
    camera = panCameraByPixels(
      camera,
      -dx,
      -dy,
      layout.width,
      layout.height,
      size.width,
      size.height,
    );
    scheduleRefresh();
  };
  listen(viewport, "wheel", onWheel, disposers, { passive: false });

  interface DragSample {
    time: number;
    x: number;
    y: number;
  }
  interface DragState {
    pointerId: number;
    startX: number;
    startY: number;
    camera: MirkoCamera;
    moved: boolean;
    samples: DragSample[];
  }
  let drag: DragState | null = null;
  interface FlingState {
    frame: number;
    vx: number;
    vy: number;
    last: number;
  }
  let fling: FlingState | null = null;

  const stopFling = (): void => {
    if (fling) {
      cancelFrame(fling.frame);
      fling = null;
    }
  };
  disposers.push(stopFling);

  const startFling = (samples: DragSample[]): void => {
    const now = nowMs();
    const recent = samples.filter((sample) => now - sample.time <= 120);
    if (recent.length < 2) return;
    const first = recent[0];
    const last = recent[recent.length - 1];
    if (!first || !last) return;
    const elapsed = last.time - first.time;
    if (elapsed <= 0) return;
    // Track screen-pixel velocity in the same direction as the drag. Passing
    // it to panCameraByPixels() keeps the camera moving the same way instead
    // of reversing at release.
    const vx = ((last.x - first.x) / elapsed) * 0.9;
    const vy = ((last.y - first.y) / elapsed) * 0.9;
    if (Math.hypot(vx, vy) < 0.15) return;
    const state: FlingState = { frame: 0, vx, vy, last: now };
    fling = state;
    const step = (time: number): void => {
      if (fling !== state || stopped) return;
      const dt = Math.min(Math.max(time - state.last, 0), 50);
      state.last = time;
      const size = elementSize(viewport, layout.width, layout.height);
      const previous = camera;
      camera = panCameraByPixels(
        camera,
        state.vx * dt,
        state.vy * dt,
        layout.width,
        layout.height,
        size.width,
        size.height,
      );
      if (previous.x === camera.x && previous.y === camera.y) {
        stopFling();
        refresh();
        return;
      }
      refresh();
      const decay = Math.pow(0.94, dt / 16.67);
      state.vx *= decay;
      state.vy *= decay;
      if (Math.hypot(state.vx, state.vy) < 0.02) {
        fling = null;
        return;
      }
      state.frame = requestFrame(step);
    };
    state.frame = requestFrame(step);
  };

  const onPointerDown = (event: Event): void => {
    const pointer = event as PointerEvent;
    if (pointer.button !== undefined && pointer.button !== 0) return;
    const target = eventTarget(event);
    if (closestElement(target, "[data-mirko-node], [data-mirko-mail], button, a")) {
      return;
    }
    stopFling();
    drag = {
      pointerId: pointer.pointerId,
      startX: pointer.clientX,
      startY: pointer.clientY,
      camera,
      moved: false,
      samples: [{ time: nowMs(), x: pointer.clientX, y: pointer.clientY }],
    };
    if (typeof viewport.setPointerCapture === "function") {
      try {
        viewport.setPointerCapture(pointer.pointerId);
      } catch {
        // Pointer capture can throw for synthetic events; panning still works.
      }
    }
  };
  const onPointerMove = (event: Event): void => {
    if (!drag) return;
    const pointer = event as PointerEvent;
    if (pointer.pointerId !== drag.pointerId) return;
    const dx = pointer.clientX - drag.startX;
    const dy = pointer.clientY - drag.startY;
    if (!drag.moved && Math.hypot(dx, dy) <= 3) return;
    drag.moved = true;
    viewport.classList.add("panning");
    const size = elementSize(viewport, layout.width, layout.height);
    camera = panCameraByPixels(
      drag.camera,
      dx,
      dy,
      layout.width,
      layout.height,
      size.width,
      size.height,
    );
    const now = nowMs();
    drag.samples.push({ time: now, x: pointer.clientX, y: pointer.clientY });
    drag.samples = drag.samples.filter((sample) => now - sample.time <= 120);
    scheduleRefresh();
  };
  const endPan = (event: Event): void => {
    if (!drag) return;
    const pointer = event as PointerEvent;
    if (pointer.pointerId !== drag.pointerId) return;
    const moved = drag.moved;
    const samples = drag.samples;
    drag = null;
    viewport.classList.remove("panning");
    if (typeof viewport.releasePointerCapture === "function") {
      try {
        viewport.releasePointerCapture(pointer.pointerId);
      } catch {
        // Ignore release failures after pointer cancellation.
      }
    }
    if (moved) {
      startFling(samples);
      // A drag that started on background should not select text or follow links.
      event.preventDefault();
    }
  };
  listen(viewport, "pointerdown", onPointerDown, disposers);
  listen(viewport, "pointermove", onPointerMove, disposers);
  listen(viewport, "pointerup", endPan, disposers);
  listen(viewport, "pointercancel", endPan, disposers);

  return {
    wrapper,
    refresh,
    hidePreview,
    closeDialog,
  };
}

/**
 * Progressive enhancement for compact lineage filter dropdowns
 * (`details[data-filter-menu]`): searchable option lists and selected counts.
 * Without JavaScript the native `<details>` menus and form still work.
 */
export function initMirkoFilterMenus(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  if (!doc) return () => {};
  const menus = Array.from(doc.querySelectorAll<HTMLElement>("[data-filter-menu]"));
  if (menus.length === 0) return () => {};

  const cleanups: Array<() => void> = [];
  const listenMenu = (
    target: EventTarget,
    type: string,
    listener: EventListener,
  ): void => {
    target.addEventListener(type, listener);
    cleanups.push(() => target.removeEventListener(type, listener));
  };

  const updateCount = (menu: HTMLElement): void => {
    const label = menu.getAttribute("data-filter-label") ?? "";
    const summary = menu.querySelector<HTMLElement>("[data-filter-summary]");
    const countBadge = menu.querySelector<HTMLElement>("[data-filter-count]");
    const checked = menu.querySelectorAll<HTMLInputElement>(
      'input[type="checkbox"]:checked',
    ).length;
    if (summary && label) {
      summary.textContent = checked > 0 ? `${label} (${checked})` : label;
    }
    if (countBadge) {
      countBadge.textContent = checked > 0 ? String(checked) : "";
      countBadge.hidden = checked === 0;
    }
  };

  for (const menu of menus) {
    updateCount(menu);
    const search = menu.querySelector<HTMLInputElement>("[data-filter-search]");
    if (search) {
      listenMenu(search, "input", () => {
        const query = search.value.trim().toLowerCase();
        const options = menu.querySelectorAll<HTMLElement>("[data-filter-option]");
        let visible = 0;
        for (let index = 0; index < options.length; index += 1) {
          const option = options.item(index);
          if (!option) continue;
          const text = (option.getAttribute("data-filter-text") ?? option.textContent ?? "")
            .toLowerCase();
          const show = query === "" || text.includes(query);
          option.hidden = !show;
          if (show) visible += 1;
        }
        const empty = menu.querySelector<HTMLElement>("[data-filter-empty]");
        if (empty) empty.hidden = visible > 0 || options.length === 0;
      });
      listenMenu(search, "keydown", (event) => {
        if ((event as KeyboardEvent).key === "Enter") {
          event.preventDefault();
        }
      });
    }
    listenMenu(menu, "change", () => updateCount(menu));
    listenMenu(menu, "toggle", () => {
      if ((menu as HTMLDetailsElement).open !== true) return;
      for (const other of menus) {
        if (other !== menu && (other as HTMLDetailsElement).open) {
          (other as HTMLDetailsElement).open = false;
        }
      }
    });
  }

  const onPointerDown = (event: Event): void => {
    const target = event.target as Element | null;
    if (target?.closest?.("[data-filter-menu]")) return;
    for (const menu of menus) {
      if ((menu as HTMLDetailsElement).open) {
        (menu as HTMLDetailsElement).open = false;
      }
    }
  };
  listenMenu(doc, "pointerdown", onPointerDown);

  return () => {
    while (cleanups.length > 0) {
      const cleanup = cleanups.pop();
      try {
        cleanup?.();
      } catch {
        // Ignore detached-node cleanup failures.
      }
    }
  };
}

function readBrowserStorage(win: Window | null, key: string): string | null {
  try {
    return win?.localStorage?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

function writeBrowserStorage(win: Window | null, key: string, value: string): void {
  try {
    win?.localStorage?.setItem(key, value);
  } catch {
    // Storage can be unavailable in private/sandboxed contexts.
  }
}

/**
 * Clear the Log tab badge once the user visits the Log tab. The last viewed
 * action count is remembered per meeting in localStorage so the badge only
 * reappears when new log actions are written.
 */
export function initMirkoTabBadges(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  if (!doc) return () => {};
  const logLink = doc.querySelector<HTMLElement>('[data-tab="log"]');
  if (!logLink) return () => {};
  const win = windowOf(doc);
  const session = doc.querySelector<HTMLElement>(".mirko-session");
  const meetingKey =
    session?.getAttribute("data-meeting-id") ||
    locationOf(doc)?.pathname ||
    "session";
  const key = `mirko.log.seen.${meetingKey}`;
  const count = Number.parseInt(logLink.getAttribute("data-count") ?? "", 10);
  if (!Number.isFinite(count)) return () => {};
  const badge = logLink.querySelector<HTMLElement>('[data-tab-count="log"]');
  if (logLink.getAttribute("aria-current") === "page") {
    writeBrowserStorage(win, key, String(count));
    if (badge) badge.remove();
    return () => {};
  }
  const seen = Number.parseInt(readBrowserStorage(win, key) ?? "", 10);
  if (badge && Number.isFinite(seen) && seen >= count) {
    badge.remove();
  }
  return () => {};
}

/**
 * Browser desktop notifications: settings toggle + test button on the settings
 * tab, plus background polling of unseen notifications on every page. The
 * preference lives in localStorage and requires browser Notification
 * permission; server-side notification records are still generated as before.
 */
export function initMirkoNotifications(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  if (!doc) return () => {};
  const win = windowOf(doc);
  if (!win) return () => {};
  const session = doc.querySelector<HTMLElement>(".mirko-session");
  const settings = doc.querySelector<HTMLElement>("[data-mirko-notifications-settings]");
  const toggle = settings?.querySelector<HTMLInputElement>("[data-mirko-notifications-toggle]") ?? null;
  const testButton =
    settings?.querySelector<HTMLButtonElement>("[data-mirko-notifications-test]") ?? null;
  const status =
    settings?.querySelector<HTMLElement>("[data-mirko-notifications-status]") ?? null;
  interface BrowserNotificationLike {
    onclick: (() => void) | null;
    close(): void;
  }
  type BrowserNotificationCtor = {
    new (
      title: string,
      options?: { body?: string; tag?: string },
    ): BrowserNotificationLike;
    permission: "default" | "granted" | "denied";
    requestPermission(): Promise<"default" | "granted" | "denied">;
  };
  const winNotificationApi = win as unknown as {
    Notification?: BrowserNotificationCtor;
  };
  const globalNotificationApi = globalThis as unknown as {
    Notification?: BrowserNotificationCtor;
  };
  const NotificationCtor =
    typeof winNotificationApi.Notification === "function"
      ? winNotificationApi.Notification
      : typeof globalNotificationApi.Notification === "function"
        ? globalNotificationApi.Notification
        : null;
  const supported = NotificationCtor !== null;
  const enabledKey = "mirko.notifications.enabled";
  const meetingKey =
    session?.getAttribute("data-meeting-id") ||
    locationOf(doc)?.pathname ||
    "session";
  const announcedKey = `mirko.notifications.seen.${meetingKey}`;
  const meetingTitle = session?.getAttribute("data-meeting-title") || "Mirko";
  const basePath =
    normalizeBasePath(session?.getAttribute("data-base-path") ?? "") ||
    basePathFromLocation(locationOf(doc)?.pathname ?? "");

  const isEnabled = (): boolean => readBrowserStorage(win, enabledKey) === "1";
  const setEnabled = (value: boolean): void =>
    writeBrowserStorage(win, enabledKey, value ? "1" : "0");
  const permission = ():
    | "default"
    | "granted"
    | "denied"
    | "unsupported" =>
    supported && NotificationCtor ? NotificationCtor.permission : "unsupported";

  const updateSettingsUi = (message?: string): void => {
    const perm = permission();
    if (toggle) {
      toggle.disabled = !supported;
      toggle.checked = supported && isEnabled() && perm === "granted";
    }
    if (!status) return;
    if (message) {
      status.textContent = message;
      return;
    }
    if (!supported) {
      status.textContent =
        "Desktop notifications are not supported in this browser (a secure context is required).";
    } else if (perm === "denied") {
      status.textContent = "Desktop notifications are blocked by browser settings for this site.";
    } else if (perm === "default") {
      status.textContent =
        "Browser notification permission has not been requested yet. Enable notifications or send a test.";
    } else if (isEnabled()) {
      status.textContent = "Desktop notifications are enabled for this browser.";
    } else {
      status.textContent = "Browser permission is granted, but desktop notifications are turned off.";
    }
  };

  const readAnnounced = (): Set<string> => {
    const raw = readBrowserStorage(win, announcedKey);
    if (!raw) return new Set();
    try {
      const parsed: unknown = JSON.parse(raw);
      if (!Array.isArray(parsed)) return new Set();
      return new Set(parsed.filter((item): item is string => typeof item === "string"));
    } catch {
      return new Set();
    }
  };

  const writeAnnounced = (refs: Set<string>): void => {
    writeBrowserStorage(win, announcedKey, JSON.stringify([...refs].slice(-200)));
  };

  let stopped = false;
  let pollAbort: AbortController | null = null;
  let pollInterval: number | null = null;

  const pollNotifications = async (): Promise<void> => {
    if (stopped || !supported || !NotificationCtor) return;
    if (!isEnabled() || NotificationCtor.permission !== "granted") return;
    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (!fetchImpl) return;
    pollAbort?.abort();
    const abort =
      typeof AbortController !== "undefined" ? new AbortController() : null;
    pollAbort = abort;
    try {
      const response = await fetchImpl(
        `${basePath}/api/v1/notifications?only_unseen=true&limit=50`,
        {
          headers: { Accept: "application/json" },
          signal: abort?.signal,
        },
      );
      if (!response.ok || stopped) return;
      const data: unknown = await response.json();
      if (!Array.isArray(data) || stopped) return;
      const hadBaseline = readBrowserStorage(win, announcedKey) !== null;
      const announced = readAnnounced();
      let changed = !hadBaseline;
      for (const item of data) {
        if (!isRecord(item)) continue;
        const ref =
          typeof item.ref === "string"
            ? item.ref
            : typeof item.reference === "string"
              ? item.reference
              : "";
        if (!ref || announced.has(ref)) continue;
        announced.add(ref);
        changed = true;
        if (!hadBaseline || item.seen === true) continue;
        const title =
          typeof item.title === "string" && item.title.trim()
            ? item.title.trim()
            : "Mirko notification";
        const detail =
          typeof item.detail === "string"
            ? item.detail
            : Array.isArray(item.tdocs)
              ? item.tdocs.filter((tdoc): tdoc is string => typeof tdoc === "string").join(", ")
              : "";
        try {
          doc.dispatchEvent(
            new CustomEvent("mirko:notification", {
              detail: { ref, kind: item.kind },
              bubbles: true,
            }),
          );
        } catch {
          // Ignore custom event failures on minimal test documents.
        }
        try {
          const notification = new NotificationCtor(title, {
            body: detail,
            tag: `mirko-${ref}`,
          });
          const mailMatch = /^mail-(\d+)$/.exec(ref);
          const targetHref =
            mailMatch && mailMatch[1] ? mailDetailHref(Number(mailMatch[1]), basePath) : "";
          notification.onclick = () => {
            win.focus();
            if (targetHref) {
              const location = locationOf(doc);
              if (location) {
                if (typeof location.assign === "function") location.assign(targetHref);
                else location.href = targetHref;
              }
            }
            notification.close();
          };
        } catch {
          // Ignore notification construction errors (permissions/platform quirks).
        }
      }
      if (changed) writeAnnounced(announced);
    } catch {
      // Ignore background poll network failures.
    }
  };

  const requestPermission = async (): Promise<
    "default" | "granted" | "denied" | "unsupported"
  > => {
    if (!supported || !NotificationCtor) return "unsupported";
    if (NotificationCtor.permission !== "default") {
      return NotificationCtor.permission;
    }
    try {
      return await NotificationCtor.requestPermission();
    } catch {
      return NotificationCtor.permission;
    }
  };

  const cleanups: Array<() => void> = [];
  if (toggle) {
    const listener = (): void => {
      if (!toggle.checked) {
        setEnabled(false);
        updateSettingsUi();
        return;
      }
      void requestPermission().then((result) => {
        if (result === "granted") {
          setEnabled(true);
          updateSettingsUi();
          void pollNotifications();
        } else {
          setEnabled(false);
          updateSettingsUi();
        }
      });
    };
    toggle.addEventListener("change", listener);
    cleanups.push(() => toggle.removeEventListener("change", listener));
  }
  if (testButton) {
    const listener = (): void => {
      void requestPermission().then((result) => {
        if (result !== "granted" || !NotificationCtor) {
          updateSettingsUi();
          return;
        }
        try {
          new NotificationCtor("Mirko test notification", {
            body: `Desktop notifications are working for ${meetingTitle}.`,
            tag: "mirko-test",
          });
          updateSettingsUi("Test notification sent.");
        } catch {
          updateSettingsUi("Could not create a desktop notification.");
        }
      });
    };
    testButton.addEventListener("click", listener);
    cleanups.push(() => testButton.removeEventListener("click", listener));
  }
  if (settings) updateSettingsUi();

  if (supported && typeof win.setInterval === "function") {
    pollInterval = win.setInterval(() => void pollNotifications(), 30_000);
    void pollNotifications();
  }

  return () => {
    stopped = true;
    if (pollInterval !== null && typeof win.clearInterval === "function") {
      win.clearInterval(pollInterval);
    }
    pollAbort?.abort();
    pollAbort = null;
    while (cleanups.length > 0) cleanups.pop()?.();
  };
}

/**
 * Intercept lineage view-tab clicks and swap only the lineage card fragment
 * (filters + graph) instead of reloading the whole page. Also handles browser
 * back/forward between views.
 */
export function initMirkoViewSwitcher(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
  remount: () => void = () => {},
): () => void {
  if (!doc) return () => {};
  const win = windowOf(doc);
  let requestSeq = 0;
  let abortController: AbortController | null = null;

  const navigateTo = (href: string): void => {
    const location = locationOf(doc);
    if (!location) return;
    if (typeof location.assign === "function") location.assign(href);
    else location.href = href;
  };

  const basePathFor = (): string => {
    const session = doc.querySelector<HTMLElement>(".mirko-session");
    return (
      normalizeBasePath(session?.getAttribute("data-base-path") ?? "") ||
      basePathFromLocation(locationOf(doc)?.pathname ?? "")
    );
  };

  const loadView = (
    viewId: string,
    href: string,
    selection: MirkoSelection,
    pushHistory: boolean,
  ): void => {
    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (!fetchImpl) {
      navigateTo(href);
      return;
    }
    abortController?.abort();
    const abort =
      typeof AbortController !== "undefined" ? new AbortController() : null;
    abortController = abort;
    const requestId = ++requestSeq;
    let url = `${basePathFor()}/ui/lineage?view=${encodeURIComponent(viewId)}`;
    if (selection.tdoc) {
      url += `&tdoc=${encodeURIComponent(selection.tdoc)}`;
    } else if (selection.draft) {
      url += `&draft=${encodeURIComponent(selection.draft)}`;
    }
    void fetchImpl(url, {
      headers: { Accept: "text/html" },
      signal: abort?.signal,
    })
      .then(async (response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        const html = await response.text();
        if (requestId !== requestSeq) return;
        const holder = doc.createElement("template");
        holder.innerHTML = html;
        const fresh = holder.content.querySelector<HTMLElement>(".mirko-lineage-card");
        const current = doc.querySelector<HTMLElement>(".mirko-lineage-card");
        if (!fresh || !current) throw new Error("lineage fragment missing card");
        current.replaceWith(fresh);
        remount();
        if (pushHistory) {
          const history = win?.history;
          if (history && typeof history.pushState === "function") {
            try {
              history.pushState({ mirkoView: viewId }, "", href);
            } catch {
              // Keep the updated view even if history rejects the URL.
            }
          }
        }
      })
      .catch(() => {
        if (requestId !== requestSeq) return;
        navigateTo(href);
      });
  };

  const parseLocation = (): { view: string; selection: MirkoSelection; href: string } => {
    const location = locationOf(doc);
    const search = location?.search ?? "";
    const raw = search.startsWith("?") ? search.slice(1) : search;
    const params = new Map<string, string>();
    for (const pair of raw.split("&")) {
      if (!pair) continue;
      const parts = pair.split("=");
      const key = parts[0] ?? "";
      const value = parts[1] ?? "";
      try {
        params.set(decodeURIComponent(key), decodeURIComponent(value.replace(/\+/g, " ")));
      } catch {
        // Ignore malformed query pairs.
      }
    }
    return {
      view: params.get("view") ?? "",
      selection: parseSelection(params.get("tdoc") ?? "", params.get("draft") ?? ""),
      href: `${location?.pathname ?? "/"}${search}`,
    };
  };

  const onClick = (event: Event): void => {
    const link = closestElement(
      eventTarget(event),
      ".mirko-view-tabs a[data-view-id]",
    );
    if (!link) return;
    event.preventDefault();
    if (link.getAttribute("aria-current") === "page") return;
    const viewId = link.getAttribute("data-view-id") ?? "";
    if (!viewId) return;
    const host = doc.querySelector<HTMLElement>("#lineageGraph[data-mirko-lineage]");
    const selection = parseSelection(
      host?.getAttribute("data-selected-tdoc") ?? "",
      host?.getAttribute("data-selected-draft") ?? "",
    );
    let href = link.getAttribute("href") ?? "";
    if (selection.tdoc) {
      href += `${href.includes("?") ? "&" : "?"}tdoc=${encodeURIComponent(selection.tdoc)}`;
    } else if (selection.draft) {
      href += `${href.includes("?") ? "&" : "?"}draft=${encodeURIComponent(selection.draft)}`;
    }
    loadView(viewId, href, selection, true);
  };

  const onPopState = (): void => {
    const current = doc
      .querySelector<HTMLElement>("#lineageGraph[data-mirko-lineage]")
      ?.getAttribute("data-view-id") ?? "";
    const parsed = parseLocation();
    if (!parsed.view || parsed.view === current) return;
    loadView(parsed.view, parsed.href, parsed.selection, false);
  };

  doc.addEventListener("click", onClick);
  if (win) win.addEventListener("popstate", onPopState);
  return () => {
    doc.removeEventListener("click", onClick);
    if (win) win.removeEventListener("popstate", onPopState);
    abortController?.abort();
    abortController = null;
  };
}

/**
 * Owns the Mirko lineage island and its filter/view helpers so a partial view
 * switch can dispose and remount the graph without touching the rest of the
 * page.
 */
export function initMirkoWorkspace(
  doc: Document | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  if (!doc) return () => {};
  const win = windowOf(doc);
  let stopGraph: () => void = () => {};
  let stopFilters: () => void = () => {};
  const mount = (): void => {
    stopGraph();
    stopFilters();
    stopGraph = initMirko(doc);
    stopFilters = initMirkoFilterMenus(doc);
  };
  mount();
  const stopSwitcher = initMirkoViewSwitcher(doc, mount);

  let stopped = false;
  let refreshing = false;
  const refreshLineage = async (): Promise<void> => {
    if (stopped || refreshing) return;
    if (doc.hidden) return;
    if (doc.querySelector("[data-mirko-mail-dialog]")) return;
    const fetchImpl =
      typeof globalThis.fetch === "function" ? globalThis.fetch : null;
    if (!fetchImpl) return;
    const currentCard = doc.querySelector<HTMLElement>(".mirko-lineage-card");
    const host = doc.querySelector<HTMLElement>("#lineageGraph[data-mirko-lineage]");
    if (!currentCard || !host) return;
    if (host.getAttribute("data-mirko-state") !== "ready") return;
    const viewId = host.getAttribute("data-view-id") ?? "";
    const tdoc = host.getAttribute("data-selected-tdoc") ?? "";
    const draft = host.getAttribute("data-selected-draft") ?? "";
    let prefix = normalizeBasePath(
      doc.querySelector<HTMLElement>(".mirko-session")?.getAttribute("data-base-path") ?? "",
    );
    if (!prefix) {
      prefix = basePathFromLocation(locationOf(doc)?.pathname ?? "");
    }
    let url = `${prefix}/ui/lineage?view=${encodeURIComponent(viewId)}`;
    if (tdoc) url += `&tdoc=${encodeURIComponent(tdoc)}`;
    else if (draft) url += `&draft=${encodeURIComponent(draft)}`;

    refreshing = true;
    try {
      const response = await fetchImpl(url, { headers: { Accept: "text/html" } });
      if (!response.ok || stopped) return;
      const html = await response.text();
      if (stopped) return;
      // Skip if the card was replaced by a view switch while fetching.
      if (
        doc.querySelector<HTMLElement>(".mirko-lineage-card") !== currentCard ||
        doc.querySelector<HTMLElement>("#lineageGraph[data-mirko-lineage]") !== host
      ) {
        return;
      }
      if (doc.querySelector("[data-mirko-mail-dialog]")) return;
      const holder = doc.createElement("template");
      holder.innerHTML = html;
      const fresh = holder.content.querySelector<HTMLElement>(".mirko-lineage-card");
      if (!fresh) return;
      const freshHost = fresh.querySelector<HTMLElement>(
        "#lineageGraph[data-mirko-lineage]",
      );
      const sameLayout =
        freshHost?.getAttribute("data-layout") === host.getAttribute("data-layout");
      const sameTabs =
        freshHost?.getAttribute("data-tabs") === host.getAttribute("data-tabs");
      if (sameLayout && sameTabs) return;
      currentCard.replaceWith(fresh);
      mount();
    } catch {
      // Ignore transient background refresh failures; the next tick retries.
    } finally {
      refreshing = false;
    }
  };

  const onNotification = (): void => {
    void refreshLineage();
  };
  doc.addEventListener("mirko:notification", onNotification);
  const onVisibility = (): void => {
    if (!doc.hidden) void refreshLineage();
  };
  doc.addEventListener("visibilitychange", onVisibility);
  const refreshInterval =
    win && typeof win.setInterval === "function"
      ? win.setInterval(() => void refreshLineage(), 15_000)
      : null;

  return () => {
    stopped = true;
    if (refreshInterval !== null && win && typeof win.clearInterval === "function") {
      win.clearInterval(refreshInterval);
    }
    doc.removeEventListener("mirko:notification", onNotification);
    doc.removeEventListener("visibilitychange", onVisibility);
    stopSwitcher();
    stopGraph();
    stopFilters();
  };
}
