# 3GPP Glue — Specification

Status: agreed design, 2026-12-21; implemented through Phase 7 plus offline
Phase 8 migration tooling (see [IMPLEMENTATION_LOG.md](IMPLEMENTATION_LOG.md)).

Related: [PARITY.md](PARITY.md) (feature inventory and acceptance matrix),
[ROADMAP.md](ROADMAP.md) (phases, spikes and cutover).

## 1. Product and scope

Glue is one Rust application made from one executable (`glue`) that runs in
several roles. It replaces:

| Old project | New module |
| --- | --- |
| `3gpp_hub` | Hub shell: overview, operations, events, mail digest, health, analytics gallery, AIS report view |
| `3gpp_spec_butler` + `3gpp_spec_downloader` | Specs: archive index, title catalog, search, fetch/download |
| `scas_browser` + `scas_doc_processor` | SCAS: ingestion, ETSI/AIS data, NESAS report, viewer, comparison |
| `3gpp_stats` (`gppstats` + `gpp_stats`) | Stats: SA3 TDoc charts/animations, attendance/country analysis, contribution analysis |
| `sa3_document_manager` | SA3: meeting index browser, filter builder/language, contribution tables, document downloads, MCP |
| `mirko` | Meetings: portable meeting folders, sync/ingest, lineage/conflicts/notes/export, plus new session supervisor, sharing and shared mail ingestion |

`scas_test_framework` is out of scope.

The design values, in order: correct domain behavior, clean module boundaries,
operational isolation, responsiveness and memory efficiency, then new
conveniences. Old user-visible capabilities are preserved except where this
document records an intentional change.

### 1.1 Non-goals

- No multi-user account/role system. Operations use one operator credential;
  Mirko sessions have operator-managed per-session credentials.
- No merged cross-session Mirko database and no central multi-tenant store.
- No IMAP/POP client. Glue reads local mail-client folders; the Hub sends SMTP.
- No editing or uploading documents to 3GPP.
- No arbitrary shell execution, arbitrary regex policies or dynamic Caddy/Nix
  configuration rewriting.
- No pixel-identical HTML/chart output. Parity is data and semantic parity.
- No Python, Node, pandoc or lftp in the default runtime. LibreOffice
  (`soffice`) is the sole optional external converter for legacy `.doc`, and
  an lftp adapter is an explicit fallback only if native transport fails the
  real-environment connectivity gate.

## 2. Vocabulary and policies

Shared concepts live in `glue-core` and `glue-3gpp`; nothing outside
`glue-meetings` assumes SA3 document shapes.

| Term | Meaning |
| --- | --- |
| `SpecRef` | 3GPP spec number: series, number, optional part (`33.328`, `33.129-1`) |
| `Release` | 3GPP release letter/label and ordering (`h`/Rel-17 … `k`/Rel-20) |
| `SpecFile` | Parsed archive filename: `SpecRef`, release, version, duplicate flag |
| `TdocKey` | Canonical raw TDoc string plus group/family/year/serial components parsed by a session policy |
| `TdocRow` | One workbook row read by the shared tolerant spreadsheet reader |
| `DocId` | SCAS edition id such as `33511-h00`; also `doc_number` such as `33.511` |
| `MeetingRef` | Group/working-group, meeting number, title, dates, location, type |
| `Sidecar` | Deterministic `# key: value` header, `# ---`, CSV body |
| `Artifact` | Content-addressed or owned output file served by its owning role |

### 2.1 Mirko session policy

A session compiles four separate policies rather than one global TDoc regex:

1. **Session/mail identity** — display `meeting.id` and accepted `meeting_tags`.
2. **TDoc lexical policy** — typed full-number patterns (family/prefix,
   accepted separators, year digits where applicable, serial width, canonical
   formatting) and context-restricted short forms. SA3 example:
   `S3-` + 2-digit year + 4-digit serial; SA2 example: `S2-` + 2 digits +
   5-digit serial. Bare numbers are valid only in the legacy filename-hint and
   manual-link contexts, never generic agenda/mail text. Full forms are not
   restricted to the current year.
3. **Agenda/workbook dialect** — columns, aliases, decision/type vocabulary,
   lineage and LS rules.
4. **Remote layout** — source base path, `Docs`/`Inbox`/`Drafts`, agenda and
   workbook filename patterns.

Legacy Mirko v1 `meeting.json` files remain readable. On load, missing
`meeting_tags` becomes `[meeting.id]`, and typed TDoc patterns are synthesized
from the legacy `tdoc_series_prefix`. All unrelated fields stay verbatim; full
TDoc strings already stored in SQLite need no migration.

SA1/SA2/SA3 templates exist. SA3 is certified first; SA1/SA2 lexical and mail
support is generic, but their agenda/workbook dialects require real fixtures
before being called fully supported.

## 3. Workspace

One Cargo workspace, nine crates maximum, one binary:

```text
3gpp_glue/
  Cargo.toml
  crates/
    glue-core/       config primitives, time/formatting, SQLite/migrations,
                     tasks/events/locks, sidecar writer, atomic files, paths
    glue-3gpp/       remote archive transports, release/filename rules,
                     raw TDoc workbook reader, catalog/portal sources,
                     generic source splitting
    glue-specs/      archive index, catalog, search, fetch
    glue-scas/       SCAS IR, DOCX/PDF adapters, schema/query/diff, ETSI/AIS/NESAS
    glue-stats/      portal ingest, resolution, analytics, chart/GIF rendering
    glue-sa3/        meeting index, filter AST/evaluator, tables, downloads
    glue-meetings/   generic session policy, folder store, sync/ingest,
                     lineage/export, session supervisor, public gateway logic,
                     central mail ingestion/store
    glue-web/        HTTP adapters for role routers, Askama views, shared UI,
                     auth/session/CSRF, SSE, OpenAPI, streaming proxy
    glue-cli/        `glue` binary, configuration loading and role composition
  web/               CSS and TypeScript islands; bundled at build time
  fixtures/          small redistributable/golden test fixtures
  nix/               flake, package and NixOS module
  SPEC.md PARITY.md ROADMAP.md README.md
```

Domain crates never depend on `glue-web`. They expose typed operations and read
models, not tables or HTTP types. `glue-web` and `glue-cli` compose them. Do not
split further unless a demonstrated boundary needs it.

## 4. Runtime topology

### 4.1 One executable, role-specific processes

```text
Caddy (TLS, existing subdomains/basic auth)
 ├─ hub.b3lo.de    → Hub public listener
 ├─ butler.b3lo.de → Specs public listener
 ├─ scas.b3lo.de   → SCAS public listener
 ├─ sa3.b3lo.de    → SA3 public listener
 └─ mirko.b3lo.de/* → Meetings supervisor public gateway
                         ├─ /<slug>/* → session process A
                         └─ /<slug>/* → session process B

loopback/Unix internal only:
  Stats role (no public vhost or listener)
  Hub, Specs, SCAS, SA3, Stats, supervisor and session internal sockets
```

Roles:

```text
glue serve --role hub     -c <config>
glue serve --role specs   -c <config>
glue serve --role scas    -c <config>
glue serve --role stats   -c <config>
glue serve --role sa3     -c <config>
glue serve --role meetings-supervisor -c <config>
glue meeting --session <id> --config <session-config>   # spawned by supervisor
```

Each role is its own OS process, systemd unit, cgroup and state owner. The
binary contains all role code, but a process opens only its own state and
configuration. No role depends on another's implementation crate.

Separate independently built binaries are not needed; separate processes and
crate boundaries provide isolation and modularity. The shared executable
keeps releases, migrations and CLI behavior consistent.

### 4.2 Ownership and internal boundaries

One writer per domain:

| Owner | Writes |
| --- | --- |
| Hub | Hub control DB: aggregated operations/events, cursor state, notification/digest state; no other domain's files |
| Specs | Archive files and title catalog; Specs control DB |
| SCAS | `scas.db`, update log, AIS/ETSI/NESAS report inputs and outputs; SCAS control DB |
| Stats | Raw portal snapshots, `3gpp.sqlite`, resolution data, canonical chart/report runs and artifacts |
| SA3 | Meeting-index workbooks, selected document downloads, SA3 control DB |
| Meetings supervisor | Session registry/lifecycle/routing/auth metadata, central mail store and sources |
| Mirko session | Complete portable meeting folder: `meeting.json`, `mirko.sqlite`, blobs, exports |

The Hub never writes Specs files or SCAS/Stats databases. It requests inventory,
artifacts and operations through internal APIs. Each domain persists its own
operations and monotonic event log. The Hub pulls events by durable per-role
cursor into its rebuildable aggregate; a Hub outage loses nothing. CLI
operations write the same role log.

Each role has a public listener where applicable and a separate internal
listener on a Unix socket accessible only to that role and the Hub (sessions
also accept supervisor requests). Public routes are never mounted on the
internal socket except where an operation is inherently public. Internal APIs
are not routed through Caddy and need no extra service-token protocol; socket
ownership/mode supplies the boundary.

### 4.3 Scheduling and tasks

- systemd timers remain the periodic scheduler. Timer units are thin clients of
  the owning role's internal API and wait for the typed operation. There is no
  scheduler loop in the Hub.
- Mirko's adaptive meeting/idle polling is continuous behavior inside each
  session process, not a system timer.
- The Hub daily timer invokes configured daily operations in order, waits,
  refreshes cursors, then sends the digest when there are changes or failures.
- The only background executor is a bounded `TaskRunner` inside each role.
  Heavy work (SCAS rebuild, PDF/DOCX parse, chart render, meeting sync) is
  serialized per resource. Downloads may use a small bounded concurrency.
- A per-resource cross-process lock (`flock` plus a persisted operation row)
  prevents web and timer runs of the same mutation. Interrupted operations are
  marked interrupted on restart and are rerun explicitly; no workflow engine,
  distributed queue, automatic resume or exactly-once claim.
- Startup reconciliation marks orphaned operations and releases dead process
  locks.

### 4.4 Events, change feed and mail digest

Events are append-only per role with monotonic IDs. Types include operation
transitions, document/spec/catalog additions, report generation, meeting
sync/import/finalize and Mirko notifications/conflicts. The Hub aggregates
them by cursor and serves `/activity`, overview snippets, SSE
`/api/v1/events` and polling endpoints. Old history is imported during
migration; interrupted historical jobs are history only.

SMTP configuration stays in the Hub. Mail is sent only for configured
watchlist-relevant document changes, generated reports or failures; unchanged
days stay silent. Job failures always notify. Watchlist filters mail, not the
feed.

### 4.5 Stats and AIS request flow

Stats runs as a loopback/internal role with its own state, operations and
artifacts. The Hub Analytics gallery reads manifests/status and streams
artifacts through the Stats internal API; generation requests call Stats. A
visible-artifact bundle is produced by Stats from the requested run/artifact
IDs. Legacy chart directories can be imported by Stats.

SCAS owns AIS ingest and NESAS reports. The Hub AIS page reads refinement data,
Markdown and CSV through SCAS's internal API, streams downloads and triggers
report generation there. Neither page reads the other role's files directly.

## 5. Mirko collaboration (new capability)

### 5.1 Supervisor, gateway and session lifecycle

`glue-meeting-supervisor` is a distinct role. It owns:

- a registry database (session id, readable public slug, folder path, process
  identity/state, routing socket, credential hash, cached lifecycle status);
- spawning, stopping, health-checking and restarting one session process per
  registered session;
- the public `mirko.b3lo.de` gateway: it routes `/<slug>/*` to the right
  session's internal HTTP socket, strips the prefix and streams responses/SSE
  without buffering. Unknown slugs return a generic 404. No Caddy reload or
  generated proxy config is needed;
- operator API used by the Hub to create/edit/delete/purge sessions, reset
  credentials and trigger session operations.

The Hub provides the operator UI. NixOS configures the supervisor and its
resource limits, not individual sessions. Session creation does not require
`systemctl`, root or Nix writes. Dynamically created sessions share the
supervisor's OS user; isolation is per process, SQLite database, folder and
credential, not per Unix account.

Running sessions are not tied to the supervisor's lifetime. If the supervisor
crashes, systemd restarts it; it reconciles the registry against live PIDs and
sockets, adopts healthy processes and restarts missing/crashed sessions with
bounded exponential backoff. Configuration errors yield a visible failed state,
not a restart loop. Public Mirko access depends on the gateway being up, but
session processes and their state continue independently.

Session identity (`id`/slug), meeting tags and folder path are immutable after
creation; a different meeting is a new session. Display name, colors, FTP/HTTPS
source settings, polling/lazy-draft settings and credentials are editable.
Domain settings live canonically in portable `meeting.json`; the supervisor DB
holds lifecycle, routing and credential-hash data. An edit atomically replaces
`meeting.json`, then updates supervisor routing; startup reconciliation repairs
a crash between the files. Credential hashes never live in the portable folder.

Deletion stops and unregisters the session and moves its folder to a
timestamped trash/archive location. Permanent purge of database, blobs, notes
and exports requires a second explicit confirmation naming the session.

### 5.2 Access

- The Hub operator can manage and access all sessions.
- Each session gets a readable public link and a random password shown once at
  creation or reset; only its hash is stored. URLs carry no credentials.
- Login sets an HttpOnly session cookie scoped to that session path.
- Colleagues only need their session link and credential. There are no general
  accounts/roles or self-registration.
- Unknown/unauthorized requests do not reveal whether another session exists.

### 5.3 Shared central mail

The supervisor owns central mail ingestion from operator-managed, named
sources configured through the Hub (or equivalent config/CLI). A source is a
read-only local mailbox path in mbox, single EML or Thunderbird/EML-tree form.
Sessions reference source names; the default is all sources and colleagues
cannot edit global sources.

Central ingestion parses each source once, content-addresses raw MIME and
stores parsed metadata/threading/tags in a central store. **All parsable
messages are retained**, not only currently relevant meetings or tagged mail.
Default retention is indefinite; storage is reported in health and pruning is
an explicit operator action. Per-source durable cursors handle incremental
reads and mail-client appends safely.

Sessions pull messages matching their accepted `meeting_tags` and durable
cursor. Initial compatibility uses the existing behavior of matching the
first detected subject tag only, while every detected tag is indexed; a later
explicit feature may match any accepted tag and backfill without rescanning.
Untagged mail does not enter a session automatically. Each session still
derives its own mentions/assertions/notifications and stores portable body
copies in its own blob cache. A newly created session can backfill historical
mail for its tags. Deleting a session never deletes central mail.

Legacy per-session Mirko `mail` settings migrate into global source entries;
meeting-folder portability includes the mail content needed to read/export.

## 6. Storage and migration

SQLite via `rusqlite` with bundled SQLite, WAL, foreign keys, busy timeout,
embedded migrations, short-lived connections and read-only query connections.
Mutations use transactions. No cross-database SQL joins.

| Location | Contents |
| --- | --- |
| `/var/lib/glue/hub/` | Hub control DB, digest/notification state, runtime metadata |
| `/var/lib/glue/specs/` | PDF/DOC archive, title catalog, Specs control DB |
| `/var/lib/glue/scas/` | Canonical `scas.db`, `update.log`, AIS/Verzeichnisse/NESAS reports and inputs, SCAS control DB |
| `/var/lib/glue/stats/` | Raw snapshots, `3gpp.sqlite`, resolution files, runs/artifacts, Stats control DB |
| `/var/lib/glue/sa3/` | Meeting-index workbooks and downloads, SA3 control DB |
| `/var/lib/glue/meetings/` | Supervisor registry, central mail store, session folders |
| `/run/glue/<role>/` | Public/internal Unix sockets |

SCAS schema (`doc`, `test`, `test_to_doc`, `ais_*`) stays compatible with
existing databases; metadata may live in a separate `glue_scas_meta` table.
Stats keeps its documented snapshot/meeting/person/org/ownership/attendance/
graph schema. Mirko keeps its portable folder layout and schema semantics,
with embedded Rust migrations tested against existing databases.

Rebuilds write a temporary database, validate required tables and integrity,
then atomically replace the canonical file and retain the previous `.bak`.
Failure never leaves a half-written canonical database.

A one-off migration stops old writers, copies/migrates into the new role
directories, validates counts/integrity, and leaves legacy directories intact
as rollback backups. Large immutable archives may be moved or hardlinked.
Existing report/analytics artifacts and useful history are imported; old job
JSON files are not resumed. Roles cut over independently once their parity
gate passes; the Hub cuts over last.

## 7. Configuration and security

One config schema, separate generated role files (for example
`/run/glue/hub.toml`, `specs.toml`, `scas.toml`, `stats.toml`, `sa3.toml`,
`meetings-supervisor.toml`). One NixOS module exposes deployment options and
generates minimal per-role configs containing only that role's paths/secrets.
Manual use accepts `glue -c <file>`. Mirko `meeting.json` stays the portable
domain config.

Caddy keeps TLS and outer access rules. Application auth:

- one operator credential/token for mutations; session cookie, CSRF on every
  mutation, constant-time token comparison, secure cookie option;
- standalone Specs/SCAS/SA3 mutation actions require operator login on that
  subdomain (no cross-subdomain SSO); read pages remain open as configured;
- Hub Run buttons use internal sockets, so normal integrated use needs one
  Hub login;
- Mirko sessions require their per-session credential by default; Hub operator
  internal API can manage/access them.

Security/reliability rules: no shell; fixed argv for `soffice` with timeout and
resource limits; ZIP extraction path-containment and size limits; artifact
paths confined to owned roots; bounded retries/timeouts/download sizes;
credentials never logged or returned; robust errors; separate connection pools;
audit events for mutations. External commands run only in the role owning the
operation.

Secrets are environment or config-referenced files; `meeting.json` mode `0600`.
Caddy/outer basic auth is not duplicated in the app.

## 8. HTTP and UI

### 8.1 Routes

Public role roots retain their standalone feel and known consumers:

- Hub `/`, `/health`, `/activity`, `/changes` redirects, `/analytics`,
  `/ais-report`, `/login`, plus Mirko session-management pages under a Hub
  operator route.
- Specs `/`, `/api/search`, `/api/specs`, `/api/status`, `/api/fetch`,
  `/api/fetch/status`, `/healthz`, `/filter`, static archive rendering; add
  `/api/v1/...` for new APIs.
- SCAS `/`, `/doc/<num>`, `/scas/<doc>`, search, updates, compare, exports,
  `/healthz`, `/api/status`.
- SA3 `/`, `/webui`, `/meetings`, `/filter_options`, `/table`, `/health`,
  `/api/status`, `/api/v1/...`.
- Stats has no public vhost; Hub views call its internal API.
- Mirko public gateway `/<slug>/` exposes session UI/API/SSE; the supervisor
  maintains session listing/admin via Hub only.

Internal API lives at `/internal/v1/...` on the internal socket. Public new
APIs are versioned and typed; generate OpenAPI JSON for the public programmatic
contracts (especially Mirko and SA3-backed/MCP operations). Internal APIs may
reuse the types without a public docs page. Old public API response shapes
needed by known external consumers stay on their original host; new
functionality uses versioned routes. Hub-only legacy UI internals may change.
Explicit 301 redirects cover moved old UI paths where practical.

MCP: `glue mcp` defaults to stdio; optional `--http 127.0.0.1:5555` for the old
HTTP setup. Tool implementations (`meetings`, `table`, `search`, `fetch`) call
real typed operations rather than dummy data; no default public binding.

### 8.2 Frontend

Askama server-rendered pages, one shared shell and dark theme, deterministic
local 24-hour timestamps, skip link, `aria-current`, scoped table headers,
labels, no external CDN. Assets embedded/bundled with TypeScript built by a
small esbuild + `tsc --noEmit` setup; no SPA framework.

Progressive enhancement is per module:

- Hub, Specs, SCAS and SA3 keep reading, search, filters, forms and exports
  usable without JavaScript; polling/previews/live updates are islands.
- Stats recipe forms and download links work without JS.
- Mirko requires JS for the interactive lineage graph as before, but API,
  JSON data and direct export links remain independently usable.

Complex logic stays in Rust: search, filtering, diffs, stats, Mirko topology,
filtering/lane layout. TypeScript renders SVG and handles browser interaction.
Each lineage tab gets its own laid-out graph from the session process.
Word-by-word SCAS diff is not part of the initial renderer; it will be an
optional future mode alongside the preserved span diff.

## 9. Modules

### 9.1 Core (`glue-core`)

Config parsing/validation, ids/time, atomic file writes, SQLite/migration
helpers, operation/task runner, cross-process locks, event log, sidecar
format, errors, secrets, path containment, archive safety, pagination and
shared query types. No SA3-specific TDoc rules.

### 9.2 Shared 3GPP (`glue-3gpp`)

- One remote archive client for anonymous FTP/FTPS and HTTPS: listing,
  metadata, conditional download by size/mtime/hash, retries/backoff, limits,
  caching, SHA-256. Native default; a fixed-argv lftp adapter remains behind
  the same interface only if the deployment connectivity gate proves it
  necessary.
- Archive filename/release/version parsing and ordering, multipart specs and
  duplicates; ETSI NFV-SEC deliver listing/versions; AIS/Verzeichnisse URLs and
  download rules; 3GPP series catalog parsing.
- Raw tolerant `.xlsx` workbook reader (`calamine`) exposing rows/cells; no
  TDoc regex inside.
- Source-string splitting and organisation normalization used by Stats
  contributions and SA3 filtering.

### 9.3 Specs (`glue-specs`)

Archive is top-level `.pdf`/`.doc`/`.docx`; filename convention parsing;
DOC/DOCX fallback only without same-version PDF; duplicates marked. A
background watcher plus periodic scan builds a compact immutable in-memory
index and swaps it atomically; catalog/title JSON stays the title source of
truth with merge-safe refresh and packaged seed catalog; missing titles fall
back to doc number/filename. Search by number/filename and fuzzy title/filename,
release filter, latest-only, latest/duplicate badges; status manifest/
counts/capabilities. On-demand and scheduled fetch use the shared downloader
with one-run locking, progress and errors. The catalog/file archive are not
duplicated into a canonical SQLite index; control DB stores operations/events/
fetch history. A memory/search benchmark guards the design.

### 9.4 SCAS (`glue-scas`)

**Ingestion**

- Download changed SCAS ZIPs through `glue-3gpp`; safe extraction, macOS-junk
  skip, document selection, draft rename to archive stem, reject path escapes.
- `.doc` → `.docx` through fixed-argv `soffice` only when needed; `.docx` and
  PDF adapters produce a structured document IR (headings, paragraphs, labels,
  spans/ruling data). The proven field-matching parser consumes that IR.
  Markdown is a debug/export view, not the canonical intermediate.
- SCAS database schema and append-only skip-existing behavior preserved;
  `-d`/`-f` and table/stub developer exports remain available as CLI/debug
  operations where useful. `SCAS_PROCESSOR_LOG` equivalent goes to the SCAS
  control log.
- ETSI NFV-SEC 028–031 PDF ingestion reconstructs headings/fields and metadata.
- AIS N2 extraction: character stream plus ruling-line strike/underline
  detection, baseline/refined field text, spans, normalization and links to
  baseline tests with documented edition fallbacks.
- Verzeichnisse/NESAS report: PDF/CSV/JSON inputs, per-spec version summary,
  SCAS test diffs, AIS impact classifications, warnings, optional one-shot
  diffs for non-DB specs, 3GPP/ETSI latest-version lookup with disable flag,
  Markdown + JSON outputs. `ais_report_update` becomes a typed operation that
  downloads AIS always and Verzeichnisse only when missing/refresh requested.
- PDF backend (PDFium bindings preferred, `lopdf`-based fallback if path/text
  extraction is insufficient) is decided by a fixture spike, not assumed.

**Viewer/query**

Release matrix with filter/mobile accordion; document families and editions;
test cases with version history/Specs links; search with release filter;
updates log; AIS badges/refinement boxes with struck/underlined spans and
comparison `ais_only`; side-by-side compare with anchored changes, change
panel/navigation, summary chips, unchanged toggle, version selectors, swap,
no-JS fallback, CSV/JSON/Markdown exports; health/status counts. Legacy test
pairing/version-history/AIS matching semantics are preserved; better matching
is a later explicit feature. Read-only connections; atomic rebuild/backup.

### 9.5 Stats (`glue-stats`)

Portal login/fetch of meetings/participants with immutable raw snapshots,
incremental skip/refresh and fetch log; normalize into the documented facts
schema (meetings, persons, orgs, aliases, versioned ownership, attendance,
roles, presence), resolution pipeline (seed → exact alias → subsidiary →
geographic → unresolved) with method/confidence/evidence, review CSV workflow,
no guessing for unresolved, coverage in outputs. Analytics include country/
role shares, history/series, weighted metrics, chairs, HHI/newcomers/retention/
churn, graph builders and community/betweenness/brokerage reports, plus all
contribution/company/country analysis listed in PARITY.md.

Rendering is pure Rust (plotters/raster + GIF crates) with bundled fonts and
deterministic sidecars. Numeric tables/sidecars/metadata are parity-tested;
images are checked for dimensions and visual equivalence. All static/animation
options and recipe semantics from both old tools remain. **Intentional
change:** every `clean` variant excludes revised TDocs, including `delegate`
and `coop`; `unclean` includes them. Other historical semantics, including
attendance definitions, source presets, coop grouping/thresholds and host
cutoffs, remain unless later explicitly versioned.

Stats owns canonical generated runs/artifacts under its state; immutable runs
are keyed by recipe + parameters, manifests are inspectable, cap/prune and
import of legacy outputs remain. The Hub gallery is a view.

### 9.6 SA3 (`glue-sa3`)

List SA3 meetings from the archive, cache meeting indexes with manifest, select
or upload index workbooks; filter options; complete existing filter semantics
(quoted keywords, `& | ~`, legacy simple/fallback/OR forms) represented by one
AST/evaluator shared with a structured UI builder and advanced text mode;
contribution table own/others, grouping/sorting, Markdown export; filtered
document download selection; status/health. The SA3 archive paths (`TSGS3_`,
`/tsg_sa/WG3_Security`, sync path) remain explicit SA3 configuration, not a
generic Mirko policy. Tkinter GUI is replaced by the unified web UI. MCP uses
the same operations.

### 9.7 Meetings (`glue-meetings` and supervisor)

Domain semantics follow Mirko `SYSTEM_DESIGN.md` and `GLOSSARY.md`. Session
process: portable folder/config/blob store, schema migrations, single-download
and lazy draft policy, mirror materialization, deterministic export/finalize.
Native FTP/HTTPS manifest diff and fetch; adaptive polling with jitter/backoff;
serial sync worker with failure health. Ingestion: agenda HTML and Excel
lineage/state, filename hints/drafts/provisional numbers, mail mentions/
threading from central messages. Append-only observations/assertions, conflict
branches/resolution, projections, tracked set, notes and action tags, node
status/hidden flags, notifications seen, discovery, log, manual links, artifact
fetch, finalize, workbook upload, settings. Generic per-session policy (§2.1)
is threaded through every parser. Email tag extraction, all-tag indexing and
first-tag matching compatibility follow §5.3.

API under the session's path/prefix mirrors the old read/write operations with
typed models and OpenAPI; SSE for live updates; exports/artifacts streamed;
local file opening only through allow-listed paths. Lineage topology, filters,
lane layout and export are computed in Rust; thin TypeScript renders SVG,
draft/mail envelopes, hover previews, tabs, alerts and detail interactions.

Supervisor, dynamic gateway, session lifecycle and central mail store follow
§5. The Hub supplies the operator create/edit/delete/purge/credential UI and
session list/status; process management stays in the supervisor. Deleting a
session never prunes central shared mail.

### 9.8 Hub (`glue-web` composition)

Overview with module status/health strip, warnings, last daily result, active
meeting banners, tools grid, inventory, unified operations with Run buttons
and live polling, latest analytics and recent changes. Health page with module
manifests, operation freshness, inventory and auto refresh. Activity page with
unified operations and filterable/paginated/exportable change feed. Analytics
gallery and AIS report view as §4.5. Operator login/logout/CSRF. Mail digest
and watchlist. Mirko session administration UI (§5). Healthz/status manifests.
One NixOS module installs roles, timers, users, directories and generated
configs; Caddy vhosts remain in host configuration.

## 10. Performance and resource targets

These are measured goals and alerts, not absolute release blockers. Investigate
misses; relax only with measured justification.

| Role | Idle target |
| --- | --- |
| Hub, SCAS, Stats, SA3 | ≤ 50 MiB RSS each |
| Specs | ≤ 75 MiB with 50,000 indexed archive entries |
| Meetings supervisor + gateway + mail ingester | ≤ 75 MiB excluding sessions |
| Each Mirko session | ≤ 75 MiB |
| Heavy ingestion/render operation | ≤ 300 MiB, excluding separately limited `soffice` |

Startup to first response ≤ 200 ms; typical SSR/API read p95 ≤ 50 ms; SCAS
compare/search p95 ≤ 200 ms on the reference dataset; Specs search p95 ≤ 50 ms
for 10k entries. Techniques: immutable in-memory indexes where cheap, SQLite
indexes/prepared statements, streaming large responses, bounded channels and
caches, no per-request shell/process spawn, embedded compressed assets,
blocking work isolated from async I/O. A repeatable benchmark records baseline
and peak RSS per role; systemd memory limits remain deployment settings.

## 11. Testing

No exhaustive unit-test padding. Required coverage:

1. **Parsing tables (Rust):** spec/release/filename, TDoc policies (SA3 and SA2
   widths, contexts, prior years), meeting tags, source splitting, country
   policy, sidecars, path safety.
2. **Golden replays:** SCAS ZIP/XLSX/DOCX/PDF fixtures → exact rows/spans/
   reports; ETSI/AIS/Verzeichnisse fixtures; Stats fixtures → exact aggregates/
   sidecar data and chart dimensions/nonempty output, with documented revision
   exception; Mirko legacy DB/config fixtures → migration, policy equivalence,
   lineage/conflicts/export snapshots. Goldens are generated once from old
   tools with provenance then committed; steady-state CI does not need Python.
3. **Integration:** role routers via temp state—auth/CSRF, public-API shapes,
   status/OpenAPI, tasks/events/locks, DB rebuild/restore, public/internal
   listener separation, Hub cursor/aggregation, artifact streaming.
4. **Supervisor/collaboration:** create/edit/restart/delete/purge, session
   survival and reconciliation after supervisor restart, dynamic gateway
   routing/auth isolation/cookie path, credential reset, source config reload,
   mail backfill and per-session filtering.
5. **Offline end-to-end:** fake local FTP/HTTP mail/spec/SCAS sources drive
   fetch/update/daily digest/meeting sync without external network.
6. **Frontend:** thin TS helpers get focused tests where needed; one browser
   smoke for global navigation and the Mirko graph if it catches real failures.
7. **Migration and parity gate:** rehearse on copies of real state; every
   PARITY.md row links to a test or recorded manual verification. No cutover
   with failing/skipped parity rows.

CI runs formatting, clippy `-D warnings`, Rust tests, TS typecheck/build and
Nix flake check. Tests never need network, private data or LibreOffice.

## 12. Decisions and follow-ups

Resolved decisions are captured throughout this document. Deliberate
post-parity features (not initial parity requirements): word-by-word SCAS diff
mode; match-any-accepted-mail-tag; document-matching improvements; SA1/SA2
agenda-dialect certification with real fixtures; optional per-session cgroup
delegation. Known deliberate changes: uniform clean revision filtering in
Stats; SA3 GUI replaced by web UI; dummy MCP search/fetch replaced by real
operations; new Hub-managed Mirko sessions, gateway, sharing and central mail;
multi-WG-ready Mirko policies.
