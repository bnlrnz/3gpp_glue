# Roadmap

Delivery is phased with parity gates. Each role is a deployable replacement for
one old service; the Hub and new Mirko collaboration features come together at
the end. Old repositories stay available for rollback and are archived only
after cutover. No dates are promised here.

Engineering rules for every phase:

- A change is complete only when its callers, fixtures, config and tests are
  updated. No feature flags that silently shadow old behavior.
- Goldens come from the old tools once, with fixtures reviewed to contain no
  private/login-gated data; steady-state CI needs no Python, network or
  LibreOffice.
- Every PARITY.md row links to an automated test or recorded manual check.
- Performance targets are measured and reported, not enforced as brittle hard
  limits; investigate regressions with the dataset size recorded.

## Phase 0 — Foundation and Hub shell

Build the workspace, `glue` multi-role executable, single config schema,
role-specific generated configs, NixOS module skeleton, state directories,
SQLite/migration helper, operation/task runner with cross-process locks,
per-role event log, Hub cursor aggregation, public/internal Unix listener
split, operator auth/CSRF, shared Askama shell, static asset pipeline and
offline test harness.

Deliverable: roles start and report health; a dummy operation triggered via
Hub internal API appears in the aggregated feed; offline integration tests
cover auth, task failure/rerun, event pull and socket separation.

Exit gate: `cargo fmt`, clippy, tests, TS typecheck/build, Nix flake check pass;
role processes have separate configs/users/sockets in a test deployment.

## Phase 1 — Shared 3GPP layer and Specs

Absorb the downloader and port Spec Butler into `glue-3gpp`/`glue-specs`:
native FTP/HTTPS transport with the lftp connectivity gate, filename/release
rules, workbook reader foundation, archive index/watch, title catalog, search,
fetch operations, status/manifest and compatible public API routes.

Deliverable: `butler.b3lo.de` can be cut over from old Spec Butler on migrated
archive/catalog state; Hub inventory and fetch/refresh actions call Specs
internally.

Exit gate: P table tests; G-SPEC goldens; I-SPEC; B search/memory benchmark at
50k entries; real-environment network check decides whether the fallback lftp
adapter is required.

## Phase 2 — SCAS read path and parser spikes

Port the read-only viewer first against an existing `scas.db`: release matrix,
editions, tests, search, compare/diff, exports, AIS views, updates, health and
public routes. In parallel run the two mandatory spikes:

1. **Document adapters:** DOCX → structured IR; PDF layout backend (PDFium
   preferred, `lopdf` fallback) against AIS ruling lines, ETSI headings and
   Verzeichnisse tables; `soffice --convert-to docx` for legacy `.doc`.
2. **Chart rendering:** sidecar-exact static charts and GIF frames with the
   chosen Rust raster stack and bundled font.

Exit gate for read path: G-SCAS viewer goldens and I-SCAS pass on a legacy DB;
no parser spike remains unresolved before Phase 3 starts.

## Phase 3 — SCAS ingestion and reports

Port ZIP processing, `.doc` conversion boundary, DOCX/PDF IR ingestion, ETSI
ingest, AIS extraction/linking, Verzeichnisse/NESAS report and
`ais_report_update` operation. Implement atomic temp-DB rebuild/validate/backup,
SCAS control DB/events, Hub AIS report page and Run action.

Deliverable: `scas.b3lo.de` can cut over for viewing; SCAS owns its database
and Hub daily/scas action runs through SCAS internal API. AIS page is served by
Hub from SCAS API.

Exit gate: G-SCAS row/span/report goldens; I-TASK rebuild/restore; M-doc check
on a representative real archive; 300 MiB heavy-operation benchmark recorded.

## Phase 4 — Stats and Analytics

Port portal fetch/normalize/resolve, analytics/series/graph, all contribution
charts, SA3 TDoc charts and animations, sidecars, recipe options and run/import
management into `glue-stats`. Implement loopback Stats role and Hub Analytics
gallery/artifact streaming. Apply the intentional uniform clean revision
filtering and regenerate expected delegate/coop goldens with a clear note.

Deliverable: weekly stats-fetch timer targets Stats internal API; Hub
Analytics shows/generates/downloads runs without touching Stats files.

Exit gate: G-STATS and G-STATS-EXPECTED-CHANGE; I-ARTIFACT; B render/memory on
reference data; visual spot checks on representative charts; old outputs
imported to new Stats store if desired.

## Phase 5 — SA3 Document Manager and MCP

Port FTP meeting listing/index cache, filter AST (legacy syntax), structured
builder + advanced mode, contribution tables, document downloads, public API
routes and web UI. Implement `glue mcp` stdio and optional loopback HTTP with
real `meetings`, `table`, `search`, `fetch`.

Deliverable: `sa3.b3lo.de` cuts over; Hub links/health use SA3 internal manifest
without direct writes.

Exit gate: P/G-SA3/I-SA3/I-MCP/M on cached indexes; real network check for
meeting listing; Tkinter/Dummy MCP behaviors explicitly retired.

## Phase 6 — Mirko single-session parity

Port Mirko domain in `glue-meetings`: portable folder/config migration,
content-addressed blobs/lazy fetch/mirror, native transport (lftp fallback if
required), adaptive sync, agenda HTML/Excel ingest, filename hints, mail
subject/thread/mentions, append-only assertions/conflicts/projections, notes/
actions/status/hidden/notifications, manual links, export/finalize, API/SSE and
OpenAPI, Rust lineage/filter/layout with thin TS SVG island.

Introduce generic four-part session policy and compile legacy v1 configs into
default SA3 policies. Validate SA2 seven-digit lexical fixtures; do not declare
SA2 agenda support yet. Keep one session folder running under supervisor
plumbing or a direct test runner.

Deliverable: an existing Mirko meeting folder can be migrated, opened, synced,
annotated, compared and exported with legacy SA3 semantics and no lost data.

Exit gate: G-MIRKO on old-schema DB/meeting.json plus export/lineage snapshots;
P policy equivalence for SA3 and SA2 lexical cases; I-MIRKO; M on a real folder
copy. This gate may cut over single-session Mirko operation independently of
Phase 7's new sharing UI.

## Phase 7 — Mirko collaboration and shared mail

Build the dynamic features on the parity foundation:

- Supervisor registry, per-session process spawn/stop/restart, PID/socket
  reconciliation after supervisor crash, logs/health and safe delete/purge.
- Dynamic public path gateway for `mirko.b3lo.de/<slug>`, streaming SSE,
  path-scoped session login and per-session password hashes/reset.
- Hub operator session management: create/edit/list, share link + one-time
  password, delete/purge, trigger sync/finalize.
- Shared named mail sources (mbox/EML/Thunderbird), operator config reload,
  all-parsable central retention/content-addressed MIME/tag index/cursors,
  session backfill and first-tag selection.
- Generic meeting tags and LS/agenda policy plumbing; SA1/SA2 dialect work only
  when real fixtures arrive.

Deliverable: operator can create several isolated sessions for different people
or meetings, share a session link/credential, and route one shared mailbox into
all matching sessions without redeploying NixOS or Caddy.

Exit gate: I-SUPERVISOR/I-GATEWAY/I-MAIL/I-AUTH; restart/crash tests; mail
backfill and multi-source reload tests; memory benchmark with multiple
sessions; manual share workflow. No central mail deleted by session purge.

## Phase 8 — Migration, cutover and retirement

Build `glue migrate` (or documented equivalent) for role state directories:
stop old writers, copy/migrate databases/archives/catalog/stats/Mirko folders,
hardlink/move immutable files where practical, validate counts/integrity,
import reports/artifacts and historical feed, leave legacy directories intact.
Write migration notes covering intentional changes and rollback.

Cutover order (each after its gate): Specs, SCAS, Stats/Analytics, SA3, Mirko,
then Hub as the final integrated entry point. Keep old services disabled but
rollback-ready until acceptance on real state; archive old repositories only
afterward.

Status note (2026-12-31): parity was accepted for the seven non-Mirko tools on
2026-12-29 and their GitHub mirrors were archived (the downloader mirror
intentionally remains unarchived); GitLab remotes and Mirko archival/parity
remain pending. See `docs/MIGRATION_NEXT_STEPS.md` for evidence and cutover
status.

Exit gate: all PARITY rows pass against migrated state copies; benchmark report
shows baseline/peak RSS per role; rollback procedure is recorded and tested at
least once on staging; no legacy directory is mutated by migration.

## Risk register and spikes

| Risk | Mitigation / decision gate |
| --- | --- |
| PDF ruling-line/text extraction (AIS, ETSI, Verzeichnisse) | Phase 2 spike with row/span goldens; PDFium first, `lopdf` fallback; no silent Python retention |
| DOCX parity without pandoc | Structured-IR golden tests; legacy `.doc` keeps `soffice`; parser tests on real documents |
| Chart/GIF parity/quality with Rust renderers | Sidecar exact numeric goldens; visual spot checks; Phase 2 spike before Stats phase |
| Mirko React behavior port (1,800-line lineage renderer) | Rust topology/layout/filter; thin renderer; parity fixtures for tabs/filters/mail markers/alerts |
| Dynamic process management complexity | Dedicated supervisor + integration tests for crash adoption, double-start and purge; no privileged systemctl from Hub |
| Shared mbox concurrent writes/corruption | One central reader, durable cursors, read-only filesystem access, mbox lock/complete-message parsing, fixture tests |
| Generic policy accidentally loosens matches | Typed context-specific patterns, not loose regexes; SA3 equivalence tests; SA2 lexical fixtures; cross-group/bare-number negatives |
| Role state migration data loss | Offline copy, integrity checks, old dirs untouched, per-role rollback, rehearsal on real copies |
| Stats intentional behavior change surprises users | Explicit migration note/PARITY entry; new goldens; old tools remain available until cutover |
| Multi-process memory growth | Per-role budgets as goals, benchmark per role/session, single heavy operation at a time, systemd limits |
| Native FTP incompatibility | Real-environment connectivity gate; fixed-argv lftp adapter behind transport interface if needed |
| Scope growth (new Mirko features, multi-WG, word diff) | Phase 7/new modes after parity; SA1/SA2 dialect postponed until fixtures; no hidden features in parity phases |

## Definition of done for the rewrite

- Only one Glue service stack is deployed for the old seven tools; old services
  are disabled and repositories archived.
- All parity rows pass on migrated state; intentional changes are documented.
- No Python/Node/pandoc runtime dependency; `soffice` only for `.doc` (or
  explicitly documented if unused on a host); lftp only if transport gate
  requires it.
- One NixOS module/OS service set configures roles, timers, sockets, users,
  generated configs and secrets, with Caddy owning public vhosts.
- Offline CI and migration/rollback evidence are green.
