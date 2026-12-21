# Parity Matrix

Every old user-visible capability maps to an owner and an acceptance method.
Status is `pending` until implemented and verified. A role only cuts over when
all its rows pass or carry an explicit accepted-change note.

Acceptance ids: **P** parsing/property tables, **G-*** golden replay, **I-***
integration tests, **B** benchmark, **M** manual verification on real state.

## 3gpp_hub → Hub (`glue-web`, role `hub`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| Landing page: service status strip, warnings, last daily state, meeting window banner, tools grid, inventory, recent changes | Hub `/`; data from role internal APIs | I-HUB, M |
| Optional meeting windows from config (ISO dates/datetimes, inclusive end-day, local/offset semantics) | Hub config + overview banner | P, I-HUB |
| Unified operations list, Run buttons, elapsed/status live polling | Hub `/activity`/overview; typed operations over internal APIs | I-TASK, M |
| `command`/`scas` jobs with timeout, signals/OOM reporting, status persistence | `TaskRunner`, fixed-argv actions, persisted operations/events | I-TASK, G-SCAS |
| SCAS update pipeline: download changed docs → rebuild DB → optional ETSI ingest → validate tables/integrity → backup/restore | SCAS role operation; Hub triggers | G-SCAS, I-TASK |
| Daily jobs + digest mail only on new versions/failures, unchanged silence | Hub `glue daily` timer; events/operations | I-DIGEST |
| SMTP TLS/starttls/SSL, sender/recipients, password env/file, watchlist filtering; failures always notify | Hub notify config | I-DIGEST, M |
| Allow-listed actions (`job`, fixed `command`, `http`), confirm, tracked status/audit events | Hub actions + `TaskRunner`; no shell | I-TASK |
| Operator token/session, CSRF on mutations, constant-time token compare, secure-cookie option, login/logout | Hub auth; same credential accepted on standalone mutations via each role login | I-AUTH |
| Health page: service HTTP checks, status manifests, job freshness, inventory counts, auto-refresh | Hub `/health`; role internal status APIs | I-HUB, M |
| Activity/change feed: kind/source/severity/search/date filters, pagination, CSV/JSON export, operator refresh | Hub event aggregate | I-EVENTS |
| `/actions`, `/changes` compatibility links | Hub routes/redirects | I-AUTH |
| Analytics gallery: recipes, cached parameterised runs, manifests, artifact kinds, sidecars, zip download of visible artifacts, run cap/import of existing outputs, status polling, live run | Stats role API + Hub view | G-STATS, I-ARTIFACT |
| AIS report page: refinement table, links to SCAS test/compare, verdict filter/sort, CSV, rendered Markdown with TOC, Markdown download, Run button | SCAS internal report API + Hub view | G-SCAS, I-ARTIFACT |
| Route/accessibility basics: local 24h time, skip link, `aria-current`, scoped table headers | Shared UI | I-AUTH, M |
| Status manifest (`/healthz`, `/api/status`) with version/health/counts/capabilities/links | Each role; Hub aggregate | I-MANIFEST |
| NixOS module/package, state dir, daily timer, config generation, secrets outside store | Single NixOS module | M-nix, B |
| Old direct Hub writes into Spec Butler/SCAS/stats/data paths | Removed; replaced by internal APIs and role ownership §4.2 | Architecture check |

## 3gpp_spec_butler + 3gpp_spec_downloader → Specs (`glue-specs`, role `specs`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| Index top-level `.pdf/.doc/.docx`; DOC/DOCX fallback without same-version PDF; duplicate marking; non-conforming names listed | In-memory index over archive | P, G-SPEC |
| Filename parsing: document, release letters a–k, versions/multipart, search by `33.328`/`33328`/full archive name | Shared `glue-3gpp` rules | P |
| Title catalog from series pages, merge-safe updates (`--series`, `--all-series`, `--documents`, `--check`), packaged seed, fallback title | Catalog JSON + CLI/operations | G-SPEC, I-SPEC |
| Fuzzy title/filename search, release filter, latest-only, latest/duplicate badges, result fields | Specs index/API | P, B, I-SPEC |
| Directory watcher + periodic rescan, atomic index swap, no restart for new files | Specs watcher | I-SPEC, M |
| Weekly/configured sync by release set and on-demand document fetch, dry-run, background single-run status/error output | Shared downloader, Specs operations/API | I-SPEC, M-network |
| Absorb `spec_downloader`: 3GPP listing/fetch/convert latest PDFs, purge/prefer-pdf/release flags used by deployments | `glue-3gpp` + Specs fetch/preparation operations | G-SPEC, M-network |
| Fetch invoked by Hub action without direct file writes | Hub internal API → Specs | I-TASK |
| Existing HTTP/API: `/api/search`, `/api/specs`, `/api/fetch`, `/api/fetch/status`, `/api/status`, `/healthz`, `/filter`; legacy POST/JSON keys | Specs public root | I-SPEC |
| Static document serving behind Caddy | Specs public routes / Caddy | I-SPEC |
| Config env equivalents (`STATIC`, `CATALOG`, scan interval, no-watcher, downloader/releases/timeout) | Specs role config | I-SPEC |

## scas_browser + scas_doc_processor → SCAS (`glue-scas`, role `scas`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| Release matrix home, family filter, mobile accordion, latest edition per release/edition counts | SCAS viewer | I-SCAS, M |
| Document family editions, test counts, open/compare links | SCAS viewer | I-SCAS |
| Test case details: section/title, version history links, name, threats, requirement, purpose, preconditions, steps, expected results, evidence; links to Specs | SCAS viewer | I-SCAS |
| Search tests by name/section/requirement/number with release filter | SCAS query | I-SCAS |
| Updates page (ingestion log) | SCAS report/log view | I-SCAS |
| AIS refinements: badges, detail with strike/underline, name-then-section matching/fallbacks, compare AIS-only toggle; older DB without tables works | SCAS query/templates | G-SCAS, I-SCAS |
| Edition/comparison exports CSV/JSON/Markdown; no-JS compare, change panel/nav, anchors, summary chips, unchanged toggle, version selectors, swap | SCAS query/compare | G-SCAS, I-SCAS |
| Health/status with DB missing/unreadable degraded response and counts | SCAS manifest | I-MANIFEST |
| Status API/old public routes and links | SCAS public root | I-SCAS |
| ZIP processing: select document, macOS junk ignore, draft rename, reject traversal, append-only skip-existing, `-d`/`-f` modes | SCAS ingest | P, G-SCAS |
| `.doc` → `.docx` via `soffice`; DOCX/PDF → structured IR; SCAS parser fields/tests | SCAS ingest adapters/parser | G-SCAS, M-doc |
| Table/test-stub debug exports (`zip2tables`, `zip2pyteststub`, `text_extr -ot/-dt/-aist/-p`) | SCAS CLI/debug operations where still useful | G-SCAS |
| ETSI NFV-SEC 028–031 PDF ingestion, headings/fields and NFV metadata, retries/cache/latest-only | SCAS ingest | G-SCAS |
| AIS N2 extraction: ruling lines, baseline/refined fields, spans, links/matching/fallbacks, report JSON | SCAS AIS | G-SCAS |
| Verzeichnisse/NESAS report: PDF/CSV/JSON, old/new source, AIS impact, test diffs, one-shot non-DB diffs, latest 3GPP/ETSI lookup and disable flag, warnings, Markdown/JSON | SCAS report | G-SCAS |
| AIS report update wrapper: download rules, Verzeichnisse snapshot refresh, ingest/report operation | SCAS operation | G-SCAS, I-TASK |
| Updater backup/validate/restore canonical DB | SCAS atomic rebuild | I-TASK |
| Comparison diff algorithm and matching semantics | Preserved for initial parity; word diff is future optional mode | G-SCAS |

## 3gpp_stats → Stats (`glue-stats`, role `stats`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| Meetings registry (`meetings.toml`), fallback discovery, selectors (`109`, label, filename, fragment), ad-hoc preference | Stats CLI/service; shared workbook reader | P, G-STATS |
| Static charts `meetings`, `meetings-positive`, `spec`, `wi`, `scas`, `delegate`, `coop`; clean/unclean naming; source presets/regex; options only/skip/dpi/figsize/no-data | Stats render/CLI | G-STATS, B |
| Animations: all graphs, selection, mode, top/min-value, sort, scale, durations/FPS/hold, loop, labels, title, dry-run, raw CSV, fixed stable colours/layout | Stats animation | G-STATS, B |
| Single-meeting WI/agenda charts and clean semantics | Stats single | G-STATS |
| Deterministic sidecars for every image with documented header/CSV format | Shared sidecar | P, G-STATS |
| Portal fetch meetings/participants, login/session, backoff, env/file/keyring credentials, immutable snapshots, skip/refresh, fetch log | Stats fetch | G-STATS, M-network |
| Normalize snapshots into documented schema, role mapping, cancellation | Stats ingest | G-STATS |
| Resolution pipeline/provenance/review CSV/seed/versioning/unresolved coverage | Stats resolve | P, G-STATS |
| Country/role pies; attendance timelines, animations, series/weighted metrics, chair/HHI/newcomers/retention/churn; graph builders and community/brokerage/lift reports | Stats analytics/render | G-STATS, B |
| All contribution/company/country charts: contributions/timeline, leverage(+zoom), outcomes, concentration, host/negative host (+ per-year/all groups/US-UK overlay), efficiency, spec/WI/cooperation heatmaps, presence, rework, lifecycle, cross-group | Stats contributions | G-STATS, B |
| Recipe semantics (`plot`, `animate`, `single`, `all`, `countries`, `run`; period/presence/basis/version/weighted/grain options; skip-countries) | Stats CLI/API | G-STATS |
| Reachability of output dirs/static charts and import of existing outputs | Stats runs/import | I-ARTIFACT |
| **Intentional change:** clean revision filtering applies to every chart including `delegate`/`coop`; unclean includes revisions | Stats metrics | G-STATS-EXPECTED-CHANGE |
| Existing semantic quirks retained: source presets, coop grouping/min threshold, attendance definitions, host cutoffs, no guessing | Stats analytics | G-STATS |

## sa3_document_manager → SA3 (`glue-sa3`, role `sa3`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| List SA3 meetings from FTP archive, cache/publication handling, select meeting | SA3 archive operations | I-SA3, M-network |
| Download/cache meeting index workbook, remote mtime check, local fallback/manual upload | SA3 operations | I-SA3 |
| Filter options and full filter language (keywords, quoting, booleans `& | ~`, legacy fallback/OR) | Shared AST/evaluator | P, G-SA3 |
| Simpler structured filter builder + advanced text mode over same AST | SA3 web UI/API | I-SA3 |
| Contribution tables (own vs others/company), grouping/sorting, Markdown table save/export | SA3 service | G-SA3 |
| Filtered document download selection/downloads | SA3 service + `glue-3gpp` | I-SA3 |
| REST endpoints `/meetings`, `/filter_options`, `/table`, `/health`, `/api/status`, `/webui`/`/` | SA3 public root + `/api/v1` | I-SA3 |
| Web UI replaces Tkinter GUI (meeting select, filters, tables, download, status) | SA3/Shared UI | I-SA3, M |
| MCP tools `meetings`, `table`, `search`, `fetch` | `glue mcp` calls real typed operations | I-MCP |

## mirko → Meetings (`glue-meetings`)

| Feature | New owner / interface | Acceptance |
| --- | --- | --- |
| Portable meeting folder (`meeting.json`, SQLite, blobs, mirror, exports/imports/logs), no absolute paths | Session store | G-MIRKO, M |
| Validation/atomic settings save, mode 0600, secrets never returned | Session config/API | P, I-AUTH |
| Legacy schema migration and existing v1 `meeting.json` load | Embedded migrations + policy synthesis | G-MIRKO, P |
| Manifest diff/sync over one endpoint, adaptive poll/backoff/jitter, lftp compatibility if gate requires | Native transport + adapter boundary | G-MIRKO, M-network |
| Single-download blob cache, lazy drafts/on-demand lineage fetch, batched mtime, mirror | Session sync/cache | G-MIRKO |
| Agenda HTML ingest: lineage/state/drafts/decisions/LS edges/conflict assertions | Agenda parser/ingestor | G-MIRKO |
| Pre-meeting Excel ingest: fill gaps only, header aliases, forced import/upload | Shared workbook + Mirko ingest | G-MIRKO |
| Filename hints/drafts/provisional/ghost hints; context-restricted short forms | Generic TDoc policy | P, G-MIRKO |
| Mail ingest from mbox/EML/Thunderbird incl `.sbd`, subject/thread/mentions, meeting-tag filter, skip foreign/untagged | Central mailbox store + session consumer | G-MIRKO, G-MAIL |
| Append-only observations/assertions, conflict branches/resolve/mute, lineage/merge/based-on projections | Session repository | G-MIRKO |
| Tracked set, notes, Support/Object/Clarify, node status/hidden, seen notifications, discovery, log | Session API/DB | I-MIRKO, G-MIRKO |
| Manual links, artifact fetch/open allow-list, sync now, export Markdown options, finalize, markdown mirror | Session operations/API | G-MIRKO |
| Read/write API shape under session prefix, typed JSON + OpenAPI, SSE | Session public router | I-MIRKO, I-OPENAPI |
| Lineage tabs/filters/mail envelopes/drafts/alerts/notifications/detail/conflicts UI | Rust layout + TS SVG island + SSR | I-MIRKO, M |
| Multi-session Hub admin: create/edit/delete/purge, credentials reset, share link; no session in Nix config | Supervisor API + Hub UI | I-SUPERVISOR, M |
| Per-session process lifecycle, crash restart, supervisor-only restart adoption/reconcile, logs | Supervisor | I-SUPERVISOR |
| Public dynamic path gateway, SSE streaming, unknown slug 404, path-scoped auth cookie | Supervisor gateway + session auth | I-GATEWAY, I-AUTH |
| Shared named mail sources, reload, all-parsable central retention, per-source cursors, tag index, session backfill/first-tag matching | Supervisor mail store + session consumer | G-MAIL, I-MAIL |
| Generic group/tag/TDoc policy templates SA3 (certified), SA2 lexical fixture, SA1 when fixture exists | `glue-meetings` policy | P, G-MIRKO |
| New Hub CLI `glue meeting create/...` backed by supervisor API | CLI/admin | I-SUPERVISOR |

## Intentional changes and post-parity work

| Item | Disposition |
| --- | --- |
| Stats `delegate`/`coop` clean revision filtering | Intentional change; new golden expectation |
| Mirko Tkinter-free SA3 GUI / SA3 unified UI | Replaced by web UI |
| SA3 MCP dummy `search`/`fetch` | Replaced by real operations |
| Hub-managed Mirko sessions, gateway, shared mail, multi-WG policy | New capabilities, tested as new features not old parity |
| Word-by-word SCAS diff | Future optional mode; do not alter span diff before parity |
| Match any accepted subject tag | Future explicit mode; initial first-tag compatibility; all tags recorded |
| Better document/test matching | Future explicit feature |
| SA1/SA2 agenda/workbook dialects | Configuration model ready; certify when real fixtures exist |
| Per-session delegated cgroups | Optional later; initial global supervisor limits + monitoring |
| Old `scas_test_framework` | Out of scope |
| Old Hub direct filesystem writes | Removed; replaced by role internal APIs |

## Cutover rule

A role's old service may be replaced only after its matrix rows pass on the
migrated state copy and rollback is documented. The Hub cuts over last. Old
state directories stay untouched until every role and the integrated Hub have
passed acceptance.
