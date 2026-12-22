# Glue web assets

Shared UI shell for the Askama pages served by `glue-web` (Hub) and the role
crates. No SPA framework, no external CDN, no runtime Node dependency: the
built files in `web/dist/` are committed and embedded into the Rust binaries.

## Build and check

```sh
cd web
npm ci
npm run typecheck   # tsc --noEmit
npm test            # compiles tests to .test-build/ and runs node --test
npm run build       # writes web/dist/app.js and web/dist/app.css
```

`npm run build` is deterministic. `web/dist/app.js` is an esbuild IIFE
(`target: es2020`, unminified, no sourcemap) exposing the helpers on
`window.Glue`; `web/dist/app.css` is the shared dark-theme stylesheet. Commit
both files whenever `src/` changes. `web/node_modules/` and `web/.test-build/`
are ignored.

## Embedding in Rust

Include the built files directly, for example:

```rust
const APP_CSS: &str = include_str!("../../web/dist/app.css");
const APP_JS: &str = include_str!("../../web/dist/app.js");
```

Serve them as same-origin static assets (`/static/app.css`, `/static/app.js`)
with `Content-Type: text/css; charset=utf-8` and
`text/javascript; charset=utf-8`. Reference them from the shared shell with
cache-busting query strings if desired (for example using the crate version).
The shell needs:

```html
<link rel="stylesheet" href="/static/app.css">
<script src="/static/app.js" defer></script>
```

## Page markup contract

All behavior is progressive enhancement; pages render complete HTML, forms and
data server-side without JavaScript. Use these hooks in Askama templates:

- **Skip link and shell**: `.skip-link` (`href="#main"`), `.topbar`, `.topbar nav`
  with `aria-current="page"` on the active link, `<main id="main" class="container">`.
- **Timestamps**: `<time data-timestamp="2026-12-21T12:34:56Z">2026-12-21 12:34</time>`.
  Script rewrites text to deterministic local 24-hour `YYYY-MM-DD HH:MM`.
- **Confirm forms**: `<form method="post" data-confirm="Delete this item?">`.
  Empty/`"true"` shows a generic prompt; `"false"` disables confirmation.
- **Live polling**: container with `data-live-poll` and `data-live-url="/api/..."`
  (or put the URL directly in `data-live-poll`), optional `data-live-interval-ms`
  (default 5000, minimum 250). Descendant elements with `data-live-target`
  receive values; `data-live-key="status.count"` selects a dot path from the JSON
  payload and `data-live-attr="data-value"` mirrors the text into an attribute.
  Missing/null keys keep the server-rendered fallback. `data-live-state` is set
  to `ok` or `error` on the container. Polling pauses while the tab is hidden,
  aborts in-flight fetches, and refreshes when visible again.
- **SSE**: container with `data-sse-url="/session/<slug>/events"` and optional
  `data-sse-events="update,log"` (comma-separated named events; `message` is
  always listened to). Updates descendant `[data-live-target]` elements from
  parsed JSON payloads and dispatches a bubbling `glue:sse-message` CustomEvent
  (`detail: { event, data, raw }`). Only same-origin, relative paths without
  credential-like query parameters (`token`, `key`, `api_key`, `secret`,
  `password`, `sig`, `session`, ...) are accepted; the server must authenticate
  via cookies, never URLs. State attribute `data-sse-state` is `open` or
  `reconnecting`; reconnects use capped exponential backoff.
- **SA3 builder and downloads** (progressive enhancement only):
  - `[data-sa3-filter-form]` containing `[data-sa3-builder]` condition rows
    (`[data-sa3-condition]`, fields `field_N`/`value_N`/`negate_N`/`op_N`) gets
    add/remove row controls (1–8 rows), a live `[data-sa3-generated-filter]`
    preview of the legacy filter text, and an optional `[data-sa3-sync-advanced]`
    checkbox to mirror the preview into the advanced `textarea[name="filter"]`
    only when checked. The preview mirrors `glue-sa3`/Rust rendering; server
    validation and mode precedence (`auto`/`structured`/`advanced`) are
    unchanged.
  - `[data-sa3-download-form]` gets select-all (`[data-sa3-select-all="tdoc"]`)
    synchronization, indeterminate state, and an aria-live
    `[data-sa3-download-count]` summary for enabled `[data-sa3-tdoc]` rows.
    Disabled rows are ignored.

## Mirko lineage SVG island

Mirko session pages render their layout geometry in Rust
(`glue_meetings::lineage::layout::LineageLayout`) and expose it through
server-rendered hooks; `web/src/mirko.ts` is the thin SVG/browser-interaction
island. It never filters, chains drafts or lays out lanes in TypeScript.

- `#lineageGraph[data-mirko-lineage]` carries `data-layout` (complete
  `LineageLayout` JSON), `data-tabs` (`{views, active_id}` JSON),
  `data-selected-tdoc`, `data-selected-draft` and (reserved for view switching)
  `data-layout-api` / `data-tabs-api`. A session can also supply
  `data-base-path` when mounted under a gateway prefix; without it the base
  path is derived from a trailing-slash `location.pathname` (`/slug/` → `/slug`).
- On successful render the island replaces the placeholder inside
  `#lineageGraph` with a toolbar (view links from `data-tabs`, zoom controls and
  a hover/focus status line), a viewBox-panned/zoomed SVG (agenda group boxes
  and band labels, edges from Rust `EdgeGeometry` segments with arrow markers
  and optional source-ref labels, mail envelopes with bulk count and expanded
  markers, nodes with state bubble/classes/labels/badges/markers) and hides
  `#lineageFallback[data-mirko-lineage-fallback]`. If layout JSON is missing or
  malformed, or rendering throws, nothing is swapped or hidden and the no-JS
  node/edge table fallback stays visible.
- Nodes are focusable (`role="button"`, `tabindex="0"`, `aria-label`, `<title>`).
  Click or Enter/Space navigates to the SSR detail URL
  (`/?tab=lineage&tdoc=...` or `?draft=...`); the selected node carries
  `selected`/`aria-current="true"`. Hover/focus updates the toolbar preview.
- Drag pans the viewBox camera; Ctrl/Meta+wheel zooms at the pointer; the
  toolbar has −/+ / Reset buttons. Zoom is clamped to 0.2–1.8 and pan to the
  layout bounds. Agenda labels rescale with `min(1/zoom, 2.2)`.
- Mail envelopes: hover/focus shows a tooltip preview (up to 4 subjects/senders);
  a bulk envelope toggles stacked individual markers; a single mail opens an
  accessible dialog with summary, an "Open in mail viewer" link to
  `/?tab=mail&mail=<id>`, and an optional same-origin
  `GET <base>/api/v1/mail/<id>` body fetch (Escape/backdrop/Close dismiss).
- Existing SSR lineage view links stay normal navigation; the island renders
  matching view links from `data-tabs` and does not intercept them.
- SVG/HTML content is created with `createElementNS`/`createElement` and
  `textContent`/attributes only (no `innerHTML`, no inline event handlers).
  `initMirko(doc?)` returns a disposer that removes listeners and restores the
  original host contents/fallback; `main.ts` wires it into `boot()`.

Browser smoke (manual; no browser automation in this workspace): open a
session lineage tab with JS enabled and confirm graph renders, node click opens
detail, drag/zoom work, mail tooltip/expand/dialog open, and disabling JS keeps
the fallback table and links usable.

## Exported helpers (`web/src/helpers.ts`, `web/src/sa3.ts`, `web/src/mirko.ts`, also on `window.Glue`)

- `formatLocalTimestamp(value, { timeZone? })` / `parseTimestampMs(value)`
- `formatRelativeAge(value, nowMs?)`
- `readJsonPath(data, path)` / `updateTargets(root, data)`
- `createPoller(options)` / `initLivePolling(doc?)`
- `isSafeSseUrl(url)` / `parseSsePayload(raw)` / `createSseClient(options)` / `initSse(doc?, factory?)`
- `confirmMessage(form)` / `initConfirmForms(doc?, confirmFn?)`
- `parseSa3FilterKeywords(raw)` / `shellQuoteSa3(token)` / `quoteSa3Keyword(value)`
- `renderSa3ConditionToken(condition)` / `renderSa3Condition(condition)` /
  `renderSa3BooleanFilter(conditions, operators?)` /
  `usesSa3BooleanPath(text)` / `buildSa3StructuredFilter(rows)`
- `summarizeTdocSelection(items)` / `applyTdocSelectAll(items, checked)` /
  `initSa3(doc?)`
- `parseMirkoLayout(raw)` / `parseMirkoTabs(raw)` / `clampZoom` /
  `clampCamera` / `cameraViewBox` / `viewBoxAttribute` / `panCameraByPixels` /
  `zoomCameraAt` / `zoomCameraByStep` / `zoomCameraByWheel` /
  `agendaLabelScaleForZoom` / `agendaLabelTransform`
- `edgePathFromGeometry(geometry)` / `buildNodeModel(node, options?)` /
  `buildEdgeModel(edge)` / `buildAgendaGroupModels(layout, zoom)` /
  `buildAgendaBandModels(layout)` / `buildMailMarkerModels(layout, expanded?)` /
  `buildMailPreviewModel(mails, maxItems?)` / `buildGraphModel(layout, options?)`
- `parseSelection(tdoc, draft)` / `isNodeSelected(node, selection)` /
  `selectionForNode(node)` / `updateHoveredNode(current, next)` /
  `isNodeHovered(id, hovered)` / `normalizeBasePath` /
  `basePathFromLocation` / `nodeDetailHref(node, basePath?)` /
  `mailDetailHref(id, basePath?)` / `mailApiUrl(id, basePath?)` /
  `lineageViewHref(id, basePath?)` / `buildViewLinkModels(tabs, basePath?)` /
  `initMirko(doc?)`
