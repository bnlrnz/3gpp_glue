# 3GPP Glue — Implementation Log

This file is maintained by the orchestrating agent only. Subagents must never
edit it. It is the resumable task graph and integration record.

## Environment notes

- Rust toolchain available via Nix store (the rustup shim's interpreter is
  missing). Use:
  `PATH=/nix/store/7ab7f0igrr7w2qj5j1kgfcql2xmzkrxg-rustc-wrapper-1.99.1/bin:/nix/store/qcvz2m54clyc8ay5p072yaks19wyq9hw-cargo-1.99.1/bin:/nix/store/v5jxqwd2fx77y1id0blk0bkiwq0jcdyd-rustfmt-1.99.1/bin:/nix/store/2b629451z90vqa2bj3hn3q54v298j7r4-clippy-1.99.1/bin:$PATH`
  (helper: `/tmp/opencode/rust-env.sh`, source it or prepend those dirs).
- Node/npm are on PATH (`node 22`/`npm 10` available via `/home/ben/.local/bin`).
- Nix is available; flake checks may need network for initial nixpkgs fetch.
- Legacy repositories under `/home/ben/Workspace/*` are read-only references.

## Baseline state (2026-12-21)

- Initial commit `fd8c3cc` contains README.md, SPEC.md, PARITY.md, ROADMAP.md.
- No implementation exists yet.
- Untracked `orchestrator-run.md` is the operator prompt; kept as reference,
  not part of product code.

## Phase 0 — Foundation and Hub shell (task graph)

Phase goal (ROADMAP.md §Phase 0): workspace, `glue` multi-role executable,
single config schema, role configs, NixOS module skeleton, state dirs,
SQLite/migration helper, operation/task runner with cross-process locks,
per-role event log, Hub cursor aggregation, public/internal Unix listener
split, operator auth/CSRF, shared Askama shell, static asset pipeline, offline
test harness. Exit gate: fmt/clippy/tests/TS typecheck-build/Nix flake check.

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| P0-01 | Workspace scaffold + config model/validation | Phase 0 / none | root Cargo.toml/.gitignore, crates/glue-core/src/{lib,config,error,paths}.rs, crates/glue-cli basic | config parse/validate table tests, workspace builds | done (integrated 63da30f; task commit 8338bca; fmt/test/clippy pass) |
| P0-02 | Core SQLite migration helper + atomic files + sidecar | Phase 0 / P0-01 | glue-core::{db,fs,sidecar,secret,text} | migration runner tests (WAL/FK/busy timeout, idempotent), atomic write, sidecar format, path containment | done (integrated 7b2dfcf; task commit 94e4ba8; fmt/test/clippy pass) |
| P0-03 | Operation/task runner, event log, cross-process locks | Phase 0 / P0-02 | glue-core::{ops,events,lock,task} | operation persistence/transitions, flock contention, interrupted-on-restart, event monotonic ids, failure/rerun tests | done (integrated 76aac4c; task commit 167e3a9; fmt/test/clippy pass; 64 glue-core tests) |
| P0-04 | Multi-role HTTP skeleton, listeners, auth/CSRF, shared shell | Phase 0 / P0-02 | glue-web (server, auth, views, assets), glue-cli composition, glue-core config additions | public/internal Unix listener separation, login/logout/CSRF/constant-time compare, healthz/status manifest, SSR shell tests | done (integrated fc55a74; task commit 7daeb31; fmt/test/clippy/npm checks pass) |
| P0-05 | Hub cursor aggregation + dummy operation + feed/SSE | Phase 0 / P0-03, P0-04 | glue-web hub routes/read model, glue-core event cursor | dummy operation via Hub internal API appears in aggregated feed; cursor durability/restart tests; SSE/poll endpoints | done (integrated 6711059; task commit f182342; fmt/test/clippy/npm checks pass; 10 new hub tests) |
| P0-06 | TypeScript asset pipeline + shared UI checks | Phase 0 / P0-04 (web scaffold can start after P0-01) | web/ (tsconfig, esbuild build, thin TS helper), glue-web embedded assets | `tsc --noEmit` + build pass; assets embedded in binary; tests | done (integrated fc8b257; task commit ff459a2; npm ci/typecheck/test/build pass; Rust embedding to be wired in P0-04) |
| P0-07 | Offline test harness + roles start/smoke tests | Phase 0 / P0-04, P0-05 | glue-cli integration tests, fixtures/temp state helpers | spawn each role with temp config, health/status; temp state cleanup; no external network | done (integrated 2607511; task commit 44a30d8; 5 process tests pass; supervisor /api/status fix; fmt/test/clippy/npm checks pass) |
| P0-08 | NixOS module skeleton + flake checks | Phase 0 / P0-04, P0-06 | flake.nix, nix/, Cargo build | `nix flake check` (or documented environment limitation), generated role configs unit checks | done (integrated 183b181; task commit bed7454; nix build/flake check/module-eval pass; orchestrator follow-up added hub.peers option + check assertion; daily timer remains disabled placeholder) |
| P0-GATE | Phase 0 exit gate | Phase 0 / all above | verification only | fmt, clippy -D warnings, cargo test --workspace, TS typecheck/build, nix flake check | done (2026-12-22: cargo fmt --check, cargo test --workspace, clippy -D warnings, npm typecheck/test/build, nix flake check all pass) |

### Phase 0 assumptions / notes

- Workspace crate names follow SPEC.md §3: `glue-core`, `glue-3gpp`,
  `glue-specs`, `glue-scas`, `glue-stats`, `glue-sa3`, `glue-meetings`,
  `glue-web`, `glue-cli`. Empty domain crates are created as needed when their
  phase starts; Phase 0 creates core, web, cli plus placeholder crates only if
  needed for the workspace layout.
- HTTP stack: axum + tokio + tower; templates via askama; SQLite via rusqlite
  bundled. Keep dependencies minimal.
- Public and internal listeners are separate: TCP/Unix configurable; internal
  exposes `/internal/v1/...` only; public never mounts internal routes.
- Auth: single operator token/password from config/env; session cookie
  HttpOnly; CSRF on all mutations; constant-time compare; secure cookie option.
- Static assets built under `web/` with esbuild + tsc; embedded in binary via
  generated/checked-in build output so runtime has no Node dependency.
- Tests must not access external network or require LibreOffice.

## Phase 1 — Shared 3GPP layer and Specs (task graph)

Phase goal (ROADMAP.md §Phase 1): absorb downloader and Spec Butler into
`glue-3gpp` / `glue-specs`: native FTP/HTTPS transport, filename/release
rules, workbook reader foundation, archive index/watch, title catalog, search,
fetch operations, status/manifest and compatible public API routes.
Legacy reference summary: `/home/ben/Workspace/3gpp_spec_butler`
(`spec_butler.py`, `spec_metadata.py`, `scripts/update_spec_titles.py`,
`scripts/sync_specs.py`, tests) and
`/home/ben/Workspace/3gpp_spec_downloader` (`spec_downloader.py`, tests).

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| P1-01 | Release/SpecRef/archive filename/version parsing rules | Phase 1 / P0-GATE | glue-3gpp::{release,filename}.rs + tests | P, G-SPEC parser tables (butler/downloader fixtures) | done (integrated 1c3a2d5; task commit f7d6ffb; fmt/test/clippy pass; 16 glue-3gpp tests) |
| P1-02 | Title catalog model/parser/merge/check + packaged seed | Phase 1 / P1-01 | glue-3gpp::catalog, seed JSON, tests | P, G-SPEC catalog/merge/HTML parser | done (integrated 93b4e4b; task commit 70d114a; fmt/test/clippy/npm pass; 16 catalog tests, 3814-entry seed) |
| P1-03 | Specs archive discovery/index entries (fallback/duplicate/latest/sort) | Phase 1 / P1-01, P1-02 | glue-specs::index | P, G-SPEC | done (integrated c9997f5; task commit 50ca6e5; follow-up 924188a preserved legacy doc->docx format field; fmt/test/clippy pass) |
| P1-04 | Specs search scoring/filter/ranking | Phase 1 / P1-03 | glue-specs::search | P, G-SPEC, I-SPEC | done (integrated 929e575; task commit aaf8ff5; fmt/test/clippy pass; deterministic fuzzy approximation documented) |
| P1-05 | Specs index scanner/watcher/status + atomic snapshot | Phase 1 / P1-03, P1-04 | glue-specs::{store,watcher} | I-SPEC, P | done (integrated 4f14805; task commit 4e4c0bc; fmt/test/clippy pass; 13 new store/watcher tests; missing-dir retains snapshot/error assumption logged) |
| P1-06 | Shared native FTP/HTTPS transport (retries/limits/temp/atomic/hash) | Phase 1 / P0-GATE | glue-3gpp::transport + offline fake FTP/HTTP tests | I-SPEC, M-network (live gate not runnable offline; record) | done (integrated 4260e3c; task commit 34b61ff; 16 offline fake FTP/HTTP tests; fmt/test/clippy/nix build pass; live connectivity gate not run offline) |
| P1-07 | Downloader selection/document list/PDF source discovery | Phase 1 / P1-01 | glue-3gpp::downloader::{select,list,pdf_source} | P, G-SPEC | done (integrated 58a64a9; task commit cbac4b8; 17 downloader tests; fmt/test/clippy pass) |
| P1-08 | Archive preparation pipeline (safe ZIP, converter boundary, jobs) | Phase 1 / P1-06, P1-07 | glue-3gpp::downloader::{archive,convert,jobs} | G-SPEC, I-SPEC | done (integrated 06e23ee; task commit 17e0067; 27 new archive/convert/jobs tests; fmt/test/clippy/nix build pass) |
| P1-09 | Specs fetch/sync operations + one-run lock/status | Phase 1 / P1-05..08, P0-03 | glue-specs::{fetch,sync} | I-SPEC, I-TASK | done (integrated 37b9438; task commit 96b440c; 16 new fetch/sync tests; fmt/test/clippy pass) |
| P1-10 | Specs settings/env compatibility + role service assembly | Phase 1 / P0-04, P1-05, P1-09 | glue-specs::config, glue-web/cli role wiring | I-SPEC (env equivalence) | done (integrated 5dffbc7; task commit a2d5ad6; 28 new env/runtime tests; fmt/test/clippy pass) |
| P1-11 | Specs public HTTP compatibility routes + UI + static serving | Phase 1 / P1-10, P0-06 | glue-web specs routes/templates, glue-cli | I-SPEC | done (integrated 6112c90; task commit b5a6d3b; 9 new Specs HTTP/UI/static/fetch tests; fmt/test/clippy/npm pass) |
| P1-12 | Specs golden replay + 50k search/memory benchmark + parity links | Phase 1 / P1-01..11 | fixtures/, benches/tests, PARITY notes | G-SPEC, B | done (integrated 551804a; task commit fddc8a7; goldens replay + 50k benchmark baseline p95 69-196ms/release peak RSS ~60MiB; docs/parity/SPECS.md coverage) |
| P1-GATE | Phase 1 exit gate | Phase 1 / all above | verification only | P, G-SPEC, I-SPEC, B, fmt/clippy/tests/TS/nix; lftp connectivity gate documented as not run (offline) | done (2026-12-22: fmt, tests, clippy, TS checks, nix flake check pass; flake fileset fixed to include fixtures; benchmark recorded; live-network/M-network, live catalog CLI, real soffice/browser checks remain manual/not run per docs/parity/SPECS.md) |

Phase 1 assumptions recorded from legacy exploration:
- Preserve exact legacy filename/version quirks where tests specify them
  (digits 1-9 as releases, a-k letters only, malformed 3-char hex release
  fallback, `doc_digits` includes multipart digits, latest marking for
  unversioned conforming groups, unparsed entries last with key `~`).
- Catalog parse error retains prior catalog and sets `catalog.error` without
  degrading `/healthz`; catalog-only mtime change triggers index rebuild.
- `/api/search` and `/api/specs` identical; `/filter` aliases differ
  (GET `search_input`, POST `search_term`); invalid release means all;
  booleans accept `{1,true,yes,on}` case-insensitively; `/api/search` total is
  whole-index count; query truncated to 200 chars.
- Native FTP/HTTPS transport default; lftp fallback adapter only if a real
  connectivity gate requires it (not runnable in offline runs; record).
- ZIP handling hardened (path containment, size/compression limits) per SPEC
  §7 as an intentional safety fix; `soffice` fixed argv with timeout and
  injectable/fake converter in CI; `.doc` covered by manual/non-CI checks.
- Packaged seed catalog is public 3GPP-derived data from
  `3gpp_spec_butler/data/spec_titles.json`; include provenance note.
- Legacy fetch 409 body quirk and other exact quirks will be documented in
  P1-09/P1-11 if normalized or preserved.

## Phase 2 — SCAS read path and parser spikes (task graph)

Phase goal (ROADMAP.md §Phase 2): port SCAS read-only viewer against existing
`scas.db` (release matrix, editions, tests, search, compare/diff, exports, AIS
views, updates, health, public routes) and resolve two mandatory spikes
(DOCX/PDF IR adapters + chart/GIF rendering stack).

Legacy references: `/home/ben/Workspace/scas_browser` (`scas_browser.py`,
`templates/`, tests) and `/home/ben/Workspace/scas_doc_processor` (`text_extr.py`,
`ais_extractor.py`, `nesas_report.py`, tests). Current schema: `doc(doc_id PK,
doc_number, nf_name, release, mid_v, min_v)`, `test(test_id PK, section_nr,
section_title, threat_refs, test_name, req_name, req_ref, req_desc, purpose,
pre_conditions, exec_steps, exp_results, evidence_form)`, `test_to_doc(doc_id,
test_id)`; optional AIS tables `ais_doc`, `ais_refinement`,
`ais_refinement_field`, `ais_refinement_span`, `ais_refinement_link`.

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| S2-01 | SCAS read-only DB layer, capability detection, models/helpers, status snapshot | Phase 2 / P1-GATE | glue-scas::{db,models,status}.rs | P, G-SCAS, I-MANIFEST | done (integrated e080c3b; task commit 5b066ad; 18 tests; fmt/test/clippy pass; ETXTBSY converter retry fix ac108bf) |
| S2-02 | Synthetic SCAS fixture DB corpus + golden replay harness | Phase 2 / S2-01 | fixtures/scas/, glue-scas tests | G-SCAS | done (integrated ce908a5; task commit f88516c; fixtures/scas dataset + expected_read_model golden; fmt/test/clippy pass) |
| S2-03 | Release matrix + family/document read models | Phase 2 / S2-01 | glue-scas::matrix | G-SCAS, I-SCAS | done (integrated 32dcdf4; task commit c9dd575; 9 matrix tests; fmt/test/clippy pass) |
| S2-04 | Edition/tests, version chain, Markdown/reference rendering | Phase 2 / S2-01 | glue-scas::tests, render | P, G-SCAS | done (integrated 33186e1; task commit 5c77cf6; 21 render/edition tests; fmt/test/clippy pass) |
| S2-05 | SCAS search read model | Phase 2 / S2-01 | glue-scas::search | G-SCAS, I-SCAS | done (integrated af9db94; task commit 33ed137; 11 search tests; fmt/test/clippy pass) |
| S2-06 | Compare/diff engine (pairing, diff opcodes, anchors, visibility) | Phase 2 / S2-04 | glue-scas::compare | P, G-SCAS, I-SCAS | done (integrated bc3d310; task commit a823a38; 17 compare tests incl. SequenceMatcher parity; fmt/test/clippy pass) |
| S2-07 | Document and comparison exports CSV/JSON/Markdown | Phase 2 / S2-04, S2-06 | glue-scas::export | G-SCAS, I-SCAS | done (integrated a447a18; task commit dae675d; 13 export tests incl. exact CSV/JSON/Markdown parity; fmt/test/clippy pass) |
| S2-08 | AIS refinement/field/span/link query + attachment model | Phase 2 / S2-01 | glue-scas::ais | P, G-SCAS, I-SCAS | done (integrated 0952170; task commit 8e91b01; 17 AIS tests; fmt/test/clippy pass) |
| S2-09 | Updates log + SCAS status/health manifest helpers | Phase 2 / S2-01 | glue-scas::{updates,status} | I-MANIFEST | done (integrated a6c709a; task commit 5296a3b; 11 updates/status tests; fmt/test/clippy pass) |
| S2-10 | SCAS public HTTP routes, Askama views, static assets + role wiring | Phase 2 / S2-03..09, P0-04 | glue-web scas routes/templates, glue-cli | I-SCAS, I-MANIFEST, G-SCAS | done (integrated f17247e; task commit e0adaae; 13 SCAS route tests; legacy roots + aliases; degraded health tests updated; fmt/test/clippy/npm pass) |
| S2-11 | Spike: DOCX/PDF structured IR adapters + soffice boundary decision | Phase 2 / S2-02 | spike fixtures/module + decision note | P, G-SCAS, M-doc | done (integrated 6a5a412; task commit 4b1ac72; DOCX quick-xml + pure-Rust lopdf PDF IR + fixed-argv docx boundary; fixtures/goldens; docs/decisions/DOC_IR.md; fmt/test/clippy/nix build pass) |
| S2-12 | Spike: chart/GIF rendering stack + bundled font + sidecar/dimension check | Phase 2 / P1-GATE | spike module/decision note | B, M (future G-STATS) | done (integrated 3f2bd8a; task commit 67687a4; plotters+gif+png+DejaVuSans bundled; 13 tests; release bench PNG 1440x840 ~13ms/GIF 720x420 ~20ms peak ~31MiB; docs/decisions/CHART_RENDERING.md) |
| S2-GATE | Phase 2 exit gate | Phase 2 / all above | verification only | G-SCAS, I-SCAS, spikes resolved, fmt/clippy/tests/TS/nix; M-doc/M on real state documented as not run | done (2026-12-22: cargo fmt --check, cargo test --workspace, clippy -D warnings, TS typecheck/test/build, nix flake check pass; docs/parity/SCAS.md records coverage and manual gaps; M-doc/M-real/M-network/M-web remain not run) |

Phase 2 assumptions recorded from legacy exploration:
- Preserve legacy root routes (`/<doc_num>`, `/<doc_num>/<doc_id>`,
  `/<doc_num>/<doc_id1>/<doc_id2>`, `/compare/<doc_num>`, `/search`,
  `/updates`) as compatibility contract; `/doc/<num>` / `/scas/<doc>` in SPEC
  may be additive aliases/redirects decided in S2-10.
- DB text fields rendered as trusted Markdown/HTML in legacy; S2-04/S2-10 must
  pin rendering/goldens and avoid silent sanitization drift, while escaping
  update log lines and using shared shell. No schema changes/migrations in
  read path; `glue_scas_meta` only if needed later.
- AIS absent/partial tables tolerated; `ais_refinements` status count counts all
  rows across versions; UI uses latest AIS version selection rules.
- Legacy quirk: DB column `evidence_form` vs browser model `evidence_for`;
  exports keep per-interface names. Compare export always excludes unchanged
  and ignores `only_changed`/`ais_only` visibility filters.
- `release < 17` collapses to "Other" column; latest cell is lexicographically
  last `doc_id`; pairing is greedy by rank with test_name all-or-nothing.
- `${STATIC}`/config paths defaults: canonical `state_dir/scas.db`,
  `state_dir/update.log`, `state_dir/reports` unless ScasConfig overrides.
- Real `scas.db`/update.log in legacy repos are untracked generated data; use
  only synthetic/minimized fixtures in committed goldens.

## Phase 3 — SCAS ingestion and reports (task graph)

Phase goal (ROADMAP.md §Phase 3): port ZIP processing, `.doc` conversion
boundary, DOCX/PDF IR ingestion, ETSI ingest, AIS extraction/linking,
Verzeichnisse/NESAS report and `ais_report_update` operation. Implement atomic
temp-DB rebuild/validate/backup, SCAS control DB/events, Hub AIS report page
and Run action.

Legacy references: `/home/ben/Workspace/scas_doc_processor`
(`zip2database.py`, `text_extr.py`, `etsi_ingest.py`, `ais_extractor.py`,
`nesas_report.py`, `ais_report_update.py`, `tests/`).

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| S3-01 | IR-based SCAS document parser (text_extr.SCAS_Parser semantics) | Phase 3 / S2-11 | glue-scas::parser + tests | G-SCAS, P | done (integrated 4a2c38b; task commit 924998e; 12 parser tests; fmt/test/clippy pass; legacy differential-checked 28 cases) |
| S3-02 | SCAS DB schema/writer, doc metadata, append-only skip/refresh + MD5 test ids | Phase 3 / S3-01 | glue-scas::ingest + tests | G-SCAS | done (integrated 204bc41; task commit 9859c9b; 15 ingest tests; fmt/test/clippy pass) |
| S3-03 | SCAS debug table/test-stub/overview/details/AIS exports | Phase 3 / S3-01 | glue-scas::tables + tests | G-SCAS (debug exports) | done (integrated fb634d6; task commit 55ef6b1; 12 table/stub tests; fmt/test/clippy pass) |
| S3-04 | SCAS ZIP/document ingestion pipeline (safe ZIP, selection, draft rename, `.doc` boundary, -d/-f) | Phase 3 / S3-01, S3-02, S2-11 | glue-scas::zip_ingest + tests | P, G-SCAS, M-doc | done (integrated 41d798c; task commit fc06fff; 7 zip ingest tests; fmt/test/clippy pass) |
| S3-05 | Atomic SCAS temp-DB rebuild/validate/backup + SCAS control DB/ops/events | Phase 3 / S3-02, P0-03 | glue-scas::{rebuild,control} + tests | I-TASK | done (integrated 565c43e; task commit 6da1c21; 18 rebuild/control tests; fmt/test/clippy pass) |
| S3-06 | ETSI NFV-SEC 028–031 ingest (version listing, metadata, IR parsing, append) | Phase 3 / S3-02, S2-11 | glue-scas::etsi + tests | G-SCAS, M-network | done (integrated b07694c; task commit 72f1939; 15 ETSI tests; fmt/test/clippy pass) |
| S3-07 | AIS N2 PDF extraction, field/span model, DB store and baseline test linking | Phase 3 / S2-08, S2-11 | glue-scas::ais_ingest + tests | G-SCAS | done (integrated 73c30b1 + fmt fix; task commit 1a6e079; 13 AIS tests; fmt/test/clippy pass) |
| S3-08 | Verzeichnisse loaders (PDF/CSV/JSON) + NESAS report core, comparisons, AIS impact, Markdown/JSON with injected lookup/one-shot seams | Phase 3 / S2-06..08, S3-07 | glue-scas::nesas + tests | G-SCAS | done (integrated d484441; task commit 92f1d64; 26 nesas tests; fmt/test/clippy pass; byte-identical on synthetic legacy diff) |
| S3-09 | Latest-version lookup (3GPP archive/ETSI deliver, injectable fetch) + one-shot non-DB diff/change-history implementation | Phase 3 / S3-08, P1-06 | glue-scas::nesas_lookup + tests | G-SCAS, M-network | done (integrated 8bc0f5b; task commit c2ff1b7; 23 lookup/oneshot tests; fmt/test/clippy pass; M-network not run) |
| S3-10 | `ais_report_update` + SCAS ingest/update typed operations, control-log output, CLI | Phase 3 / S3-04..09, S3-05 | glue-scas::operations, glue-cli, glue-core config | G-SCAS, I-TASK | done (integrated a817d8c; task commit 2887d37; 22 operation tests + 8 CLI tests; fmt/test/clippy pass) |
| S3-11 | SCAS internal API + Hub AIS report page (refinement table, verdict filter/sort, CSV, Markdown TOC/download, Run) + role wiring | Phase 3 / S3-10, S3-05, P0-04 | glue-web scas/hub routes/templates, glue-cli | I-SCAS, I-ARTIFACT, G-SCAS | done (integrated e6a379f; task commit f8d780e; SCAS internal + Hub AIS tests; fmt/clippy/tests/TS pass) |
| S3-12 | Phase 3 goldens, parity doc, 300 MiB heavy-operation benchmark, exit gate | Phase 3 / all above | fixtures/scas, docs/parity/SCAS.md, benches/tests | G-SCAS, B, gate | done (integrated 9bb74ca; task commit 3a0446a; 3 golden replay tests; benchmark peak 17.76 MiB vs 300 MiB target; fmt/clippy/tests/TS/nix flake check/build pass) |
| S3-GATE | Phase 3 exit gate | Phase 3 / all above | verification only | G-SCAS, I-TASK, I-ARTIFACT, B, fmt/clippy/tests/TS/nix | done (2026-12-22: fmt, clippy -D warnings, workspace tests, TS typecheck/test/build, nix flake check, nix build pass; docs/parity/SCAS.md records manual M-doc/M-network/M/real-state gaps not run) |

### Phase 3 assumptions / notes

- Legacy parser fixtures are synthetic; real M-doc checks remain manual and
  are not run in this offline session. Legacy PDF/DOCX adapters (S2-11) feed
  the parser through the structured IR, not Markdown.
- Test ids preserve the legacy MD5-over-concatenated-fields encoding; doc
  metadata follows `DatabaseBuilder._doc_metadata` (NF name map, release
  letter/dotted version rules), including append-only skip of existing docs
  with metadata refresh.
- AIS/ETSI/report goldens are generated from synthetic fixtures committed
  under `fixtures/scas/`; no real BSI/Verzeichnisse/AIS PDFs are committed.
- Network lookups (3GPP archive FTP, ETSI deliver) use injectable/fake local
  fixtures in tests; live M-network checks are recorded as not run.

## Phase 4 — Stats and Analytics (task graph)

Phase goal (ROADMAP.md §Phase 4): port portal fetch/normalize/resolve,
analytics/series/graph, all contribution charts, SA3 TDoc charts and
animations, sidecars, recipe options and run/import management into
`glue-stats`; implement loopback Stats role and Hub Analytics gallery/artifact
streaming; apply intentional uniform clean revision filtering for
`delegate`/`coop` with regenerated expected-change goldens.

Legacy references: `/home/ben/Workspace/3gpp_stats` (`stats.py`,
`gppstats/`, `gpp_stats/`, `config/labels.yaml`, `gpp_stats/resolve/seed.csv`,
`data/legacy_companies_mapped.csv`, `meetings.toml`, `tests/`). Existing Rust
piece: `glue-stats::render` (Phase 2 S2-12 spike, DejaVu font, plotters/gif/png,
sidecar helpers) and `glue-core::sidecar`.

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| P4-01 | Shared tolerant `.xlsx` workbook reader (`calamine`) | Phase 4 / P3-GATE | glue-3gpp::workbook + tests/fixtures | P, G-STATS/G-SA3 | done (integrated 3fbee97; task commit 64a89d4; 5 workbook tests; fmt/test/clippy pass) |
| P4-02 | Stats canonical DB schema/migrations, snapshots/fetch log helpers, settings/paths | Phase 4 / P3-GATE | glue-stats::{db,schema,snapshots,settings}, glue-core config if needed | G-STATS, I-ARTIFACT | done (integrated 2db39d9; task commit 21401c8; 21 new Stats tests; fmt/test/clippy pass) |
| P4-03 | Stats policy assets + resolution pipeline (country policy, v0/v1, review workflow) | Phase 4 / P4-02 | glue-stats::{policy,resolve} + assets + tests | P, G-STATS | done (integrated d2b7942; task commit 4f13fc8; 16 resolve tests; fmt/test/clippy pass) |
| P4-04 | Stats source splitting/classification bridge (`split_sources`, institution/company key) | Phase 4 / P4-03 | glue-stats::resolve::source_bridge + tests | P, G-STATS | done (integrated 08254d8; task commit 324b29e; 33 source_bridge tests; fmt/test/clippy pass) |
| P4-05 | Portal client/pagination + immutable snapshots/fetch log (offline fakes) | Phase 4 / P4-02 | glue-stats::fetch + tests | G-STATS, M-network | done (integrated e4d0fdf; task commit 5d72470; 19 fetch tests; fmt/test/clippy pass; M-network not run) |
| P4-06 | Stats normalize/ingest snapshots -> canonical facts tables + atomic rebuild | Phase 4 / P4-02, P4-03 | glue-stats::ingest + tests | G-STATS | done (integrated b82c85c; task commit d2d79d1; 9 ingest tests; fmt/test/clippy pass; differential vs legacy canonical tables on local cache matched) |
| P4-07 | SA3 registry/selectors/workbook metrics incl uniform clean delegate/coop | Phase 4 / P4-01 | glue-stats::sa3::{meetings,selectors,metrics} + tests | P, G-STATS-EXPECTED-CHANGE | done (integrated 6be85d0; task commit c989618; 28 SA3 metric tests; fmt/test/clippy pass; 54 differential checks vs legacy on 27 local workbooks, 0 mismatches) |
| P4-08 | Renderer extensions: overlay positive series, per-frame order/scale, options, legacy sidecar builder | Phase 4 / S2-12 | glue-stats::render + tests | G-STATS | done (integrated 835a33a; task commit c7e5bb5; 8 render_ext tests; fmt/test/clippy pass) |
| P4-09 | Deterministic drawing primitives (horizontal bars, pies, lines, scatter, heatmaps) | Phase 4 / S2-12 | glue-stats::render primitives + tests | G-STATS, B | done (integrated 0883b8e; task commit 9b730a5; 19 primitive tests; fmt/test/clippy pass) |
| P4-10 | SA3 static charts + single/all/plot recipes, descriptions, filenames/sidecars | Phase 4 / P4-07, P4-08 | glue-stats::sa3::static_charts/recipes/descriptions + tests | G-STATS, G-STATS-EXPECTED-CHANGE | done (integrated 022b0b2; task commit a1b73f6; 9 sa3_static tests; fmt/test/clippy pass) |
| P4-11 | SA3 animations (frames/prepare/top/min/fold/sort/scale/timing/GIF + sidecar) | Phase 4 / P4-08, P4-10 | glue-stats::sa3::animation + tests | G-STATS, G-STATS-EXPECTED-CHANGE | done (integrated dd98ef3; task commit 084c5ca; 13 sa3_animation tests; fmt/test/clippy pass) |
| P4-12 | Attendance/country analytics + series/HHI/newcomers/churn/graph builders | Phase 4 / P4-02, P4-03 | glue-stats::analytics::{aggregates,series,graph} + tests | G-STATS | done (integrated 1b004fa; task commit 318b84f; 14 analytics tests; fmt/test/clippy pass) |
| P4-13 | Contribution analytics (host/negative host/all-groups/by-year/gov/portfolio/cooperation/lifecycle) | Phase 4 / P4-04, P4-07, P4-12 | glue-stats::analytics::contributions + tests | G-STATS | done (integrated bf0c0ed; task commit 449b093; 28 contribution analytics tests; fmt/test/clippy pass) |
| P4-14 | Attendance chart renderers (6 classes) + sidecars | Phase 4 / P4-09, P4-12 | glue-stats::render::attendance + tests | G-STATS | done (integrated bd222b6; task commit d7ee947; 8 attendance render tests; fmt/test/clippy pass) |
| P4-15 | Contribution chart renderers (22 classes) + sidecars | Phase 4 / P4-09, P4-13 | glue-stats::render::contributions + tests | G-STATS | done (integrated eaa28e5; task commit eb710dd; 13 renderer tests; full workspace fmt/test/clippy/TS pass) |
| P4-16a | Stats control DB, run manifest/artifact store, visible bundle ZIP, import/prune, ops/events | Phase 4 / P4-02 | glue-stats::{control,runs,artifacts} + tests | I-ARTIFACT, G-STATS | done (integrated 70a47ae; task commit e490b1e; 15 run-store tests + full workspace fmt/test/clippy/TS pass; integration fix fixed multibyte sidecar candidate scan) |
| P4-16b | Stats recipe-to-run executor wiring all chart/analytics renderers into immutable runs | Phase 4 / P4-15, P4-16a | glue-stats::recipes/runs executor + tests | I-ARTIFACT, G-STATS | done (integrated 2c0792f; task commit cd21aa5; 9 recipe tests; full workspace fmt/test/clippy pass) |
| P4-17a | Stats runtime/service facade, typed operations, locks/events, status manifest | Phase 4 / P4-05, P4-06, P4-16a, P4-16b | glue-stats::{runtime,operations,status} + tests | I-ARTIFACT, I-TASK, I-MANIFEST | done (integrated fd2bda3; task commit 27f454f; 10 runtime tests; full workspace fmt/test/clippy pass) |
| P4-17b | `glue stats` CLI subcommands over the Stats runtime | Phase 4 / P4-17a | glue-cli stats dispatch + tests | I-ARTIFACT, I-TASK | done (integrated b2eedd3; task commit ddf3b18; 14 unit + 9 stats CLI tests; full workspace fmt/test/clippy pass; orchestrator normalized glue-stats to workspace dependency) |
| P4-18 | Stats internal API (`/internal/v1/stats/...`) + artifact streaming + AppState wiring | Phase 4 / P4-17a | glue-web stats routes/state + tests | I-ARTIFACT, I-MANIFEST | done (integrated 03ffbf1; task commit 0231c51; 6 stats API tests; full workspace fmt/test/clippy/TS pass; orchestrator normalized glue-stats workspace dependency) |
| P4-19 | Hub Analytics gallery (recipes, runs, manifests, downloads, visible ZIP, live status, Run) | Phase 4 / P4-18 | glue-web hub analytics routes/templates + tests | I-ARTIFACT, G-STATS | done (integrated 4618180; task commit 7f85218; 5 analytics tests; full workspace fmt/test/clippy/TS pass) |
| P4-20a | Nix Stats config/fetch timer + flake assertions/process checks | Phase 4 / P4-18 | nix/module.nix, flake.nix, tests | M-nix, I-ARTIFACT | done (integrated 2ef7c45; task commit 75825a2; cargo test/clippy glue-cli + nix module-eval build + flake check --offline --no-build pass; full nix flake check build blocked offline by uncached cargo-vendor-dir fetch) |
| P4-20b | Phase 4 goldens/parity docs/render benchmark/exit gate | Phase 4 / P4-01..19, P4-20a | fixtures/stats, docs/parity/STATS.md, tests, benches | G-STATS, G-STATS-EXPECTED-CHANGE, B, gate | done (integrated be2776b; task commit cbd2d2e; 6 golden tests + expected-change fixture; bench idle 7.93 MiB/heavy peak 12.68 MiB; docs/parity/STATS.md; full workspace fmt/test/clippy/TS + nix flake check offline pass) |
| P4-GATE | Phase 4 exit gate | Phase 4 / all above | verification only | fmt, clippy -D warnings, workspace tests, TS typecheck/test/build, nix flake check offline, benchmark | done (2026-12-22: all checks pass; full `nix flake check --offline` also passed in P4-20b session; manual M-network/M-real/visual/NixOS staging checks remain not run and documented in docs/parity/STATS.md) |

### Phase 4 assumptions / notes

- Intentional change: all `clean` variants exclude revised TDocs including
  `delegate` and `coop`; `unclean` includes them. Legacy current Python has no
  revision/source filtering for delegate and no revision filtering for coop;
  new goldens must record the difference under G-STATS-EXPECTED-CHANGE.
- All Stats fixtures/goldens will be synthetic (workbooks, portal JSON,
  labels/seed-derived policies); no local `cache/`, generated DB, workbooks or
  private portal data are committed. Network tests use fake portal/HTTP clients.
- Reuse pure Rust renderer decision from S2-12; legacy sidecar order/formatting
  and intentional numeric parity rules are pinned per chart class.
- M-network/M-real/visual spot checks remain manual and are not run offline.

## Phase 5 — SA3 Document Manager and MCP (task graph)

Phase goal (ROADMAP.md §Phase 5): port FTP meeting listing/index cache, filter
AST (legacy syntax), structured builder + advanced mode, contribution tables,
document downloads, public API routes and web UI; implement `glue mcp` stdio and
optional loopback HTTP with real `meetings`, `table`, `search`, `fetch`.

Legacy references: `/home/ben/Workspace/sa3_document_manager`
(`sa3_document_manager.py`, `sa3_document_manager_api.py`,
`sa3_document_manager_mcp_server.py`, `sa3_document_manager_gui.py`,
`tests/test_status.py`). Existing Rust pieces: `glue-3gpp::workbook`,
`glue-3gpp::transport`, `glue-core::{config,fs,paths,lock,ops,events,task}`,
`glue-web` role/auth/shell infrastructure. `glue-sa3` is currently empty.

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| S5-01 | SA3 config/paths/models/status types | Phase 5 / P4-GATE | glue-core Sa3Config additions, glue-sa3::{config,model,status,paths} | P, I-SA3, I-MANIFEST | done (integrated bae9dab; task commit 2f86bfb; 13 foundation tests + 68 glue-core tests; full workspace fmt/test/clippy pass) |
| S5-02 | Meeting archive listing + cache + selection + URL derivation | Phase 5 / S5-01 | glue-sa3::meetings (uses glue-3gpp::transport, fake FTP tests) | I-SA3, M-network | done (integrated fa69d38; task commit 910fee0; 14 meeting tests; fmt/test/clippy pass; M-network not run) |
| S5-03 | SA3 index workbook dialect/loading, Spec repair, filter options extraction | Phase 5 / S5-01 | glue-sa3::{workbook,index} | P, G-SA3 | done (integrated be42bd8; task commit 96f87d5; 8 workbook/filter-option tests; fmt/test/clippy pass) |
| S5-04 | Index composition cache + manifest, conditional download, manual upload/selection | Phase 5 / S5-01..03 | glue-sa3::index_cache | I-SA3, G-SA3 | done (integrated 12e8d68; task commit f7d262d; 13 index cache tests; fmt/test/clippy pass) |
| S5-05 | Filter AST + legacy parser (quoted keywords, boolean/simple/fallback/OR) + structured builder | Phase 5 / S5-01 | glue-sa3::filter::{ast,parse,builder} | P, G-SA3 | done (integrated e094ec5; task commit 4095380; 18 filter parser/builder tests; fmt/test/clippy pass) |
| S5-06 | Filter evaluator + filter options JSON/order | Phase 5 / S5-03, S5-05 | glue-sa3::filter::{eval,options} | P, G-SA3 | done (integrated 2f9203a; task commit 9efb703; 9 evaluator tests; fmt/test/clippy pass) |
| S5-07 | Contribution tables own/others/company/all, sorting, Markdown export | Phase 5 / S5-03 | glue-sa3::table | G-SA3 | done (integrated 57682f4; task commit 09fa945; 14 table/Markdown tests; fmt/test/clippy pass) |
| S5-08 | Document download selection/plan/execution with extension precedence and safety | Phase 5 / S5-02, S5-03 | glue-sa3::downloads | I-SA3 | done (integrated c726335; task commit 1c31afe; 12 download tests; fmt/test/clippy pass; M-network not run) |
| S5-09 | SA3 runtime/service facade + typed operations/status manifest/locks | Phase 5 / S5-02..08 | glue-sa3::{runtime,operations,status} | I-SA3, I-TASK, I-MANIFEST | done (integrated 9545eb8; task commit 5dc6c93; 11 runtime tests; fmt/test/clippy pass) |
| S5-10 | Public legacy compatibility routes `/health`, `/api/status`, `/meetings`, `/filter_options`, `/table`, `/webui`, `/` | Phase 5 / S5-09 | glue-web sa3 routes/state/routes, glue-cli | I-SA3, I-MANIFEST | done (integrated 2b5ebee; task commit d65ebb4; 7 SA3 route tests; fmt/test/clippy/TS pass; orchestrator normalized glue-sa3 workspace dep and updated process test legacy SA3 manifest check) |
| S5-11 | Typed `/api/v1` + internal API + OpenAPI JSON | Phase 5 / S5-09, S5-10 | glue-web sa3_api, routes, glue-sa3 api types | I-SA3, I-MANIFEST, I-OPENAPI | done (integrated a16aefb; task commit 8a3ddae; 10 SA3 API tests; fmt/test/clippy pass) |
| S5-12 | SA3 web UI SSR (meeting select/upload, structured + advanced filter, tables, download selection, status) | Phase 5 / S5-05..08, S5-10 | glue-web sa3 templates/routes, templates.rs | I-SA3, M | done (integrated 504ceeb; task commit e726d87; 5 new UI tests; fmt/test/clippy pass) |
| S5-13 | SA3 progressive-enhancement TS island + focused TS tests | Phase 5 / S5-12 | web/src, web/tests, web/dist | I-SA3, frontend | done (integrated 9fe8a23; task commit 1598842; 23 TS tests; typecheck/test/build + glue-web tests pass; orchestrator to raise server row capacity to match TS 8-row builder) |
| S5-14 | MCP protocol/transport core in `glue mcp` (stdio default, loopback-only `--http 127.0.0.1:5555`) | Phase 5 / S5-01, S5-09 | glue-sa3::mcp, glue-cli mcp, CLI args | I-MCP | done (integrated b7a2e80; task commit 874e3c1; 9 protocol + 5 CLI tests; fmt/test/clippy pass; orchestrator normalized glue-sa3 workspace dep) |
| S5-15 | MCP tools over real typed operations (`meetings`, `table`, `search`, `fetch`) | Phase 5 / S5-09, S5-14 (OpenAPI schema cross-check in S5-17) | glue-sa3::mcp::tools / glue-cli | I-MCP | done (integrated 529c6d6; task commit 23b6dd2; 5 library + 2 CLI tool tests; fmt/test/clippy pass) |
| S5-16 | Nix SA3 config + process tests + docs (retire Tkinter/dummy MCP references) | Phase 5 / S5-01, S5-10, S5-14 | nix/module.nix, flake.nix, glue-cli tests, docs | M-nix, I-MCP, I-SA3 | done (integrated cd5722a; task commit f02003c; cargo test/clippy glue-cli + nix module-eval build + flake check offline no-build/full offline pass; SA3 process test added) |
| S5-17 | Phase 5 fixtures/goldens/parity docs/benchmark/exit gate | Phase 5 / S5-01..16 | fixtures/sa3, tests, docs/parity/SA3.md | P, G-SA3, I-SA3, I-MCP, B, M, gate | done (integrated e718302; task commit b9abf0c; 7 golden tests + 8-row builder test; bench baseline 3.93 MiB/heavy peak 71.23 MiB; docs/parity/SA3.md; full fmt/test/clippy/TS/nix offline pass) |
| S5-GATE | Phase 5 exit gate | Phase 5 / all above | verification only | fmt, clippy, tests, TS, offline Nix, goldens, benchmark | done (2026-12-22: cargo fmt --check, cargo test --workspace, cargo clippy -D warnings, web typecheck/test/build, nix module-eval + flake check offline all pass; M-network/M/real-index/browser/staging checks remain not run per docs/parity/SA3.md) |

### Phase 5 planning notes / assumptions to resolve

- Legacy references are read-only; use synthetic `.xlsx`/FTP fixtures only. Do
  not copy legacy `meeting_index_TSGS3_*.xlsx` or real downloaded archives.
- Public `/api/status` legacy exact shape vs generic role manifest: decide in
  S5-10 (preserve legacy shape on public `/api/status`; keep generic manifest
  on `/internal/v1` and `/api/v1`, or document an additive compatibility
  exception) and keep process tests aligned.
- Preserve legacy filter semantics for parity (left-to-right boolean without
  precedence, naive operator detection, fallback chain incl. the simple OR
  fallback quirks); structured builder emits the same AST. Log any intentional
  divergence explicitly in P/G-SA3.
- Decide stateless per-request API vs locked last-selected compatibility state;
  keep cross-process locks for mutations and downloads.
- MCP `search`/`fetch` must call real typed operations; define their exact
  result schemas in S5-15 and retire dummy `example.org` responses.
- Generated Markdown timestamp must be deterministic via injected clock for
  goldens; web display uses local 24h timestamps per SPEC §8.2.
- Source splitting/company semantics: retain legacy SA3 substring/comma behavior
  for parity unless explicitly moved to shared glue-3gpp helpers in a
  documented task.

## Phase 6 — Mirko single-session parity (task graph)

Phase goal (ROADMAP.md §Phase 6): port Mirko domain in `glue-meetings`:
portable folder/config migration, content-addressed blobs/lazy fetch/mirror,
native transport, adaptive sync, agenda HTML/Excel ingest, filename hints,
mail subject/thread/mentions, append-only assertions/conflicts/projections,
notes/actions/status/hidden/notifications, manual links, export/finalize,
API/SSE and OpenAPI, Rust lineage/filter/layout with thin TS SVG island;
generic four-part session policy with SA3 equivalence and SA2 lexical fixtures.
Supervisor/central mail/dynamic gateway belong to Phase 7.

Legacy references: `/home/ben/Workspace/mirko`
(`mirko/{config,meeting_folder,db,migrations,blob_store,manifest,sync,worker,
scheduler,ftp,repository,export,api}.py`, `mirko/ingest/*`, `frontend/src/*`,
`tests/*`). Existing Rust pieces: `glue-core::{db,fs,paths,lock,ops,events,
task}`, `glue-3gpp::{transport,workbook}`, `glue-web` auth/shell/SSE,
`web/src` helpers. `glue-meetings` is currently a placeholder.

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| S6-01 | Four-part session policy model, templates SA3/SA2/SA1, legacy v1 synthesis | Phase 6 / P5-GATE | glue-meetings::policy | P, G-MIRKO | done (integrated 0aea2f3; task commit da61cb5; 19 policy tests; fmt/test/clippy pass) |
| S6-02 | v1 meeting.json parse/validate/serialize, folder layout/open/create, atomic 0600, unknown-key preservation | Phase 6 / S6-01 | glue-meetings::{config,folder} | P, G-MIRKO | done (integrated c137369; task commit dfda220; 32 config + 28 folder tests; fmt/test/clippy pass) |
| S6-03 | Embedded Mirko schema/migrations and legacy schema_migration/user_version adoption | Phase 6 / none | glue-meetings::{db,migrations} | G-MIRKO | done (integrated 1b4d762; task commit af88101; 15 db/migration tests; fmt/test/clippy pass) |
| S6-04 | Blob store, safe path containment, atomic file/materialization primitives | Phase 6 / none | glue-meetings::blobs | G-MIRKO | done (integrated 9c3ab45; task commit e0747df; 13 blob/path tests; fmt/test/clippy pass) |
| S6-05 | Synthetic Mirko fixture corpus + tests/support builders/golden harness | Phase 6 / none | fixtures/mirko, test support | G-MIRKO, P | done (integrated 433d9d1; task commit dd9a545; 8 fixture tests + ignored regenerator; fmt/test/clippy pass; orchestrator aligned config fixture root tags/policy and added S6-02 parser replay) |
| S6-06 | Manifest diff, mtime precision rules, remote_entry/sync_state, missing retention | Phase 6 / S6-02..04 | glue-meetings::manifest | G-MIRKO | done (integrated 7b7b2da; task commit eeed921; 22 manifest tests; fmt/test/clippy pass) |
| S6-07 | Meeting endpoint transport adapter over glue-3gpp::transport (fake/local tests, lftp boundary note) | Phase 6 / S6-02 | glue-meetings::transport | G-MIRKO, M-network | done (integrated e0819bd; task commit bf9626c; 10 transport tests; fmt/test/clippy pass; M-network/lftp deferred) |
| S6-08 | Syncer eager/lazy drafts, single-download, artifact classification/upsert, observations, missing | Phase 6 / S6-02..04, S6-06, S6-07 | glue-meetings::sync | G-MIRKO | done (integrated d86abfc; task commit 6bae26e; 16 sync tests + 2 unit; fmt/test/clippy pass) |
| S6-09 | On-demand/lineage-neighbour fetch, precise mtime refresh, retry, fetch state | Phase 6 / S6-06..08 | glue-meetings::sync | G-MIRKO | done (integrated 62c5b0b; task commit 57f1e70; 13 fetch/retry/mtime tests; fmt/test/clippy pass) |
| S6-10 | Adaptive poll calculations, meeting-window timezone/lines, jitter/backoff, next-due | Phase 6 / S6-02 | glue-meetings::scheduler | G-MIRKO, P | done (integrated b129815; task commit 6e475f1; 19 scheduler tests; fmt/test/clippy pass) |
| S6-11 | Agenda HTML parser: quirks/encoding/normalization, policy-driven columns/TDoc/aliases/rows | Phase 6 / S6-01, S6-05 | glue-meetings::ingest::agenda_html | P, G-MIRKO | done (integrated 59dc98f; task commit 23b35cc; 14 agenda HTML tests; fmt/test/clippy pass) |
| S6-12 | Agenda lineage/LS derivation, merge baseline/ambiguity/issues | Phase 6 / S6-01, S6-11 | glue-meetings::ingest::agenda_lineage | P, G-MIRKO | done (integrated ae47ef7; task commit d109ec3; 11 lineage/LS tests; fmt/test/clippy pass) |
| S6-14 | Excel allocation dialect parser over glue-3gpp::workbook | Phase 6 / S6-01, S6-11, S6-12 | glue-meetings::ingest::excel | G-MIRKO, P | done (integrated 33ef0b4; task commit f0ee6ff; 15 Excel tests; fmt/test/clippy pass) |
| S6-13 | Agenda/Excel persistence: ingest runs, TDoc gap-fill/HTML precedence, assertions, conflicts | Phase 6 / S6-03, S6-11, S6-12, S6-14 | glue-meetings::ingest::agenda | G-MIRKO | done (integrated bc994cd; task commit 87dc5a7; 15 agenda ingest tests; fmt/test/clippy pass) |
| S6-15 | Policy-driven filename hint parser, revisions/versions/hints/context short forms | Phase 6 / S6-01, S6-05 | glue-meetings::ingest::filename | P, G-MIRKO | done (integrated 559d43c; task commit c47e739; 8 filename tests incl. corpus replay; fmt/test/clippy pass) |
| S6-16 | Filename ingest: attach/provisional TDocs, ghost assertions, metadata, unfiled/discovery | Phase 6 / S6-03, S6-13, S6-15 | glue-meetings::ingest::filename_ingest | G-MIRKO | done (integrated 7266b14; task commit 7426ed9; 11 filename ingest tests; fmt/test/clippy pass) |
| S6-17 | Mail subject/tag parser: all tags indexed, first-tag compatibility, agenda/TDoc/rev/hints | Phase 6 / S6-01, S6-05 | glue-meetings::ingest::mail_subject | P, G-MIRKO, G-MAIL | done (integrated f06d057; task commit 57cbb1f; 10 subject/corpus tests; fmt/test/clippy pass) |
| S6-18 | Local mailbox reader mbox/EML/Thunderbird .sbd, .msf skip, incremental state, decoding | Phase 6 / S6-05 | glue-meetings::mail::source | G-MIRKO, G-MAIL | done (integrated 990c1bd; task commit 35c64d9; 11 mailbox reader tests; fmt/test/clippy pass) |
| S6-19 | Session mail consumer/ingest: blobs, threading, mentions, tag scoping/prune, FTS, provisional TDocs | Phase 6 / S6-03, S6-04, S6-17, S6-18 | glue-meetings::mail::ingest | G-MIRKO, G-MAIL | done (integrated 81c9b6a; task commit c5d30d2; 9 mail ingest tests; fmt/test/clippy pass) |
| S6-20 | Read models: TDoc list/detail, drafts, timeline, mail list/detail/FTS | Phase 6 / S6-03, S6-13, S6-16, S6-19 | glue-meetings::repository::tdocs | G-MIRKO, I-MIRKO | done (integrated 859283f; task commit 777d2f7; 8 read-model tests; fmt/test/clippy pass) |
| S6-21 | Lineage projection/read model: active/inactive/drafts/tracked, merge sources, edge emails | Phase 6 / S6-20 | glue-meetings::repository::lineage | G-MIRKO | done (integrated 700fbac; task commit dba013b; 9 lineage tests; fmt/test/clippy pass) |
| S6-22 | Discovery, notifications, user-action log, sync-status read models | Phase 6 / S6-03, S6-08, S6-13, S6-16, S6-19 | glue-meetings::repository::collab | G-MIRKO, I-MIRKO | done (integrated 245c61e; task commit 183e524; 8 collab tests; fmt/test/clippy pass) |
| S6-23 | User mutations: tracking component expansion, notes CRUD, status/hidden, notification seen, action log | Phase 6 / S6-03, S6-20..22 | glue-meetings::repository::mutations | G-MIRKO, I-MIRKO | done (integrated 9f3de72; task commit eeaa9bc; 8 mutation tests; fmt/test/clippy pass) |
| S6-24 | Assertions/manual links, assertion state, conflict resolve/mute/repair, discovery promotion | Phase 6 / S6-03, S6-13, S6-22, S6-23 | glue-meetings::repository::assertions | G-MIRKO, I-MIRKO | done (integrated b19e93c; task commit da4c7b6; 15 assertion/conflict tests; fmt/test/clippy pass) |
| S6-25 | Deterministic Markdown export options, finalize, latest-agenda reingest, mirror materialization | Phase 6 / S6-04, S6-13, S6-20, S6-21 | glue-meetings::export | G-MIRKO | done (integrated 6195684; task commit c3abec0; 12 export tests; fmt/test/clippy pass) |
| S6-26 | Settings and lineage-views mutations, raw config preservation, password write-only/clear | Phase 6 / S6-02 | glue-meetings::{config,settings} | P, G-MIRKO, I-MIRKO | done (integrated bac6f4d; task commit 74a0500; 9 settings/lineage tests; fmt/test/clippy pass) |
| S6-27 | Session runtime/service facade: sync worker cycle, operations, serialisation lock, events, health | Phase 6 / S6-08..10, S6-13, S6-14, S6-16, S6-19, S6-23..26 | glue-meetings::runtime | I-MIRKO, G-MIRKO | done (integrated e92a43d; task commit 66ff034; 7 runtime tests; fmt/test/clippy pass) |
| S6-28 | Artifact service: blob streaming metadata/read, safe materialization, allow-listed open, upload import | Phase 6 / S6-04, S6-25, S6-27 | glue-meetings::artifacts | G-MIRKO, I-MIRKO | done (integrated 2bf9736; task commit 248cfb0; 6 artifact tests; fmt/test/clippy pass) |
| S6-29 | Session HTTP router: legacy /api compatibility, per-session auth/CSRF/prefix, live SSE, internal status, CLI runner | Phase 6 / S6-27, S6-28 | glue-web session module, glue-cli | I-MIRKO, I-AUTH | done (integrated 0905fe3; task commit 15b69b6; 6 session route + 3 session CLI tests; full workspace fmt/test/clippy pass) |
| S6-30 | Typed /api/v1 models/routes + OpenAPI JSON document + schema/route tests | Phase 6 / S6-29 | glue-meetings::api, glue-web::openapi/session routes | I-MIRKO, I-OPENAPI | done (integrated 05766b0; task commit bde7ce6; 7 session API tests; OpenAPI golden fixture; full workspace fmt/test/clippy pass) |
| S6-31 | Rust lineage filter/topology: filters, draft chaining, email distribution, tracked/html-connected sets | Phase 6 / S6-21 | glue-meetings::lineage::filter | P, G-MIRKO | done (integrated 39e6eba; task commit 2e02e91; 17 filter/draft tests; fmt/test/clippy pass) |
| S6-32 | Rust lineage layout geometry: Kahn depth, agenda bands/lanes, baseline lane, boxes, canvas bounds | Phase 6 / S6-31 | glue-meetings::lineage::layout | G-MIRKO, P | done (integrated 3bf793e; task commit 0007462; 13 layout tests; fmt/test/clippy pass) |
| S6-33 | Askama session SSR shell/pages: tabs/filters, graph host, detail/draft/mail/conflict/notification/log panels, forms | Phase 6 / S6-27, S6-30..32 | glue-web templates/routes | I-MIRKO, M | done (integrated 2e7eec7; task commit a579884; 5 session UI tests; fmt/test/clippy pass) |
| S6-34 | Thin TS SVG island consuming Rust layout JSON + focused TS tests + browser smoke | Phase 6 / S6-32, S6-33 | web/src/mirko.ts, web/tests, web/dist | I-MIRKO, M | done (integrated 9550640; task commit 251c17e; 43 TS tests incl. 19 Mirko; typecheck/test/build + glue-web tests pass; browser smoke manual not run) |
| S6-35 | Phase 6 golden replay/parity docs/exit gate (legacy synthetic migration, export/lineage, SA3/SA2, local G-MAIL) | Phase 6 / S6-01..34 | fixtures/mirko, docs/parity/MIRKO.md, tests | G-MIRKO, P, I-MIRKO, G-MAIL, gate | done (integrated 5c5da64; task commit 65cd8a6; 5 golden tests + ignored regenerator; bench peak 11.80 MiB; docs/parity/MIRKO.md; full fmt/test/clippy/TS/nix offline pass) |
| S6-GATE | Phase 6 exit gate | Phase 6 / all above | verification only | fmt, clippy, tests, TS, offline Nix, goldens, benchmark | done (2026-12-22: cargo fmt --check, cargo test --workspace, cargo clippy -D warnings, web typecheck/test/build, nix module-eval + flake check offline all pass; M/M-network/M-web/real-folder/staging checks remain not run per docs/parity/MIRKO.md) |

### Phase 6 planning notes / assumptions to resolve

- Legacy Mirko state under `/home/ben/Workspace/mirko/meetings/SA3-130` and the
  saved real agenda fixture are private/real data: never copy them; author
  synthetic fixtures with fictional IDs/addresses/hashes.
- Legacy DBs track migrations via `schema_migration` + `PRAGMA user_version`,
  unlike `glue-core`'s `schema_migrations`; S6-03 must adopt existing v7
  databases without reapplying migrations. Confirm bundled SQLite FTS5 support
  before relying on FTS tables.
- Decide session operations/events storage (additive tables in `mirko.sqlite`
  vs sidecar control DB inside the portable folder) in S6-27/S6-03 while
  preserving portability.
- Explicit policy/template block spelling for SA2/SA1 and unknown-family
  synthesis must be documented in S6-01; legacy v1 files remain readable and
  unrelated fields stay verbatim.
- Transport adapter may need precise mtime batching and implicit FTPS mapping
  on top of `glue-3gpp::transport`; lftp fallback only if real connectivity
  gate proves necessary.
- Mail parsing dependency choice (encoding/timezone/MIME) is bounded and must
  stay offline; Phase 6 provides a local mailbox reader and normalized message
  boundary for Phase 7 central ingestion.
- Artifact open endpoint must be allow-listed/no-shell; in headless service
  deployments returning unavailable is acceptable rather than spawning an OS
  opener.
- OpenAPI JSON may be hand-authored/generated deterministically from typed
  models; no existing generator dependency in workspace.
- SSE contract for session events (names, payloads, resume/cursor) must be
  defined and tested in S6-29.

## Phase 7 — Mirko collaboration and shared mail (task graph)

Phase goal (ROADMAP.md §Phase 7, SPEC.md §5): supervisor registry/process
lifecycle/adoption/backoff, dynamic public path gateway with SSE streaming,
per-session auth/cookie-path/credential reset, Hub operator session admin,
deletion trash + double-confirmed purge, shared named mail sources with
all-parsable central retention/content-addressed MIME/tag index/durable
per-source cursors/session backfill/first-tag compatibility, legacy mail
settings migration, `glue meeting` admin CLI, OpenAPI, Nix/survival,
integration/memory benchmarks and exit gate.

Dependencies on Phase 6 contracts: S6-01/02/17/18/19/26/27/29/30/33/35.
Tasks S7-01..S7-07/S7-14 can start before Phase 6 completes; the rest wait
for their specific Phase 6 prerequisites.

| ID | Title | Phase / deps | Crate / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| S7-01 | Supervisor/session config extensions + canonical meetings paths | Phase 7 / none | glue-core config + tests | P, I-SUPERVISOR, I-AUTH | done (integrated ce787cf; task commit ff9635b; 18 config tests; fmt/test/clippy pass) |
| S7-02 | Synthetic Phase 7 fixture corpus (mail trees, legacy configs, metadata) | Phase 7 / none | fixtures/mail, fixtures/mirko/phase7 | G-MAIL, G-MIRKO | done (integrated e7caac1; task commit 7ce41d5; 4 fixture validation tests; fmt/test/clippy pass) |
| S7-03 | Supervisor registry schema/migrations + session/credential/trash store | Phase 7 / none | glue-meetings::supervisor::{registry,models} | I-SUPERVISOR | done (integrated c04ec1a; task commit 9544318; 16 registry tests; fmt/test/clippy pass) |
| S7-04 | Credential hashing + one-time password generation/verify | Phase 7 / S7-03 | glue-meetings::supervisor::credentials | I-AUTH | done (integrated 0d0b1f5; task commit 1376bbe; 9 credential tests; fmt/test/clippy pass) |
| S7-05 | Dynamic gateway streaming reverse-proxy engine over Unix sockets | Phase 7 / none | glue-web::gateway | I-GATEWAY | done (integrated 0160ef6; task commit a382407; 10 gateway tests; fmt/test/clippy pass) |
| S7-06 | Supervisor process lifecycle: spawn/stop/restart/adoption/backoff/failed/logs | Phase 7 / S7-01, S7-03 | glue-meetings::supervisor::lifecycle | I-SUPERVISOR | done (integrated 77a8973; task commit b8b95e1; 25 lifecycle tests; fmt/test/clippy pass) |
| S7-07 | Trash/purge folder store + double-confirmation primitives | Phase 7 / S7-03 | glue-meetings::supervisor::trash | I-SUPERVISOR | done (integrated 6424767; task commit 19515d4; 13 trash/purge tests; fmt/test/clippy pass) |
| S7-08 | Supervisor runtime/service facade + typed session admin operations | Phase 7 / S7-03..07, S6-01/02/26/27 | glue-meetings::supervisor::{runtime,api} | I-SUPERVISOR, I-AUTH | done (integrated a6a138b; task commit f76df4e; 14 runtime tests; fmt/test/clippy pass) |
| S7-09 | Supervisor internal session-admin HTTP API + AppState wiring | Phase 7 / S7-08, S7-01 | glue-web::meetings_api, state/routes | I-SUPERVISOR, I-AUTH | done (integrated 75858c4; task commit 85e09ac; 10 HTTP API tests; fmt/test/clippy pass) |
| S7-10 | Hub operator session admin UI/API | Phase 7 / S7-09, S7-01 | glue-web hub_mirko routes/templates | I-SUPERVISOR, M | done (integrated 6d5a34b; task commit de6661f; 8 hub_mirko tests; fmt/test/clippy pass) |
| S7-11 | Session process entry + runtime config generation | Phase 7 / S7-08, S6-27/29 | glue-cli meeting runner, supervisor config gen | I-SUPERVISOR, I-MIRKO | done (integrated 62a74d5; task commit a6821a7; 7 config-gen + 4 session-entry tests; fmt/test/clippy pass) |
| S7-12 | Per-session auth, path-scoped cookies, prefix links, reset invalidation | Phase 7 / S6-29/30/33, S7-01/04/08/11 | glue-web auth/cookies/state/templates | I-AUTH, I-GATEWAY | done (integrated 4140a68; task commit 251e78b; 5 session_auth tests; fmt/test/clippy pass) |
| S7-13 | Supervisor public gateway router: dynamic slug lookup/404/SSE pass-through | Phase 7 / S7-05, S7-09, S7-03 | glue-web::supervisor routes/wiring | I-GATEWAY, I-AUTH | done (integrated ca33f2a; task commit 7553070; 7 supervisor gateway tests; fmt/test/clippy pass) |
| S7-14 | Central mail store schema/migrations + content-addressed blobs + accounting | Phase 7 / S7-03 | glue-meetings::mail::{schema,blobs,store} | G-MAIL, I-MAIL | done (integrated b5e40fe; task commit 0449281; 11 mail store tests; fmt/test/clippy pass) |
| S7-15 | Named mail source store + legacy mail settings migration | Phase 7 / S7-14, S6-01/02 | glue-meetings::mail::{sources,migration} | G-MAIL, G-MIRKO, I-MAIL | done (integrated ed67314; task commit 677cb81; 10 mail source tests; fmt/test/clippy pass) |
| S7-16 | Mailbox reader + durable per-file cursors (mbox/EML/Thunderbird) | Phase 7 / S6-18, S7-14 | glue-meetings::mail::source | G-MAIL, I-MAIL | done (integrated 30ed22d; task commit 96c05b7; 7 durable cursor tests; fmt/test/clippy pass) |
| S7-17 | Central ingestion: parse-once MIME/metadata/threading/all tags/occurrences/atomic cursors | Phase 7 / S7-14..16, S6-17 | glue-meetings::mail::ingest | G-MAIL, I-MAIL | done (integrated 7d85c0d; task commit eb217d2; 9 central ingest tests; fmt/test/clippy pass) |
| S7-18 | Central mail service: scan worker, source reload, health/storage, explicit prune | Phase 7 / S7-17, S7-03 | glue-meetings::mail::service | I-MAIL, G-MAIL | done (integrated 4b04d2f; task commit 19d9db9; 13 service tests; fmt/test/clippy pass) |
| S7-19 | Supervisor internal mail API + blob streaming + state wiring | Phase 7 / S7-18, S7-09 | glue-web::meetings_mail_api | I-MAIL, G-MAIL | done (integrated 572bae3; task commit 9d47c0d; 6 mail API tests; fmt/test/clippy pass) |
| S7-20 | Hub mail sources operator UI/API | Phase 7 / S7-19, S7-10 | glue-web hub mail routes/templates | I-MAIL, M | done (integrated c2188ca; task commit 54186c7; 7 hub_mail tests; fmt/test/clippy pass) |
| S7-21 | Session central mail consumer: backfill/first-tag compat/all-tag index/session cursors | Phase 7 / S6-17/19/27, S7-19 | glue-meetings::mail::consumer + session wiring | G-MAIL, G-MIRKO, I-MAIL | done (integrated 2e3a9e4; task commit 13aea55; 7 consumer + 4 occurrence API tests; fmt/test/clippy pass) |
| S7-22 | Session mail settings/UI: read-only global sources, selection/backfill status | Phase 7 / S7-21, S6-26/33 | glue-web session templates/routes | G-MIRKO, I-MAIL, I-AUTH | done (integrated a8d3e54; task commit 140ba4b; 3+6 session mail tests; fmt/test/clippy pass) |
| S7-23 | `glue meeting` session/admin CLI over supervisor API | Phase 7 / S7-09, S7-01 | glue-cli | I-SUPERVISOR | done (integrated c1d9c48; task commit cc0dadf; 15 meeting CLI tests; fmt/test/clippy pass) |
| S7-24 | `glue meeting mail ...` CLI (sources/reload/scan/prune) | Phase 7 / S7-19, S7-18 | glue-cli | I-MAIL, I-SUPERVISOR | done (integrated 92edef8; task commit 6dba6da; 6 mail CLI tests; fmt/test/clippy pass) |
| S7-25 | Shared/prefix-aware OpenAPI for Mirko sessions + SA3/MCP verification | Phase 7 / S6-30, S5-11, S7-12/13 | glue-web::openapi + session routes | I-OPENAPI, I-MIRKO | done (integrated 0df2f98; task commit c89b853; prefix-aware OpenAPI + SA3/MCP verification; 17 openapi tests; fmt/test/clippy pass) |
| S7-26 | NixOS supervisor/hub config/hardening/session survival + flake checks | Phase 7 / S7-01/11/19 | nix/module.nix, flake.nix | M-nix, I-SUPERVISOR | done (integrated a525851; task commit 7a8c20e; offline flake/module-eval/nixfmt pass) |
| S7-27 | Process/integration tests: supervisor lifecycle + gateway/auth | Phase 7 / S7-06/08/11/12/13/23, S6-29 | glue-cli/tests + support | I-SUPERVISOR, I-GATEWAY, I-AUTH | done (integrated 6116bf1; task commit 01358a1; 3 process tests; fmt/test/clippy pass; SSE gateway fix cf3db85) |
| S7-28 | Integration tests: shared mail sources/reload/backfill/migration | Phase 7 / S7-15/17/18/19/21, S6-19, S7-27 | glue-cli/tests + fixtures | I-MAIL, G-MAIL | done (integrated 0e5c00f; task commit 6ecdd65; 3 mail process tests; fmt/test/clippy pass) |
| S7-29 | Phase 7 goldens + parity docs/manual-verification notes | Phase 7 / S7-02/15/17/21/28 | fixtures/mirko/phase7, docs/parity/MIRKO.md | G-MAIL, G-MIRKO, I-MAIL | done (integrated 3f62a54; task commit b3363cf; 2 golden tests + docs; fmt/test/clippy pass) |
| S7-30 | Multi-session memory benchmark (supervisor/gateway/mail/session RSS) | Phase 7 / S7-11/17/21 | tests/meetings_memory_bench.rs, docs | B | done (integrated 0063749; task commit b2ee26c; 2 bench tests; release peak 9.63 MiB; fmt/test/clippy pass) |
| S7-GATE | Phase 7 exit gate | Phase 7 / all above | verification only | fmt, clippy, tests, TS, offline Nix, integration/bench | done (integrated final tree; workspace fmt/tests/clippy, web typecheck/43 tests/build, offline Nix flake no-build/module-eval/nixfmt, process/golden tests pass; benchmark evidence recorded) |

### Phase 7 planning notes / decisions to resolve

- Credential KDF choice (Argon2id vs PBKDF2-HMAC-SHA256 via existing crates),
  versioned hash format, one-time password entropy, login failure bounds.
  Hashes never in portable folder/logs; reset invalidates old password/cookies.
- Session survival vs systemd cgroup: Nix `KillMode=process` or equivalent
  needs staging verification; supervisor reconciliation adopts healthy PIDs
  using PID + starttime/boot identity and socket health.
- Gateway streaming must avoid buffering (SSE/artifacts); define reserved
  slugs, encoded-path rejection, generic 404, header/hop-by-hop filtering,
  request/response/concurrency bounds, timeouts only for connect/headers.
- Session operations/events storage and mail DB placement (separate
  `mail.sqlite` under mail_store_dir recommended); no cross-DB joins.
- Central mail cursor contract: blobs → DB rows → advanced cursor atomically;
  mbox complete-message offset, append/truncate/rotation, read-only access;
  all parsable messages retained, unparsable retention policy documented;
  explicit operator prune only, never auto-delete; session purge never
  deletes central mail.
- First-detected-tag matching compatibility vs all-tag indexing/backfill;
  exact tag extraction/normalization/first-tag order must be defined/tested.
- Edit ownership/reconciliation between supervisor-written `meeting.json`
  and running session; immutable id/slug/tags/folder; crash repair rules.
- Purge confirmation exact value (slug/id), trash-only purge, missing-folder
  semantics, slug reuse, logs/events retention; session deletion stops and
  trashes atomically and never touches central mail.
- Hub operator "access all sessions" scope (admin/ops API vs browser bypass)
  needs explicit decision before S7-12/S7-27.
- Legacy mail settings migration naming/collision/reuse, missing paths,
  idempotency and `meeting.json` field spelling aligned with S6-02.
- OpenAPI deterministic JSON, per-session prefix/server URL, shared schema
  checks with SA3/MCP (S5-11/S6-30).
- Memory benchmark reports supervisor/mail/gateway RSS excluding sessions and
  per-session RSS separately.

## Run status / resumable next steps

Phases 0–7 are complete with exit gates recorded above
(`docs/parity/{SPECS,SCAS,STATS,SA3,MIRKO}.md`). Independent verification of
main (`9543a91`/`3fb8bf5`, 2026-12-23) passed `cargo fmt --check`,
`cargo test --workspace --locked` (1861 passed, 0 failed, 13 ignored),
`cargo clippy --workspace --all-targets --locked -- -D warnings`, web
`npm run typecheck && npm test && npm run build` (43 TS tests), offline
`nix flake check --offline --no-build`, `nix build
.#checks.x86_64-linux.module-eval --offline --no-link` and `nix fmt -- --check
nix/module.nix flake.nix`.

Startup reconciliation found remaining Phase 0–7 parity gaps in the Hub role
(SPEC §4.4, §9.8; PARITY.md Hub rows): the Hub currently has only the Phase 0
shell (basic overview/activity/SSE, dummy operation, event aggregation) while:
- `glue daily` is not implemented, the Nix Hub daily timer is a disabled
  placeholder, and there is no daily job orchestration/digest mail or SMTP;
- Hub watchlist filtering, job definitions and allow-listed actions
  (`job`/`command`/`http`) with confirm/status/audit are missing;
- the Hub health page is a placeholder with no peer manifest probes,
  inventory counts or warnings; the Hub status manifest is the role-skeleton
  placeholder; meeting-window banners are not rendered;
- the activity feed lacks filters, pagination, CSV/JSON export and refresh;
- the landing page lacks the service status strip, warnings, last daily
  state, meeting banner, tools grid and inventory;
- Hub-only config validation for these features and Nix wiring are missing.

These are tracked as the Hub parity completion task graph below
(HUB-01..HUB-10 + HUB-GATE) and are the next unblocked work. Phase 8
production migration/cutover/archival remains out of scope without explicit
user approval. Manual/network/staging/browser gates remain deferred by safety
rules: live 3GPP/ETSI/BSI/portal/SMTP connectivity checks, NixOS staging
deployment, real-document `soffice`/PDF checks, real migrated-state cutover
rehearsals and all Phase 8 production migration/cutover/archival work.

## Hub parity completion (pre-cutover, follows Phase 7)

Phase goal: complete the Hub operator capabilities required by SPEC §4.4,
§4.5 and §9.8 and the remaining PARITY.md Hub rows before Phase 8 cutover.
All work is offline/local-state only; fake loopback SMTP/HTTP/Unix-socket
fixtures are used in tests, no real network or legacy state is touched.

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| HUB-01 | Hub config schema: apps, watchlist, notify, jobs, actions + validation | Hub completion / S7-GATE | glue-core::config + tests | P, I-HUB, I-DIGEST, I-TASK | done (integrated d3d4fe1; task commit 0ed6f08; full fmt/test/clippy pass; 8 new config tests) |
| HUB-02 | Hub SMTP/digest/watchlist core (TLS/STARTTLS/SSL, env/file password, error summary, spec normalization) | Hub completion / HUB-01 | glue-web::hub_notify, Cargo.toml | I-DIGEST, P | done (integrated 8801f84; task commit 85a4fbb; 30 SMTP/digest/watchlist tests; workspace 1911 passed/0 failed/13 ignored; fmt/clippy pass) |
| CORE-PROC | Bounded fixed-argv process runner: timeout/process-group kill/signal/OOM reporting + tests | Hub completion / S7-GATE | glue-core::process + tests | I-TASK, P | done (integrated cf4a732; task commit 5b2f910; full fmt/test/clippy pass; 12 process tests) |
| HUB-03 | Hub jobs/actions engine over TaskRunner + role internal APIs (job/command/http, confirm/status/audit, locks) | Hub completion / HUB-01, HUB-02, CORE-PROC | glue-web::hub_actions + glue-core ops query + tests | I-TASK | done (integrated e55833a; task commit 9072ef3; 18 action tests + ops latest_for; workspace 1933 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-04 | Hub daily orchestrator + `glue daily` CLI (ordered daily jobs, cursor pull, watchlist digest, silence when unchanged, failures notify, daily report) | Hub completion / HUB-03, HUB-02, P0-05 | glue-web::hub_daily, glue-cli | I-DIGEST, I-TASK | done (integrated 371a576; task commit a261ee3; 14 daily + 5 CLI tests; migration v3 hub_meta; workspace 1954 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-05 | Hub health/inventory/manifests backend (peer probes, warnings, counts, freshness, active meeting windows, real Hub status manifest) | Hub completion / HUB-01, HUB-03, HUB-04 | glue-web::hub_health + routes manifest, glue-core meeting windows | I-HUB, I-MANIFEST, P | done (integrated f0d9f63; task commit 26cfc44; 7 health tests + meeting window tests; `/health/data` + aggregate manifest; workspace 1962 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-06 | Hub activity/operations routes: filters, pagination, CSV/JSON export, refresh, Run buttons, status polling, `/actions` compatibility | Hub completion / HUB-03, HUB-05 | glue-web routes/templates/tests | I-EVENTS, I-TASK, I-AUTH | done (integrated 26d2b40; task commit b674dcb; 6 activity tests; workspace 1976 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-07 | Hub landing + health SSR pages (status strip, warnings, daily state, meeting banner, tools grid, inventory, manifests/freshness, auto-refresh island) | Hub completion / HUB-05, HUB-06 | glue-web templates/views, web TS | I-HUB, I-AUTH, I-MANIFEST | done (integrated ac0598c; task commit 016db53; 5 page tests + 7 unit tests; workspace 1988 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-08 | NixOS Hub module wiring: apps/peers/jobs/actions/watchlist/notify (secret refs)/daily timer, flake assertions | Hub completion / HUB-01, HUB-04 | nix/module.nix, flake.nix | M-nix, I-DIGEST | done (integrated 0f0ab38; task commit 4479c94; offline flake/module-eval/nixfmt pass) |
| HUB-09 | Document/spec/catalog change events for Hub feed/digest (SCAS new-document; Specs archive/catalog diffs with persisted baseline) | Hub completion / HUB-02, HUB-03, HUB-04 | glue-scas::operations, glue-specs store/runtime/events + tests | I-EVENTS, I-DIGEST, G | done (integrated e1b8f05; task commit b1e7807; 3 SCAS + 5 Specs event tests; Specs migration v3 baseline; workspace 1970 passed/0 failed/13 ignored; fmt/clippy pass) |
| HUB-10 | Hub fixtures/goldens/parity docs/benchmark + exit gate evidence | Hub completion / HUB-01..09 | fixtures/hub, docs/parity/HUB.md, tests | G, I-*, B, gate | done (integrated 37c7391; task commit 71fddf3; docs/parity/HUB.md; example config fixture+test; workspace 1989 passed/0 failed/13 ignored; web 43 TS tests; offline nix flake/module-eval/nixfmt pass) |
| HUB-GATE | Hub pre-cutover verification gate | Hub completion / all above | verification only | fmt, clippy, tests, TS, nix, goldens, benchmark | done (final integrated tree verification recorded in docs/parity/HUB.md; workspace 2029 passed/0 failed/13 ignored after Specs completion merges; fmt/clippy/web typecheck+43 tests/build/offline nix flake/module-eval/nixfmt pass; manual gates not run) |

### Hub completion assumptions / notes

- Config schema is additive within `[hub]` (existing fields unchanged):
  `apps`, `watchlist`, `notify`, `jobs`, `actions`. No arbitrary shell:
  command jobs/actions are fixed argv, no shell interpolation; HTTP actions
  are allow-listed config entries with bounded timeouts/bodies and no
  credentials in logs/events.
- SMTP password resolves from configured env var (default
  `HUB_SMTP_PASSWORD`) or `password_file`; secrets are never stored in
  Hub state/events/logs/API responses. TLS uses rustls + webpki roots;
  STARTTLS and implicit TLS are mutually exclusive.
- Daily jobs execute in config order via the Hub `TaskRunner` with
  per-resource cross-process locks; `type = "scas"` invokes the SCAS role's
  internal operations API (no Python/script paths in new config). Daily run
  stores a report/key-value in Hub state, pulls role cursors, filters mail
  with watchlist, sends only on watched changes/reports/failures, and stays
  silent on unchanged successful days.
- Hub never reads another role's files directly; health/inventory/events use
  configured internal Unix sockets (`hub.peers`) and optional display/health
  URLs from `hub.apps`. All probes are bounded and failures degrade to
  warnings.
- Hub event feed keeps existing `/api/v1/events` JSON fields compatible and
  adds legacy-compatible filters/exports without changing role event schemas;
  derived title/detail/subject come from event kind/payload conventions.

### Other parity gaps discovered by audit (post-Hub backlog)

- `GAP-SPECS-CAT`: Specs title catalog update/check CLI/operation
  (`--series`, `--all-series`, `--documents`, `--check`) is library-only;
  expose through `glue` CLI/role operation with injected title-page source
  and offline tests.
  * `GAP-SPECS-CAT-1`: done (integrated; task commit 3b573ce; native
    `TitlePageSource`/`NativeTitleSource` in glue-3gpp + locked
    `SpecsRuntime::update_catalog/check_catalog`, atomic write, rescan/event,
    malformed-tolerant load, 8 source + 9 catalog update tests; workspace
    2006 passed/0 failed/13 ignored; fmt/clippy pass).
  * `GAP-SPECS-CAT-2`: done (integrated e192604; task commit a1460be;
    `glue specs catalog` legacy flags/exit codes + internal update/check API;
    workspace 2017 passed/0 failed/13 ignored; fmt/clippy pass).
  * `GAP-SPECS-SYNC-1`: done (integrated f34f83c; task commit 40d42dd;
    `FetchFlagOverrides` + operations start/wait/read helpers; public
    `/api/fetch` optional flags; internal fetch/sync/status/history/operations
    routes; `glue specs fetch|sync` CLI with dry-run tests; workspace 2029
    passed/0 failed/13 ignored; fmt/clippy pass).
  * `GAP-SPECS-SYNC-2`: done (integrated 23e4282; task commit cdb63bd; NixOS
    `services.glue.specs.sync` options/generated oneshot+timer/thin
    internal-API script/polling/SPEC_BUTLER_RELEASES env/assertions/offline
    module-eval checks).
  * `GAP-SPECS-DOCS`: done (integrated 4f26c1b; task commit 95dedb5;
    docs/parity/SPECS.md updated with catalog/sync CLI/API/Nix coverage,
    tests, limits and manual gates).
- `GAP-SPECS-SYNC`: Specs sync operation exists in library but is not exposed
  via CLI/internal API/Nix timer; add typed operation/route/CLI + offline
  tests (real network stays manual M-network).
- `GAP-SPECS-FLAGS`: deployment flags (`purge`, `prefer_pdf`, `force`,
  `dry_run`) exist in library but not CLI/API/config; expose mapped options
  and tests.
- `GAP-SCAS-DEBUG`: SCAS debug table/stub exports are library-only; optional
  `glue scas` debug subcommands if still useful (SPEC permits).
- `GAP-STATS-DEVIATIONS`: document acceptance/decision for keyring credential
  fallback and legacy exact-alias resolution deviation in parity docs before
  cutover (no guessing; env/file credentials already implemented).
- `GAP-EVENTS`: Specs/SCAS document/catalog change events for the Hub feed
  and digest are covered by HUB-09.



- P4-16a (70a47ae, task commit e490b1e): Stats control DB (core + Stats
  migration v2 runs/run_artifacts), immutable recipe+params-keyed runs with
  atomic staging/publish and inspectable manifests, artifact store with
  path containment/visibility/sidecar association, deterministic visible
  bundle ZIP, legacy output import, prune/cap and stats events. Orchestrator
  fix after integration: `sidecar_image_candidates` no longer slices a
  multibyte UTF-8 string by byte index without a boundary check (added
  regression test). Verification: cargo fmt --check, cargo test --workspace,
  cargo clippy --workspace --all-targets -- -D warnings, web typecheck/test/
  build all pass. Nix flake check deferred to phase gate / P4-20.
- P4-15 (eaa28e5, task commit eb710dd): all 22 Stats contribution chart
  renderers and exact legacy descriptions/sidecars in
  `glue-stats::render::contributions`, including negative-host-effect
  family, DB wrappers and `render_all`. 13 focused tests covering every
  class, dimensions, sidecar headers/settings/columns/rows, determinism,
  cutoffs, ordering/ties, negative-host mask/coverage/by-year and error
  paths. Verification: cargo fmt --check, cargo test --workspace,
  cargo clippy --workspace --all-targets -- -D warnings, web typecheck/test/
  build pass. Nix flake check deferred to phase gate / P4-20.
- P4-16b (2c0792f, task commit cd21aa5): Stats recipe-to-run executor
  (`glue-stats::recipes`) covering SA3 plot/animate/single/all, attendance and
  country/graph suites, all 22 contribution charts + render_all, and legacy
  import; canonical recipe+params identity strips output paths, isolated temp
  render then immutable run publication, deterministic dry-run JSON/raw CSV,
  and clean `abort_run` failure semantics. 9 integration tests; full workspace
  fmt/test/clippy pass. P4-17 split into P4-17a (runtime/ops/status) and
  P4-17b (CLI) to keep scopes reviewable.
- P4-17a (fd2bda3, task commit 27f454f): `StatsRuntime` facade with typed
  synchronous operations for portal fetch (injected `PortalTransport`),
  ingest, resolution export/apply, recipe execution, legacy import and prune;
  cross-process resource locks (`fetch`/`db`/`runs`/`resolve`), persisted
  operations/events, startup orphan reconciliation, and read-only
  `StatsStatus` manifest with degraded health/counts/capabilities/links/latest
  run. 10 offline runtime tests; full workspace fmt/test/clippy pass.
- P4-17b (b2eedd3, task commit ddf3b18): `glue stats` CLI with `status`,
  `ingest`, `resolve export|apply`, `fetch meetings|participants`,
  `recipe <name> --params <JSON|@file>`, legacy aliases
  `plot`/`animate`/`single`/`all`/`countries`/`run`, `import` and `prune`,
  human/`--json` output, `--created-at` seam and env-only portal credentials.
  Orchestrator added `glue-stats` to root `[workspace.dependencies]` and
  switched glue-cli to `workspace = true`. Verification: cargo fmt --check,
  cargo test --workspace, cargo clippy --workspace --all-targets -- -D
  warnings pass (31 glue-cli tests).
- P4-18 (03ffbf1, task commit 0231c51): Stats internal-only API under
  `/internal/v1/stats/...` (status/health, recipes, runs/manifests/artifacts,
  streaming artifact bytes with manifest media type, single/multi-run
  deterministic visible bundle ZIP, recipe/import/prune/ingest/resolve/fetch
  operations, operations/events), `AppState` StatsRuntime injection and
  accessor, mounted only for Role::Stats internal router. 6 stats API tests;
  full workspace fmt/test/clippy + web typecheck/test/build pass. P4-20 split
  into P4-20a (Nix config/timer) and P4-20b (goldens/parity/benchmark/gate).
- P4-20a (2ef7c45, task commit 75825a2): NixOS `services.glue.stats.fetch`
  options (enable default false, weekly `Sun *-*-* 03:00:00`, randomized
  delay 1h, persistent), assertions/warning for missing portal credentials,
  `glue-stats-fetch` oneshot service + timer as a thin curl client of
  `/internal/v1/stats/fetch/meetings`, `/fetch/participants`, `/ingest` over
  the Stats internal Unix socket without inheriting Stats credentials;
  flake module-eval fixture checks disabled/enabled behavior, hardening,
  endpoint order and no secrets; Stats process test checks
  `/internal/v1/stats/status` without public listener. Verified cargo
  test/clippy glue-cli, `nix build .#checks.x86_64-linux.module-eval
  --offline`, `nix flake check --offline --no-build`. Full `nix flake check`
  build requires uncached cargo-vendor-dir network fetch (environment-only
  limitation recorded).
- P4-19 (4618180, task commit 7f85218): Hub Analytics gallery `/analytics`
  (status/recipes/runs/selected manifest/artifact tables, image previews,
  sidecar/download links), streaming proxies for artifacts/manifests/single-
  and multi-run visible bundles through `[hub.peers] stats` only, no-JS
  recipe Run/import/prune forms with operator auth+CSRF submitting Hub
  TaskRunner operations (`stats.recipe`/`stats_run`, `stats.import`/
  `stats.prune` on `stats_runs`), `/analytics/status` JSON polling endpoint
  with unavailable fallback, and Hub nav entry. 5 offline integration tests
  against a real Stats RoleApp Unix socket; full workspace fmt/test/clippy +
  web typecheck/test/build pass.
- P4-20b (be2776b, task commit cbd2d2e): synthetic `fixtures/stats/`
  corpus (3-meeting/17-TDoc workbook + attendance facts, `expected_change.json`,
  six `phase4/*.golden.json` files), `tests/phase4_goldens.rs` replaying run
  manifests/artifact metadata/sidecars/image hashes/animation CSV plus
  `G-STATS-EXPECTED-CHANGE` for uniform clean delegate/coop revision filtering,
  `examples/stats_bench.rs` (idle 7.93 MiB ≤ 50, heavy peak 12.68 MiB ≤ 300),
  and `docs/parity/STATS.md` mapping all Stats/Hub rows with honest manual
  gaps. Keyring credential fallback is documented as not implemented
  (env/config secret files only); recorded as an intentional assumption
  needing acceptance before cutover. Verification: cargo fmt --check,
  cargo test --workspace, cargo clippy --workspace --all-targets -- -D
  warnings, web typecheck/test/build, nix module-eval build, nix flake check
  --offline (no-build and full offline build both passed). Phase 4 exit gate
  complete.
- S5-01 (bae9dab, task commit 2f86bfb): SA3 config/paths/models/status
  foundation: extended glue-core Sa3Config (ftp_server/port, base_path,
  sync_path, my_company, timeout_secs) with validation; glue-sa3
  `Sa3Settings`/`Sa3Paths` canonical resolution, legacy column-named
  `Sa3Tdoc`/`Sa3Meeting`/`CachedIndex` models, `Sa3Error`, and legacy-exact
  read-only `Sa3StatusManifest` scan/JSON shape (version = crate version
  0.1.0; exact legacy health strings/UTC ISO timestamps). 13 foundation tests
  + 68 glue-core tests; full workspace fmt/test/clippy pass. Orchestrator
  scaffolded empty SA3 module declarations and workspace deps for parallel
  S5-02/S5-03.
- S5-02 (fa69d38, task commit 910fee0): `glue_sa3::meetings` meeting folder
  parser (`TSGS3_<n>` basename, numeric descending sort/tie), `MeetingArchive`
  with injectable listing source, in-memory cache/fallback/last_error, limit
  0=all semantics, `select_meeting` legacy full/bare substring resolution and
  URL derivation, `SelectedMeeting`; 14 offline fake-source tests; no network.
  M-network real FTP remains not run.
- S5-03 (be42bd8, task commit 96f87d5): `glue_sa3::workbook` loads first
  sheet via glue-3gpp tolerant reader into legacy column-named `Sa3Tdoc`
  rows with exact header matching, deterministic cell conversion, required
  TDoc/Title/Spec validation and exact legacy `Spec` repair regex;
  `glue_sa3::index::MeetingIndex` + legacy-key `FilterOptions` extraction
  (`agenda`/`agenda_desc`/`source`/`type`/`release`/`spec`/`status`/`wi`/
  `title` hint) and JSON roundtrip. 8 synthetic `.xlsx` tests; fmt/test/clippy
  pass.
- S5-05 (e094ec5, task commit 4095380): `glue_sa3::filter` AST
  (`Field`/`Condition`/`BooleanFilter`/`SimpleFilterPlan`/`FilterPlan`),
  legacy parser (`parse_filter_keywords`, shlex-like tokenizer with naive
  operator spacing, boolean/simple/fallback plans preserving no-precedence
  and ignored-field quirks), and structured `FilterBuilder`/legacy text
  rendering; 18 table-driven tests pin parser quirks and roundtrips.
- S5-04 (12e8d68, task commit f7d262d): `glue_sa3::index_cache` with
  per-meeting `meeting_index_<meeting>.xlsx` + versioned deterministic
  manifest, legacy `find_index_file` heuristic, injected-transport
  conditional download by remote mtime (`.part` atomic replace, bounded size,
  validation before replacement), local-cache fallback on transport errors,
  corrupt-cache redownload, manual upload/selection with path/symlink/size
  safety, manifest scan/remove helpers; 13 offline fake-transport tests;
  fmt/test/clippy pass.
- S5-06 (2f9203a, task commit 9efb703): `glue_sa3::filter::{eval,options}`
  evaluator over `Sa3Tdoc` rows with legacy left-to-right boolean operators,
  negation/comma-OR/regex contains/agenda exact semantics, eager errors and
  simple-OR/AND fallback chain, retained/ignored fields, tokenization-failure
  fallback, Python-regex limitation documented, order-preserving indices and
  options wrappers/JSON; 9 tests; fmt/test/clippy pass.
- S5-07 (57682f4, task commit 09fa945): `glue_sa3::table` contribution
  table selection (all/own/others/company case-insensitive Source rules),
  legacy title/context rules, case-insensitive stable sorting with blanks
  last, optional additive grouping (default legacy byte-identical), exact
  legacy Markdown rendering (header/footer/columns/links/pipe escaping/blank
  Comment+Status), injected timestamp/timezone, atomic path-safe save with
  `{meeting}_table_{timestamp}.md`; 14 tests; fmt/test/clippy pass.
- S5-08 (c726335, task commit 1c31afe): `glue_sa3::downloads` TDoc
  validation/dedup, pure listing-based download plan with exact extension
  precedence `.doc`/`.docx`/`.pdf`/`.zip` and fallthrough on transport
  failure, injected `RemoteTransport` execution under downloads dir with
  path/symlink containment, `DownloadOptions` skip-unchanged/force/max_bytes,
  per-item deterministic summary with `all_failed`, optional delay, no
  network in tests; 12 offline tests + 2 unit tests; fmt/test/clippy pass.
  M-network remains not run.
- Phase 5 API/UI/MCP exploration completed: exact legacy route/HTML/MCP
  behavior and recommended S5-09..S5-15 designs recorded in run notes;
  decisions to apply: preserve legacy 6-key `/api/status` on public route,
  keep generic manifest on `/internal/v1/status`, in-memory selected meeting,
  operator+CSRF on public mutations, cached-index metadata search/fetch
  (no PDF extraction initially), deterministic OpenAPI 3.0.3 and minimal MCP
  stdio/loopback JSON-RPC without new MCP dependencies.
- S5-09 (9545eb8, task commit 5dc6c93): `glue_sa3::{control,runtime,operations}`
  with `<state_dir>/operations.db` core migrations/event source `sa3`,
  startup orphan reconciliation, synchronous lock/operation/event runner
  (`sa3.workbooks`/`sa3.downloads`, no row when locked, bounded failure
  events), in-memory selected meeting/index state, read-only read models
  (`list_meetings`, cached index, filter rows/options, table build/render,
  metadata search/fetch over cached indexes, legacy + typed status), and
  persisted operations (refresh/load/upload/remove/download/save table);
  11 fake-transport runtime tests; fmt/test/clippy pass.
- S5-10/S5-14 assigned in parallel with disjoint crate scopes (glue-web vs
  glue-sa3::mcp + glue-cli); Cargo.lock changes are restored in task commits
  and regenerated by the orchestrator.
- S5-14 (b7a2e80, task commit 874e3c1): pure sync `glue_sa3::mcp` JSON-RPC
  2.0/MCP core (initialize/protocol version negotiation, notifications,
  ping, tools/list, tools/call, batch/error codes, tool registry backend
  seam, empty registry until S5-15) and `glue mcp` CLI with stdio default,
  loopback-only `--http 127.0.0.1:<port>` axum transport, config/role
  validation and no stdout logs; 9 protocol + 5 CLI process tests; fmt/test/
  clippy pass. Orchestrator added `glue-sa3` to root workspace dependencies
  and normalized glue-cli. Existing `hub_pulls_peer_events...` process test
  flaked once under parallel load (connection reset) and passed on rerun.
- S5-10 (2b5ebee, task commit d65ebb4): AppState Role::Sa3 runtime
  construction/injection/accessor; legacy public SA3 routes `/health`
  (crate version), exact 6-key `/api/status` (no network), `/meetings`
  (limit default 20/0=all, legacy envelope), `/filter_options`,
  `/table` (legacy errors/404/text-plain Markdown), `/webui`/`/` SSR
  Askama page with shared shell/no inline style/script, legacy form actions
  and messages, operator+CSRF on POST mutations, open GET/table; 7 offline
  route tests; orchestrator normalized glue-web workspace dep and updated
  `glue-cli` process test to accept legacy SA3 public manifest while keeping
  generic internal manifest checks. Full workspace fmt/test/clippy/TS pass.
- S5-15 (529c6d6, task commit 23b6dd2): real MCP tools in
  `glue_sa3::mcp::tools` registered by `glue mcp`: `meetings` (list/limit/
  refresh over runtime archive), `table` (legacy Markdown/error shapes over
  cached/selected index), `search` (real case-insensitive metadata search
  across fields with legacy result keys/limits), `fetch` (TDoc metadata/
  archive URL/artifact availability, no dummy/example.org), structural arg
  validation via -32602, domain errors via `isError` + legacy error shapes,
  deterministic compact JSON/structuredContent; 5 library + 2 CLI process
  tests (stdio + loopback HTTP); fmt/test/clippy pass.
- S5-16 (cd5722a, task commit f02003c): NixOS `services.glue.sa3` explicit
  archive settings (`ftpServer`, `ftpPort`, `basePath`, `syncPath`,
  `myCompany`, `timeoutSecs`) generated into `[sa3]` TOML with Rust-matching
  validation assertions; flake module-eval verifies custom/default generated
  fields and invalid-config assertion failures; SA3 process test covers legacy
  `/health`, six-key `/api/status`, shared-shell `/webui` without inline
  style/script and `/table` invalid JSON error without network;
  `docs/decisions/SA3_CONFIG_AND_MCP.md` documents config/Nix, Tkinter
  retirement, real MCP tools and stdio/loopback HTTP usage. Verified cargo
  test/clippy glue-cli, `nix build .#checks.x86_64-linux.module-eval
  --offline`, `nix flake check --offline --no-build`; full offline flake check
  also passed in task session. Workspace tests/clippy/fmt pass after merge.
- S5-11 (a16aefb, task commit 8a3ddae): `glue-web::sa3_api` typed public
  `/api/v1` routes (status/health, meetings list/refresh, indexes, index
  load/upload/delete, filter options/filter rows/tdocs, table/save, search,
  fetch, downloads plan/execute, operations/events) with typed error shape
  and operator+CSRF on mutations; internal `/internal/v1/sa3/...` routes
  mounted only on internal router; deterministic OpenAPI 3.0.3 JSON (cached
  bytes, x-mcp-tools/x-internal-api metadata); bounded bodies (1 MiB JSON,
  64 MiB upload); 10 offline tests; fmt/test/clippy pass.
- S5-12 (504ceeb, task commit e726d87): SA3 SSR web UI expansion: bounded
  manual multipart upload action with auth/CSRF, structured filter builder
  (3 condition rows, negation, AND/OR, comma-aware values) + advanced text
  mode over shared AST with deterministic mode precedence, contribution
  table preview/save (all/own/others/company, group/sort) with safe bounded
  `/webui/tables/...` download, filtered TDoc checkbox selection + download
  summary via runtime, cached index/status/operations/events display,
  data-sa3-* hooks for TS; 5 new UI tests + updated CSRF assertion;
  fmt/test/clippy pass.
- S5-13 (9fe8a23, task commit 1598842): `web/src/sa3.ts` pure helpers
  mirroring Rust filter text/quoting and TDoc selection state, plus DOM
  island for builder add/remove rows, live generated-filter preview,
  opt-in sync to advanced textarea, select-all/indeterminate/count hooks
  guarded for SSR/no-JS; `web/tests/sa3.test.ts` (23 TS tests total),
  rebuilt deterministic `web/dist/app.js`; typecheck/test/build + glue-web
  tests pass. Server row-capacity mismatch (3 vs TS 8) handled as small
  integration fix: `WEBUI_INITIAL_FILTER_ROWS=3`/`WEBUI_MAX_FILTER_ROWS=8`,
  server parses all 8 rows while initial render stays 3; glue-web sa3_routes
  tests + clippy pass. S5-17 final gate assigned.
- S5-17 (e718302, task commit b9abf0c): synthetic `fixtures/sa3/` corpus
  (two deterministic xlsx indexes + workbook/filter/table/manifests/
  downloads/mcp/openapi goldens + README provenance), `phase5_goldens.rs`
  (7 replay tests + ignored regeneration), normalized OpenAPI golden test +
  8-row structured builder test, `examples/sa3_bench.rs` (baseline 3.93 MiB
  ≤50, heavy peak 71.23 MiB ≤300 on 10k-row synthetic index),
  `docs/parity/SA3.md` mapping all rows with deviations/manual gaps. Full
  gate passed: cargo fmt/test/clippy, web typecheck/test/build, nix
  module-eval + offline flake check (full offline build passed in task
  session). Phase 5 exit gate complete.
- S6-03 (1b4d762, task commit af88101): embedded exact legacy Mirko SQL
  migrations 0001..0007 under `glue-meetings/migrations/`, legacy
  `schema_migration` + `PRAGMA user_version` runner with consistent v7
  adoption/no writes, transactional upgrades/rollback, metadata
  reconciliation, newer-schema rejection, schema validation helpers, and
  `MirkoDb` writable/read-only connection helpers with FK/WAL/NORMAL/busy
  timeout pragmas; 15 offline synthetic tests incl. FTS5, v7 adoption and
  v5/v6 upgrades; fmt/test/clippy pass. S6-04 assigned in parallel with
  still-running S6-01.
- S6-01 (0aea2f3, task commit da61cb5): `glue_meetings::policy` four-part
  model (IdentityPolicy/TagMatchMode/TdocLexicalPolicy/TextContext/
  AgendaDialect/RemoteLayout), explicit non-regex TDoc scanner with
  SA3 (2+4) certified/SA2 (2+5) lexical/SA1 templates, context restrictions
  (bare forms only FilenameHint/ManualLink), legacy separators/prior years/
  boundaries/canonicalization, legacy tag normalization/extraction/first-tag
  compatibility, legacy v1 policy synthesis with overrides; 19 table tests;
  fmt/test/clippy pass. S6-02 assigned in parallel with still-running S6-04.
- S6-04 (9c3ab45, task commit e0747df): `glue_meetings::blobs` content-
  addressed SHA-256 `BlobStore` (validate digest, has/size/read/list,
  add_bytes/add_file streaming temp+fsync+0600+atomic rename, dedup with
  existing verification, in-process concurrency serialization), strict
  POSIX relative path validation, symlink-safe containment read/write,
  atomic contained writes, relative mirror symlink materialization; 13
  tests; fmt/test/clippy pass. S6-05 assigned in parallel with still-running
  S6-02.
- S6-02 (c137369, task commit dfda220): `glue_meetings::config` legacy v1
  meeting.json typed model/validation/defaults/unknown-key warnings+raw
  preservation/legacy lineage-string normalization/password xor env/
  redaction/public vs persisted JSON/policy synthesis+override/merge-safe
  serialization; `glue_meetings::folder` portable layout create/open/
  update/reload, atomic 0600 writes, S6-03 DB open/migration, symlink
  rejection, partial-create cleanup, redacted Debug. 32 config + 28 folder
  tests; fmt/test/clippy pass. S6-06 assigned in parallel with still-running
  S6-05.
- S6-05 (433d9d1, task commit dd9a545): synthetic `fixtures/mirko/`
  corpus (README provenance; 23 policy cases + tag/first-tag cases;
  minimal/full/legacy lineage/unknown-key/tags+override configs; synthetic
  agenda HTML + allocation JSON/xlsx; 25 filename corpus cases; mbox/EML
  tree/Thunderbird fixtures + inventory; goldens README), shared
  `tests/support` builders (xlsx, v7 DB/seed, mbox helpers) and
  `tests/fixtures.rs` replay/validation tests. Orchestrator integration fix:
  moved `meeting_tags`/`policy` to root per S6-02 parser, replayed all config
  fixtures through S6-02 MeetingConfig; fixtures tests + clippy pass.
- S6-06 (7b7b2da, task commit eeed921): `glue_meetings::manifest` pure
  diff/new/changed/unchanged/missing/returned with legacy minute-vs-precise
  mtime rules, size/identity changes, pending lazy-draft preservation,
  endpoint/path isolation, deterministic ordering; `ManifestStore`/connection
  helpers over `remote_entry` with missing_since retention/clearing,
  fetch_state/blob_hash preservation, transaction-safe record/mark_cached/
  set_fetch_state; `sync_state` load/upsert/attempt helpers; 22 tests;
  fmt/test/clippy pass. S6-07/S6-10 assigned in parallel with module stubs
  predeclared for remaining Phase 6 work.
- S6-07 (e0819bd, task commit bf9626c): `glue_meetings::transport` adapter
  trait + config mapping from SourceSettings (ftp/ftps explicit, https,
  local read-only contained root, public as remote; implicit FTPS rejected;
  password/env resolution redacted; no network at construction),
  NativeMeetingTransport over glue-3gpp with route-aware base path joins,
  listing conversion to manifest entries with legacy mtime strings/dir
  filtering/unsafe-name rejection, download outcomes/error mapping/
  retryability; lftp boundary documented deferred. 10 tests; fmt/test/
  clippy pass. S6-11 assigned in parallel with still-running S6-10.
- S6-10 (b129815, task commit 6e475f1): `glue_meetings::scheduler` adaptive
  polling: inclusive meeting-window active checks with injectable
  MeetingClock/fixed offsets (IANA tzdb unresolved without clock), legacy
  meeting/idle/mail intervals, capped exponential backoff, deterministic
  jitter sources, next-due calculation with auto_sync off behavior,
  SyncScheduler success/failure state machine and persistence into
  manifest SyncState via connection helpers; 19 tests; fmt/test/clippy pass.
  S6-11/S6-15 assigned in parallel.
- S6-15 (559d43c, task commit c47e739): `glue_meetings::ingest::filename`
  policy-driven legacy filename parser (tiers 0–4, normalization, draft
  prefix/canonical/hint-before-primary, attached/trailing revisions/versions,
  hint phrases/kinds/separators/self-reference, shortcuts, malformed issues,
  bare 4/6-digit expansion via policy/series prefix, SA2/custom-family
  generalization) and serde `FilenameInfo`; replays all 25 corpus cases
  plus tables; 8 tests; fmt/test/clippy pass. S6-17 assigned in parallel
  with still-running S6-11.
- S6-17 (f06d057, task commit 57cbb1f): `glue_meetings::ingest::mail_subject`
  pure policy-driven subject parser: all detected meeting tags with raw/
  canonical/ordinal/byte offsets/first flag, first-tag compatibility
  (`matches_policy`/`accepted_by`, future AnyDetected), normalized thread key
  (reply prefixes/whitespace/casefold, tags retained), bracket agenda items
  excluding KI#, policy Mail-context TDoc extraction (SA3/SA2 widths, no bare
  numbers), working/document revision and filename hints via S6-15, legacy
  inference object, serde; 10 tests incl. 13-message corpus subject replay;
  fmt/test/clippy pass. S6-18 assigned in parallel with still-running S6-11.
- S6-11 (59dc98f, task commit 23b35cc): `glue_meetings::ingest::agenda_html`
  policy-driven tolerant HTML parser (tag soup/misclosed TD/TH/header without
  TR/entities/tooltips/encoding UTF-8/meta/cp1252 fallback), shared
  `interpret_rows` with AgendaCell/MappedCell, normalization helpers,
  vocabulary/column alias resolution via policy, continuation agenda/topic,
  inferred_open issues, TDoc/zip anchor extraction via policy, raw maps,
  timestamp extraction; 14 tests incl. synthetic fixture replay; fmt/test/
  clippy pass. S6-12 assigned in parallel with still-running S6-18.
- S6-12 (ae47ef7, task commit d109ec3): `glue_meetings::ingest::agenda_lineage`
  LineageEdge/derived revision_of/merged_into/based_on edges from
  Replaces/Replaced-by with legacy baseline inference, ambiguous baseline,
  standalone Replaces, missing/duplicate issues, self-reference handling,
  dedup/sort; LS title token/stopword/prefix similarity with SequenceMatcher
  parity, policy thresholds/margin, confidence rounding; combined
  enrich/parse_agenda_with_lineage APIs merging inferred_open + lineage
  issues; 11 tests incl. fixture replay (9 edges/5 issues); fmt/test/clippy
  pass. S6-14 assigned in parallel with still-running S6-18.
- S6-18 (990c1bd, task commit 35c64d9): `glue_meetings::mail::source`
  local mailbox reader: mbox file/tree + Thunderbird `.sbd` recursion with
  `.msf`/hidden skip, EML file/tree, pure-Rust RFC2047/Q-B/QP/base64/
  charset/HTML-strip/multipart/address/date/Message-ID/References parsing
  with bounded limits and malformed recovery, normalized Raw/ParsedMailMessage
  boundary with raw hashes/attachments metadata, serde MailSourceState
  cursors (mbox file identity/prefix hash/complete-message offset, partial
  tail deferral, append/truncate/rotation reset; EML tree size/mtime/hash)
  and scan APIs; 11 fixture/incremental/decoder tests; fmt/test/clippy pass.
  S6-19 assigned in parallel with still-running S6-14.
- S6-14 (33ef0b4, task commit f0ee6ff): `glue_meetings::ingest::excel`
  policy-driven allocation workbook parser over glue-3gpp workbook: sheet
  preference marker, first-40-row header detection/aliases/reordered/
  duplicate/unknown columns, blank-run/max-row limits, typed cell conversion
  (booleans/numbers/formulas/dates), Decision=withdrawn -> wdrn=Yes,
  lineage columns via policy, shared interpret_rows, fixture replay +
  error/sheet/header tests; 15 tests; fmt/test/clippy pass. S6-13 assigned
  in parallel with still-running S6-19.
- S6-19 (81c9b6a, task commit c5d30d2): `glue_meetings::mail::ingest`
  session mail consumer: MailIngestor over MeetingFolder/MirkoDb/BlobStore/
  policy, first-tag compatibility/AnyDetected scoping, raw/body blob copies,
  Message-ID dedup/fallback, References/In-Reply-To + normalized-subject
  threading, subject 0.9/body 0.5 mentions via policy Mail context,
  provisional TDocs, email_fts indexing, durable cursor states in
  meeting_meta atomically with DB rows, foreign prune preserving user/
  tracked/artifacts/assertions/conflicts/notes/status/hidden; 9 fixture/
  incremental/prune tests; fmt/test/clippy pass. S6-08 assigned in parallel
  with still-running S6-13 (sync module stub added to lib.rs).
- S6-13 (bc994cd, task commit 87dc5a7): `glue_meetings::ingest::agenda`
  AgendaIngestor over MirkoDb/MeetingFolder: content-hash ingest_run
  idempotence/force, HTML authoritative TDoc upsert vs Excel gap-fill
  precedence preserving HTML/user fields, raw_meta legacy shape, append-only
  lineage/decision assertions with supersession/verification/retirement,
  HTML conflict reconciliation (open/merge/close + lineage issue mapping),
  list_conflicts/helpers, select_latest_agenda ordering/pattern; 15 fixture/
  precedence/idempotence/conflict tests; fmt/test/clippy pass. S6-16 assigned
  in parallel with still-running S6-08.
- S6-16 (7266b14, task commit 7426ed9): `glue_meetings::ingest::filename_ingest`
  FilenameIngestor over MirkoDb/MeetingFolder/policy: scans legacy
  working_draft/inbox_document artifacts, parses filenames via S6-15,
  merges filename_parse into artifact.raw_meta, attaches primary TDoc,
  creates provisional TDocs (state_source=filename), inserts inactive
  based_on ghost assertions source=filename (confidence capped 0.7,
  duplicate-suppressed), reports unfiled paths/issues, discover_new_numbers
  for provisional TDocs, single transaction rollback; 11 tests; fmt/test/
  clippy pass. S6-26 assigned in parallel with still-running S6-08.
- S6-08 (d86abfc, task commit 6bae26e): `glue_meetings::sync` Syncer over
  MeetingFolder/transport/blob store/manifest: configured drafts/inbox/root
  paths, safe filtering, manifest diff, lazy draft pending artifacts vs eager
  downloads, content-addressed blob cache with temp staging/publish-before-
  commit, artifact classification/upsert/raw_meta, observation kinds
  created/changed/metadata_changed/deferred/fetch_failed/missing/returned,
  missing retention/return, failed fetch rows, per-path transactional
  commits, serde SyncReport counts/results/failures/health/last_error;
  16 integration + 2 unit tests; fmt/test/clippy pass. S6-09 assigned in
  parallel with still-running S6-26.
- S6-26 (bac6f4d, task commit 74a0500): `glue_meetings::settings` partial
  SettingsPatch model with unknown/immutable field rejection and atomic
  raw-preserving persistence, PasswordUpdate Keep/Set/SetEnv/Clear write-only
  semantics with redacted Debug/public views/configured flags, SettingsView;
  lineage views CRUD/select/replace with legacy filter normalization and
  active fallback; config SourceSettings Debug also redacts password_env;
  9 tests; fmt/test/clippy pass. S6-20 assigned in parallel with still-running
  S6-09.
- S6-09 (62c5b0b, task commit 57f1e70): `glue_meetings::sync` additive
  on-demand/lineage-neighbour artifact fetch with blob reuse/observation/
  fetch_state transitions, bounded retry for retryable transport errors with
  deterministic backoff/injectable sleeper, precise mtime refresh for tracked
  coarse-mtime artifacts integrated into sync, FetchResult/PreciseMtimeReport
  serde reports; 13 tests; fmt/test/clippy pass. S6-22 assigned in parallel
  with still-running S6-20.
- S6-20 (859283f, task commit 777d2f7): `glue_meetings::repository::tdocs`
  read models: list_tdocs legacy filters/order, get_tdoc nested detail with
  artifacts/notes/emails/assertions/status/hidden/merged_from, get_draft,
  timeline sequenced events, list_mail/search_mail (FTS + LIKE fallback),
  get_mail/get_mail_record/get_mail_in_folder with mentions/thread/blob
  helpers; serde structs matching legacy JSON, typed errors; 8 tests;
  fmt/test/clippy pass.
- S6-22 (245c61e, task commit 183e524): `glue_meetings::repository::collab`
  read-only models: discovery (provisional TDocs/ghost hints/agenda-only
  mail with evidence), notifications with legacy refs/seen flags/only_unseen,
  user_actions/log filters/order, sync_status legacy fields + all states/
  artifact/remote counts/mail summary; 3 unit + 8 integration tests;
  fmt/test/clippy pass. S6-21/S6-23 assigned in parallel.
- S6-23 (9f3de72, task commit eeaa9bc): `glue_meetings::repository::mutations`
  with savepoint transactions/audit: set_tracked active lineage component
  expansion/selective untrack, notes add/update/delete validation/audit,
  node status/hidden upsert/clear, mark_notifications_seen idempotent,
  exported record_user_action; typed MutationError/NodeStatus/TrackResult;
  8 tests; fmt/test/clippy pass. S6-24 assigned in parallel with still-running
  S6-21.
- S6-21 (700fbac, task commit dba013b): `glue_meetings::repository::lineage`
  read model: active edge_current vs include_inactive assertions, tracked_only
  endpoint preservation, draft nodes `draft:<id>` + has_draft edges,
  node/edge legacy fields + additive metadata/merged_from, edge email
  attachment scoring 3/2/1 with kind priority and date/id order, read-only
  typed errors; 9 synthetic tests; fmt/test/clippy pass. S6-25 assigned in
  parallel with still-running S6-24.
- S6-24 (b19e93c, task commit da4c7b6): `glue_meetings::repository::assertions`
  manual assertions with validation/idempotence/HTML reconciliation/conflict
  open/merge/audit, assertion state/list/supersession, conflict resolve
  accept_html/keep_mine/repair with winner/loser muting and TDoc decision
  projection, discovery promotion (provisional track + filename ghost
  promotion); typed errors/savepoints; 15 tests; fmt/test/clippy pass.
  S6-31 assigned in parallel with still-running S6-25.
- S6-25 (6195684, task commit c3abec0): `glue_meetings::export` deterministic
  Markdown render/export with legacy options (tracked/agenda filter/include
  sections), header/freshness/counts/summary table/Mermaid active+inactive
  branches/detail sections/escaping/trimming, atomic 0600 exports filename;
  reingest_latest_agenda from cached agenda artifact blob via S6-13,
  finalize meta flags/export/mirror ordering/idempotence, materialize_mirror
  safe relative symlinks/replacement/skip missing blobs; 12 tests incl. four
  pinned Markdown goldens; fmt/test/clippy pass. S6-27 assigned in parallel
  with still-running S6-31.
- S6-31 (39e6eba, task commit 2e02e91): `glue_meetings::lineage::filter`
  legacy LineageFilters serde/normalization/parsing, case-insensitive
  agenda/type/state/source matching, comma source splitting, agenda natural
  ordering/topic labels, filter_matches/filter_lineage/visible_lineage,
  hidden_by_controls, html/tracked connected sets, draft chaining with edge
  splicing/shared segments/email distribution and deterministic ordering;
  17 tests replaying legacy TS cases; fmt/test/clippy pass. S6-32 assigned
  in parallel with still-running S6-27.
- S6-32 (3bf793e, task commit 0007462): `glue_meetings::lineage::layout`
  deterministic layout engine/DTOs: legacy constants/options, Kahn
  longest-path depths with tie-breaks/cycle bounds, numeric agenda bands,
  contiguous lanes, baseline/revision lane inheritance, group boxes, canvas
  width/height/label reservation, straight/cubic edge geometry and mail
  markers/styles; 13 synthetic tests replaying legacy layout cases; fmt/test/
  clippy pass. Intentional numeric agenda band ordering documented.
- S6-27 (e92a43d, task commit 66ff034): `glue_meetings::runtime`
  SessionRuntime/MeetingRuntime over MeetingFolder with portable sidecar
  `<folder>/operations.db` (core ops/events, event source meeting), locks at
  `<folder>/logs/locks` resource session, startup orphan reconciliation,
  serialized operation runner with bounded errors/events, legacy sync cycle
  (sync → latest Excel → latest agenda → filename → mail ingest) with
  graceful degradation and sync_state health/next_due, typed
  fetch/upload/ingest/export/finalize/mirror operations, read-only
  status/health; 7 tests; fmt/test/clippy pass. S6-28 assigned.
- S6-28 (2bf9736, task commit 248cfb0): `glue_meetings::artifacts`
  ArtifactService metadata/list with SHA-256 verified availability/media types,
  bounded streaming/chunk/range reads with digest verification and typed
  errors, safe contained materialization copy/symlink under mirror/imports/
  exports, allow-listed open service (owned roots/kind/extension, headless
  default no OS opener), safe atomic upload/import into imports/ with
  filename sanitization/size limit/no overwrite; 6 tests; fmt/test/clippy
  pass. Orchestrator added glue-meetings workspace dependency; S6-29
  assigned.
- S6-29 (0905fe3, task commit 15b69b6): session internal router in
  `glue-web::session` + AppState SessionRuntime wiring/auth fail-closed,
  legacy `/api/...` read/write routes with session auth/CSRF, artifact
  streaming/range/open, live `/api/events` SSE with Last-Event-ID/keepalive,
  generic internal health/status/events preserved, structured cookie path
  helper; CLI `glue meeting --session <id> --config` runner + RoleFixture
  session folder/auth; 6 session route + 3 session CLI tests; full workspace
  fmt/test/clippy pass. S6-30 assigned.
- S6-30 (05766b0, task commit bde7ce6): `glue_meetings::api` typed session
  DTOs + `glue_web::session_api` authenticated `/api/v1` router (reads for
  status/meeting/tdocs/drafts/timeline/lineage+layout/views/mail/discovery/
  conflicts/log/notifications/sync-status/settings/artifacts/export, typed
  mutations sync/fetch/track/assertions/conflicts/notes/status/hidden/
  settings/views/excel/finalize/seen, artifact metadata/content/range/open,
  SSE envelope) and deterministic OpenAPI 3.0.3 document with golden
  fixture `fixtures/mirko/goldens/session_openapi.json`; 7 tests; full
  workspace fmt/test/clippy pass. S6-33 assigned.
- S6-33 (2e7eec7, task commit a579884): `glue-web::session_ui` SSR shell/
  pages/tabs (lineage with Rust layout JSON + no-JS fallback table, detail/
  draft/mail/conflict/notification/log/discovery/settings panels), no-JS
  forms for sync/track/fetch/notes/status/hidden/conflict resolve/assertions/
  notifications/settings/lineage views/export/finalize/import excel/promote
  with auth+CSRF redirects, data-mirko-lineage hooks for TS; 5 session UI
  tests; fmt/test/clippy pass. S6-34 assigned.
- S6-34 (9550640, task commit 251c17e): `web/src/mirko.ts` thin SVG
  lineage island: safe layout/tabs JSON parsers, camera/viewBox/zoom/pan
  clamping, Rust geometry -> SVG path/model builders, node/edge/agenda/
  mail marker rendering via createElementNS/textContent (no innerHTML/inline
  handlers), selection/hover/keyboard/pan/zoom/mail tooltip/dialog, SSR
  fallback preserved unless render succeeds, base-path aware URL helpers;
  19 Mirko TS tests (43 total), deterministic rebuilt `web/dist/app.{js,css}`;
  typecheck/test/build + glue-web tests pass; browser smoke manual not run.
  S6-35 final Phase 6 gate assigned.
- S6-35 (5c5da64, task commit 65cd8a6): `fixtures/mirko/goldens/phase6/`
  synthetic golden corpus (policy equivalence, legacy config/DB migration,
  lineage/filter/layout, two exact Markdown exports, local G-MAIL subset),
  `phase6_goldens.rs` (5 replay tests + ignored regeneration),
  `examples/mirko_bench.rs` (sync cycle 1.44s, final peak 11.80 MiB ≤75/300),
  `docs/parity/MIRKO.md` mapping all rows with deviations/manual gaps.
  Full gate passed: cargo fmt/test/clippy, web typecheck/test/build, nix
  module-eval + offline flake check. Phase 6 exit gate complete. Task noted
  disk-space pressure on root filesystem; build target redirected outside
  repo during task, no repo files affected.
- S7-01 (ce787cf, task commit ff9635b): glue-core `MeetingsConfig` optional
  trash/logs/locks paths, supervisor limits/backoff/health/mail/gateway
  settings, session runtime id/slug/prefix/credential_hash(redacted Debug)/
  supervisor sockets, `MeetingsPaths::from_config/from_state_dir` canonical
  resolution, HubConfig `mirko_public_url` validation and
  `supervisor_socket()` helper; 4 new config tests; fmt/test/clippy pass.
  S7-05 assigned in parallel with still-running S7-03.
- S7-03 (c04ec1a, task commit 9544318): `glue_meetings::supervisor`
  models/registry: core+supervisor v2 schema sessions/session_credentials
  with constraints/indexes, idempotent migration/upgrade, WAL/FK/busy
  timeout/read-only reads, task runner open/reconcile, session CRUD/list/
  routable/lifecycle transitions/display+metadata cache with immutability,
  redacted credential hash set/get/delete, trash/purge with cascade,
  bounded events without hashes, validation; 16 tests; fmt/test/clippy pass.
  S7-04 assigned in parallel with still-running S7-05.
- S7-04 (0d0b1f5, task commit 1376bbe): `glue_meetings::supervisor::credentials`
  pure-Rust HMAC/PBKDF2-SHA256 known-vector-tested, versioned hash format
  `pbkdf2-sha256$iterations$salt$digest` (default 210k, 16B OS salt),
  redacted 24-char unambiguous one-time password, typed errors, constant-time
  compare, needs_rehash, registry set/verify/reset helpers (missing/trashed/
  credential-less false), redaction tests; 9 tests; fmt/test/clippy pass.
  S7-07 assigned in parallel with still-running S7-05.
- S7-05 (0160ef6, task commit a382407): `glue_web::gateway` streaming
  Unix-socket HTTP/1.1 proxy: bounded request/header/concurrency limits,
  hop-by-hop stripping/Host rewrite, prefix strip + path traversal/control
  validation, streaming request/response bodies (Content-Length/chunked/
  connection-close/no-body), SSE immediate flush + X-Accel-Buffering no,
  multiple Set-Cookie preservation, client-disconnect upstream abort,
  400/413/502/503/504 generic errors; 10 fake-upstream tests; fmt/test/
  clippy pass. S7-07 assigned.
- S7-07 (6424767, task commit 19515d4): `glue_meetings::supervisor::trash`
  TrashStore over sessions/trash roots/registry: validation/containment/
  symlink rejection, optional stop hook, atomic timestamped rename with
  collision suffix/cross-device error/rollback on registry failure, registry
  trash state/event; purge only trashed with exact slug confirmation,
  bounded safe recursive deletion (symlinks unlinked not followed), missing
  folder warning, folder-before-registry ordering, credential cascade/event,
  central/sibling dirs untouched; 13 tests; fmt/test/clippy pass. S7-14
  assigned in parallel with still-running S7-06.
- S7-14 (b5e40fe, task commit 0449281): `glue_meetings::mail::{schema,blobs,store}`
  central mail DB at mail_store_dir/mail.sqlite (embedded migration v1,
  mail_sources/source_files/messages/message_tags/occurrences tables/indexes/
  FK/checks, WAL/FK/read-only helpers), MailBlobStore over BlobStore
  (raw/body dedup, verified reads/audit), CentralMailStore insert_message
  with hash validation/blobs-before-DB/dedup/idempotent occurrences/all tags
  first-flag validation, query helpers by tag/occurrence cursor/source/
  message, source-file state, storage report/blob verification; 11 tests;
  fmt/test/clippy pass. S7-15 assigned in parallel with still-running S7-06.
- S7-06 (77a8973, task commit b8b95e1): `supervisor::lifecycle`
  LifecycleManager with injectable spawner/process-table/probe/clock/
  sleeper/config provider and real CommandSessionSpawner (fixed argv, no
  shell, logs), ProcProcessTable (/proc starttime+boot id, identity-checked
  TERM/KILL), UnixSocketHealthProbe; spawn/stop/restart/adopt/reconcile/
  supervise, bounded exponential backoff/max attempts/failed config state,
  stale socket cleanup, per-session locks, bounded log tails, events;
  additive registry `mark_failed_without_process`; rustix dep; 25 tests;
  fmt/test/clippy pass. S7-08 assigned in parallel with still-running S7-15.
- S7-15 (ed67314, task commit 677cb81): `mail::{sources,migration}` plus
  additive root `MeetingConfig.mail_sources` selection field: named source
  CRUD/validation/revision fingerprint/scan health/reload/session resolution,
  removal retains central mail/cursors, kind/path edit clears cursors;
  legacy mbox/eml config migration deterministic naming/reuse/idempotence,
  missing path warning, atomic config update preserving unknown/legacy keys;
  10 tests; fmt/test/clippy pass. S7-16 assigned in parallel with still-running
  S7-08.
- S7-16 (30ed22d, task commit 96c05b7): durable central cursor bridge in
  `mail::source`: load per-file `mail_source_files` state into mbox/EML/
  Thunderbird cursors, scan_durable_source returning pending cursor batch,
  status/inode/prefix/offset/reached_eof/oversize round-trip, stale-row
  cleanup with scan-limit protection, bounded errors, atomic
  apply_cursor_updates_tx + convenience apply, inode-based matching for
  loaded mbox cursors without breaking in-memory dev:inode behavior; 7 tests;
  fmt/test/clippy pass. S7-17 assigned in parallel with still-running S7-08.
- S7-08 (a6a138b, task commit f76df4e): `supervisor::{runtime,api}`:
  SupervisorRuntime from config/paths/parts with dir/path validation,
  session-admin lock, reconcile/supervise/shutdown, injectable admin client/
  pbkdf2/public base; typed create/list/get/status/logs/edit (atomic
  config write + restart/rollback)/reset credential/lifecycle/delete/purge/
  triggers/status summary; OTP-only results redacted, no secrets in events;
  14 tests; fmt/test/clippy pass. S7-09 assigned in parallel with still-running
  S7-17.
- S7-17 (7d85c0d, task commit eb217d2): central ingestion in
  `mail::ingest` (`CentralMailIngestor` over `CentralMailStore`, named/all/
  selection helpers, injected options/clock) + additive `store` prepare/
  insert_prepared_message_tx helpers: parses reader messages once, retains all
  parsable incl untagged/foreign/recovered, all subject tags ordinal/first,
  metadata/threading/blobs, dedup raw message/occurrence idempotency,
  blobs-before-DB + single transaction for messages/tags/occurrences/cursors,
  source health recording, bounded diagnostics/batch continuation; 9 tests;
  fmt/test/clippy pass. S7-18 assigned in parallel with still-running S7-09.
- S7-09 (75858c4, task commit 85e09ac): `glue-web::meetings_api` internal
  session-admin routes (`/internal/v1/meetings` status/sessions CRUD/status/
  logs/edit/reset-credential/start/stop/restart/retry/delete/purge/triggers)
  with spawn_blocking, JSON/query validation, OTP-only no-store responses,
  redacted Debug, typed error/status mapping; AppState supervisor runtime
  field/constructor/accessor, WebError variant, build_role_app_with_supervisor,
  internal router merge only for MeetingsSupervisor; 10 tests; web+cli
  fmt/test/clippy pass. S7-10 assigned in parallel with still-running S7-18.
- S7-18 (4b04d2f, task commit 19d9db9): `mail::service`
  CentralMailService from config/store dir with reload fingerprint cache,
  serialized scan cycles/named scans, background scan worker handle
  (immediate cycle, interval, stop/join/drop), health with storage/source/
  worker/cycle status and metadata blob audit, explicit full verify_storage,
  explicit confirmed prune_older_than (cutoff/dry-run/cascade/safe orphan
  blob GC, sources/cursors retained) and prune_orphan_blobs; 13 tests;
  fmt/test/clippy pass. S7-02 assigned in parallel with still-running S7-10.
- S7-10 (6d5a34b, task commit de6661f): `hub_mirko` Hub operator UI/API:
  `/meetings` list/status/create, detail status/logs/edit/reset/start/stop/
  restart/retry/sync/finalize/fetch/export/delete/purge, one-time password
  result pages with no-store and no URL/log leakage, purge exact-slug local
  precheck + supervisor forwarding, friendly errors/unavailable, Hub nav;
  `/api/v1/meetings` JSON proxy endpoints with operator auth/CSRF/body limits
  and status mapping; 8 tests; web+cli fmt/test/clippy pass. S7-19 assigned in
  parallel with still-running S7-02.
- S7-02 (e7caac1, task commit 7ce41d5): synthetic Phase 7 fixtures:
  `fixtures/mail` (shared mbox/EML/Thunderbird corpus, ignored files, raw
  cross-source duplicate, sources.json manifest) and
  `fixtures/mirko/phase7` (legacy mail configs, migration/session/selection
  metadata, READMEs) plus 4 offline fixture validation tests; fmt/test/clippy
  pass. S7-11 assigned in parallel with still-running S7-19; S7-23 assigned
  in parallel (S7-11 dispatch deferred until S7-19/S7-23 glue-cli conflict
  clears).
- S7-19 (572bae3, task commit 9d47c0d): `glue-web::meetings_mail_api`
  supervisor internal `/internal/v1/meetings/mail` API: health, sources CRUD/
  reload/scan/files, messages list/detail, streaming raw/body blobs with
  digest/containment/symlink validation, verify-storage, explicit prune/
  orphan prune, worker start/stop; AppState mail service field/constructors/
  accessor, WebError variant, internal route merge only for supervisor, role
  injection checks; 6 tests; web+cli fmt/test/clippy pass. S7-23 integrated
  concurrently (c1d9c48, task commit cc0dadf): `glue-cli` meeting admin CLI
  (`meeting_cli`) list/show/status/logs/create/edit/reset-credential/
  start/stop/restart/retry/delete/purge/sync/finalize/fetch/export/share over
  supervisor internal Unix API, OTP only on create/reset, config/socket
  resolution, preserved session process entry; 15 tests; cli fmt/test/clippy
  pass. S7-11 dispatch now unblocked; S7-20 held until glue-web routes free.
- S7-21 assigned in parallel with S7-11 (mail consumer in glue-meetings plus
  additive occurrence-cursor endpoint/state wiring in glue-web; disjoint from
  S7-11's routes.rs health edit).
- S7-11 (62a74d5, task commit a6821a7): `supervisor::config` generated session
  runtime TOML provider (mode 0600 under state_dir/run/sessions, validated
  Role::Session config, session id/slug/prefix/credential hash/supervisor
  sockets, folder/meeting.json/socket/registry validation, cleanup helper),
  default provider wiring in SupervisorRuntime, `glue-cli::session_entry`
  preflight validation (role/public listener/session-id match/charset/socket/
  folder), session `/internal/v1/health` session_id+healthy fields; 7 config
  gen + 4 session entry tests + web health coverage; fmt/test/clippy pass.
  S7-20 assigned in parallel with still-running S7-21.
- S7-26 (a525851, task commit 7a8c20e): NixOS supervisor/Hub wiring:
  supervisor path/limit/backoff/scan/gateway options + generated [meetings]
  TOML, trash/logs/locks/run-sessions dirs/tmpfiles/ReadWritePaths, Hub
  auto peer supervisor + mirkoPublicUrl option/validation, KillMode=process
  session survival + packaged glue PATH, mail scan oneshot service/timer
  (curl supervisor internal /internal/v1/meetings/mail/scan), module
  assertions; flake module-eval fixture assertions for generated configs/
  hardening/timer/URL/invalid options; offline flake check + module-eval +
  nixfmt pass. S7-30 assigned in parallel with still-running S7-12.
- S7-12 (4140a68, task commit 251e78b): per-session credential-hash auth
  (PBKDF2 via S7-04, legacy [auth] fallback, redacted credential enum,
  spawn_blocking verify, missing auth fail closed), path-scoped cookies
  (/slug or /), prefix-aware SSR links/forms/assets/redirects/login/logout/
  API hooks, hardened next-path validation/open-redirect protection,
  credential-generation reset invalidation; 5 session_auth tests; web+cli
  fmt/test/clippy pass. S7-13 assigned in parallel with still-running S7-30.
- S7-30 (0063749, task commit b2ee26c): Phase 7 multi-session memory
  benchmark example + offline test + MIRKO.md evidence: 12 supervisor
  sessions, 3 central mail sources/320 messages, gateway 12 JSON/SSE proxy
  requests, 6 session runtimes with store-backed central mail backfill/
  idempotence; release peak 9.63 MiB (supervisor+gateway+mail 9.42 MiB),
  all targets true; in-process measurement caveats documented; fmt/test/
  clippy pass. S7-13 still running; S7-22 next after S7-13 glue-web conflict
  clears.
- S7-13 (ca33f2a, task commit 7553070): `glue-web::supervisor` dynamic public
  gateway router `/{slug}`, `/{slug}/`, `/{slug}/{*rest}` with slug/reserved/
  traversal validation, routable-session lookup, GatewayProxy prefix strip/
  streaming, generic 404/error mapping, shared proxy in AppState configured
  from gateway_max_request_bytes, injected-proxy test seam, public/internal
  route separation; 7 gateway tests; web+cli fmt/test/clippy pass. S7-27
  assigned in parallel with still-running S7-22.
- S7-22 assigned in parallel with S7-13 using disjoint session UI/settings
  files (no routes/state/lib/supervisor overlap).
- S7-22 (a8d3e54, task commit 140ba4b): session shared-mail settings/UI:
  `settings::update_mail_sources` + consumer `load_central_mail_state`,
  `/api/v1/mail/settings` GET/PUT and `/api/v1/mail/backfill` POST,
  read-only global source table/selection checkboxes/cursor-backfill status
  and trigger in Settings tab, prefix-aware redirects/CSRF/auth, client
  unavailable degradation; 3 glue-meetings + 6 glue-web tests; fmt/test/
  clippy pass. S7-25 assigned in parallel with still-running S7-27.
- S7-27 (6116bf1, task commit 01358a1): glue-cli supervisor serve runtime
  loop wiring (startup reconcile_startup + periodic supervise_once via
  spawn_blocking + clean shutdown), real process tests in
  `tests/supervisor_process.rs` + reusable support fixture covering
  create/auto_start/generated config/0600, gateway/login/CSRF/path cookie/
  prefix UI, credential reset invalidation, lifecycle stop/start/restart/
  delete/purge, crash backoff/restart, supervisor SIGTERM restart adoption,
  process-group cleanup; 3 tests passed repeatedly; fmt/test/clippy pass.
  Gateway SSE regression found and fixed in cf3db85 (keep upstream write half
  open for streaming response; real axum/hyper SSE regression test added).
  S7-28 assigned in parallel with still-running S7-25.
- S7-25 (0df2f98, task commit c89b853): shared `glue-web::openapi` prefix/
  validator helpers; prefix-aware session OpenAPI servers/x-gateway-prefix/
  x-session-auth/cookie metadata/cache keyed by prefix+cookie; documented
  S7-22 mail settings/backfill routes/schemas; SA3 x-mcp-tools derived from
  real MCP tool definitions with result schemas; regenerated session/SA3
  goldens; prefix/cache/validator and SA3/MCP consistency tests; 17 tests;
  web+cli fmt/test/clippy pass. S7-28 still running; S7-29 next.
- S7-28 (0e5c00f, task commit 6ecdd65): process tests
  `supervisor_mail_process` with real supervisor/session/CLI covering fixture
  sources reload/scan/append/disable/edit/delete/retention/verify/CLI, session
  central backfill/first-tag/selection/cursor/portable blobs/idempotence and
  purge central retention, legacy mbox/eml/unknown-key migration then
  supervisor scan/session backfill/purge retention; 3 tests stable; fmt/test/
  clippy pass.
- Integration fix 7b4e570: real `UnixSessionAdminClient` over session
  internal `/internal/v1/supervisor/{sync,finalize,fetch,export}` routes
  wired as supervisor default, gateway/engine reject proxied `/internal`
  paths, process trigger test, phase6 OpenAPI path count updated; full
  workspace tests/clippy pass. S7-29 assigned.
- S7-29 (3f62a54, task commit b3363cf): `phase7_goldens` replay tests +
  ignored regeneration helper; `fixtures/mirko/goldens/phase7/{mail_central,
  mail_migration}.golden.json`; fixture README/index updates; docs/parity/
  MIRKO.md Phase 7 task/parity coverage/assumptions/deviations/benchmark/
  manual-unrun gates and pre-gate verification evidence; workspace 1861
  passed/0 failed/13 ignored, web 43 tests/build, offline Nix no-build/
  module-eval/nixfmt, release benchmark peak 9.43 MiB, phase7 goldens pass.
- S7-GATE (final integrated tree): `cargo fmt --check`; `cargo test
  --workspace` (1861 passed, 0 failed, 13 ignored); `cargo clippy --workspace
  --all-targets -- -D warnings`; `cargo test -p glue-meetings --test
  phase7_goldens` (2 passed, 1 ignored); web `npm run typecheck`, `npm test`
  (43 passed), `npm run build`; offline `nix flake check --offline --no-build`,
  `nix build .#checks.x86_64-linux.module-eval --offline --no-link`, `nix fmt
  -- --check nix/module.nix flake.nix`; release benchmark recorded (peak
  9.43-9.63 MiB, `benchmark_ok=true`); full offline Nix package build not
  rerun in gate (offline no-build/module-eval/nixfmt passed; earlier S6-35
  full flake check passed). Manual/unrun gates remain documented in MIRKO.md
  (live sources/SMTP, real migrated state, browser/visual/accessibility,
  Caddy/TLS, NixOS/systemd staging, production load/RSS, Phase 8 migration/
  cutover/rollback).
- S7-21 (2e3a9e4, task commit 13aea55): session central mail consumer:
  `mail::consumer` CentralMailClient trait + bounded Unix HTTP client,
  CentralMailConsumer source selection/first-vs-any tag queries/per-tag
  durable meeting_meta cursors/backfill reset on mode/selection change/
  reconstructed ParsedMailMessage ingestion/dedup/report, additive supervisor
  `/occurrences` cursor endpoint, SessionRuntime client attachment/operation/
  sync integration (legacy path unchanged without client), glue-web session
  state client wiring from supervisor sockets; 7 consumer + 4 API tests;
  fmt/test/clippy pass. S7-24 assigned in parallel with still-running S7-20.
- S7-20 (c2188ca, task commit 54186c7): `hub_mail` Hub operator UI/API:
  `/mail` health/storage/source tables/forms add/edit/toggle/delete/reload/
  scan/verify/worker start-stop/prune/orphan-prune with confirmations and
  no-store result pages, central retention notes, allow-listed notices;
  `/api/v1/mail` JSON proxy CRUD/files/messages/health/prune/verify/worker with
  operator auth/CSRF/body limits/status mapping; Hub nav; 7 tests;
  web+cli fmt/test/clippy pass. S7-24 integrated concurrently (92edef8, task
  commit 6dba6da): `glue-cli` `meeting mail` commands health/sources CRUD/
  reload/scan/files/messages/show/occurrences/verify/prune/prune-orphans/
  worker start-stop over supervisor internal API with local validation,
  --json/human output, explicit --confirm prune, dispatch preservation; 6
  tests; cli fmt/test/clippy pass. S7-12 and S7-26 assigned in parallel.
- HUB-01 (d3d4fe1, task commit 0ed6f08): `glue_core::config` Hub extensions:
  `HubApp` apps (display URLs/icons/health/status), `HubWatchlist`
  (specs/scas/kinds), `HubNotifyConfig` (SMTP host/port/starttls/ssl/user/
  password env/file/sender/recipients/subject prefix), `HubJob` (command/scas
  fixed argv/opts/schedule/timeout/cwd/env), `HubAction` (job/command/http
  fixed argv/allow-listed http method/body/json/headers/confirm/timeout),
  collected validation with field paths, duplicate/unknown/env/token/
  control-char rules; 8 new config tests; workspace 1869 passed/0 failed/13
  ignored, fmt/clippy pass.
- CORE-PROC (cf4a732, task commit 5b2f910): `glue_core::process` bounded
  fixed-argv child runner over `CommandExt::process_group`, rustix process
  group SIGKILL on timeout, concurrent bounded tail stdout/stderr readers
  (8 KiB default), lossy UTF-8 tail, exit/signal/OOM-suspicion classification,
  legacy-compatible `describe_exit`, typed errors + GlueError mapping; 12
  tests incl. grandchild timeout kill and SIGKILL/137 OOM note; workspace 1881
  passed/0 failed/13 ignored, fmt/clippy pass. HUB-02 next; HUB-03 depends on
  HUB-02 and CORE-PROC.
- HUB-02 (8801f84, task commit 85a4fbb): `glue_web::hub_notify`: bounded SMTP
  client (plain/STARTTLS/implicit TLS via rustls+webpki roots, custom extra
  root DER seam, AUTH PLAIN/LOGIN only when advertised, CRLF/dot-stuffing,
  header injection rejection, sanitized bounded replies, redacted secrets,
  missing-password fail-closed), env/file password resolver with test seam,
  legacy `normalize_spec`/`error_summary`/`format_digest`/`format_events`,
  `DigestResult`/`DigestDivergence`/`DigestEvent`, `WatchEvent`/watchlist
  matching, payload subject extraction, digest subject selection; synthetic
  localhost TLS fixtures under `fixtures/hub/tls/`; 30 offline fake-SMTP tests;
  workspace 1911 passed/0 failed/13 ignored; fmt/clippy pass. HUB-03 next.
- HUB-03 (e55833a, task commit 9072ef3): `glue_web::hub_actions`: `HubActions`
  `submit_job/submit_action/latest_job/latest_action/active_* /operation/wait`,
  TaskRunner operations (`hub.job`/`hub.action`) with cross-process resource
  locks, confirmation enforcement before lock/operation, fixed-argv command
  jobs/actions via `glue_core::process`, SCAS jobs over internal Unix API
  (`update`/`ais-report-update`, 202/409/error mapping, bounded polling,
  result capture, no remote cancel on timeout), allow-listed HTTP actions via
  ureq with header/body validation/forbidden headers, bounded response/error
  tails and no secret echo, `scas_new_documents` extraction; additive
  `OperationStore::latest_for` + tests; 18 offline fake-server/socket tests;
  workspace 1933 passed/0 failed/13 ignored; fmt/clippy pass. HUB-04 next.
- HUB-04 (371a576, task commit a261ee3): `glue_web::hub_daily`: additive
  Hub migration v3 `hub_meta`; `DailyJobResult`/`DailyReport`/
  `DailyOptions`+`run_daily`/`run_daily_with` sender+clock seams,
  `last_daily_report`/`daily_event_cursor`/`daily_jobs`; ordered daily job
  submission/wait via HubActions, SCAS new-document extraction, post-job
  peer pull errors surfaced non-fatally, digest-relevant event filtering with
  explicit change-kind allowlist and synthetic failure/new-doc events,
  watchlist filtering, forced failure notification, unchanged silence, mail
  error keeps cursor for retry, atomic report+cursor persistence, bounded
  output/errors; `glue daily [-c <config>] [--json]` with pre/post-subcommand
  config, role validation, exit 1 on failed job/mail error; 14 glue-web + 5
  CLI tests; workspace 1954 passed/0 failed/13 ignored; fmt/clippy pass.
  HUB-05 next.
- HUB-05 (f0d9f63, task commit 26cfc44): `glue_core::config`
  `MeetingWindow::is_active_at(now_utc, local_offset)` inclusive date/local/
  offset boundary evaluation (chrono clock unavailable offline -> `is_active`
  falls back to UTC, documented) + tests; `glue_web::hub_health` bounded
  internal peer manifest probes, app HTTP health/status probes (ureq 2s,
  bounded reads), service dedup/order, job freshness from Hub operation store
  with 36h daily stale rule/error warnings, inventory summary labels/counts by
  peer, Hub aggregate manifest (`Glue Hub`, counts jobs/actions/daily_jobs/
  peers/operations/events/daily_failed/daily_notified, capabilities,
  updated_at last daily), public-only `/health/data` JSON endpoint; 7 tests;
  workspace 1962 passed/0 failed/13 ignored; fmt/clippy pass.
- HUB-09 (e1b8f05, task commit b1e7807): SCAS runtime emits `scas.new_document`
  events (source scas, operation_id/key/subject/title/detail/payload) for
  new update/zip-ingest docs only, atomic-ish before success event, append
  failure fails operation; Specs scan listener hook (`set_scan_listener`
  without holding state lock, best-effort errors/panics), Specs migration v3
  `specs_scan_baseline`, diff/event module (`spec.new_pdf`, `removed_pdf`,
  `docx_fallback`, `docx_fallback_cleared`, `catalog_updated`) emitting
  deterministic sorted events and persisting baseline atomically, silent
  first baseline/corrupt reset, startup/restart no duplicates, failed scan
  untouched; 3 SCAS + 5 Specs tests; workspace 1970 passed/0 failed/13
  ignored; fmt/clippy pass. HUB-06 next.
- HUB-08 (0f0ab38, task commit 4479c94): NixOS `services.glue.hub`
  options and generated Hub TOML for apps/watchlist/notify (secret
  file/env references only)/jobs/actions/scas_public_url, validation
  assertions for all Hub config rules, placeholder removed and daily timer
  now runs real `glue -c /etc/glue/hub.toml daily`; flake module-eval fixture
  covers generated sections/snake_case/secret refs/daily oneshot+timer/
  hardening/no placeholder warning and invalid-Hub assertions; offline nixfmt,
  flake check no-build and module-eval build pass.
- HUB-06 (task commit b674dcb): `glue_web::hub_activity` read models and
  routes: `EventView` payload-derived title/detail/subject/url, `FeedFilters`
  kind/source/severity/search/from/to/limit/offset with UTC day bounds,
  `FeedPage` total/matched/load-more/query helpers, RFC4180 CSV and JSON
  exports at `/activity/export.*` + `/changes/export.*`, `/changes/data`,
  `/api/v1/events` additive from/to/offset, operator+CSRF refresh POST
  `/activity/refresh` + `/changes/refresh`, Run endpoints
  `/activity/jobs/{name}/run` + `/actions/jobs/{name}/run` aliases with
  confirm enforcement/no-op rejection notices/Busy/Invalid errors, public
  `/operations/status` legacy JSON with normalized statuses/elapsed,
  configured-operation views with wrapped-job dedup and live polling markup,
  activity template filter form/exports/pagination/notices/escaping/forms;
  `EventQuery` date bounds + `HubRuntime::count_events`; 6 new tests incl.
  filters/exports/refresh/run/confirm/busy/status/polling; workspace 1976
  passed/0 failed/13 ignored; fmt/clippy pass. HUB-07 next.
- HUB-07 (task commit 016db53): `glue_web::hub_pages` Hub landing/health
  view models and SSR templates: service status strip/cards, deduped warnings,
  active meeting window banner (UTC fallback for naive windows; offset-aware
  exact), last daily state/results, tools grid (configured apps + built-in
  Hub links with safe href filtering/external rel), inventory summary,
  optional bounded Stats latest-run snippet, preserved recent operations/
  changes; health page summary/services/manifests/job freshness/inventory/
  per-peer counts/generated time + meta refresh head block/data attrs;
  escaping/captions/scope/skip/CSP/no inline assets; 5 integration + 7 unit
  tests; workspace 1988 passed/0 failed/13 ignored; fmt/clippy pass.
  HUB-10 next.
- HUB-10 (task commit 71fddf3): `docs/parity/HUB.md` full Hub parity
  mapping (all PARITY Hub rows -> tests/commits, assumptions/deviations,
  gate evidence, manual/unrun gates); synthetic `fixtures/hub/example-hub.toml`
  + README + `glue-core/tests/hub_example_fixture.rs` validation; README
  stale status line updated; full gate: cargo fmt, workspace 1989 passed/0
  failed/13 ignored, clippy, web typecheck/43 tests/build, offline nix
  flake/module-eval/nixfmt pass.
- GAP-SPECS-CAT-1 (task commit 3b573ce): `glue_3gpp::catalog_source`
  object-safe `TitlePageSource` + `NativeTitleSource` (ureq, 4 MiB bound,
  timeout/UA/URL template validation, pure URL helper) + fake HTTP tests;
  `SpecsRuntime::update_catalog[_with_source]`/`check_catalog` with
  `specs.catalog` cross-process lock, tolerant load (malformed -> typed Load),
  merge/check via existing `update_catalog`, atomic catalog write, index
  rescan emitting `spec.catalog_updated`, typed `SpecsCatalogError`; 8 + 9
  tests; workspace 2006 passed/0 failed/13 ignored; fmt/clippy pass.
  GAP-SPECS-CAT-2 next.
- GAP-SPECS-CAT-2 (e192604, task commit a1460be): `glue specs catalog`
  CLI (`--series`/`--all-series`/`--documents`/`--check`/`--static`/`--output`/
  `--timeout`/`--user-agent`/`--json`, config before/after, legacy exit
  codes 0/1/2, watcher disabled, explicit shutdown), parser/process tests;
  `glue_web::specs_api` internal-only catalog `update`/`check` routes with
  bounded JSON, validation/400/409 Busy/413/500 mapping, summary JSON,
  `spawn_blocking`, public/other-role 404 separation; workspace-promoted
  path deps and CLI/path deps; 3 parser + 4 CLI process + 4 web API tests;
  workspace 2017 passed/0 failed/13 ignored; fmt/clippy pass.
- GAP-SPECS-SYNC-1 (f34f83c, task commit 40d42dd): `FetchFlagOverrides`
  (`purge`/`prefer_pdf`/`force`/`dry_run` optional overrides applied to
  `FetchOptions`), `SpecsOperations::{start_fetch_with_flags,
  start_sync_with_flags,operation,list_operations,wait}`, operation params
  include resolved flags; public `/api/fetch` optional flags tri-state
  bool/string/number parsing with legacy validation/auth/CSRF/503/409 quirks
  preserved; internal Specs `POST fetch`/`sync`, `GET fetch/status`, history,
  operations, operation-by-id routes bounded/role-separated; CLI
  `glue specs fetch|sync` flags/releases/dry-run/wait/JSON/exit codes;
  library pipeline flag tests, public/internal API tests and CLI parser/
  process dry-run tests; workspace 2029 passed/0 failed/13 ignored;
  fmt/clippy pass.
- GAP-SPECS-SYNC-2 (23e4282, task commit cdb63bd): NixOS
  `services.glue.specs.sync` options (enable/interval/delay/persistent/
  releases/purge/preferPdf/force/dryRun/timeoutSecs/pollIntervalSecs),
  generated `glue-specs-sync` oneshot service + timer, curl+jq internal-API
  thin client payload/poll loop bounded, inherited specs hardening/env,
  `SPEC_BUTLER_RELEASES` effective env from releases, assertions + missing
  downloader warning, module-eval valid/disabled/default/invalid fixtures
  and script/content assertions; offline nixfmt + flake check no-build +
  module-eval build pass.
- GAP-SPECS-DOCS (4f26c1b, task commit 95dedb5): docs/parity/SPECS.md
  updated with catalog/sync exposure contracts, test/commit coverage,
  limitations (deferred post-fetch automatic title refresh, manual live
  network/staging gates) and final gate evidence.
- FINAL-GATE (integrated tree `4f26c1b`, 2026-12-23):
  `cargo fmt --check`; `cargo test --workspace --locked` (2029 passed,
  0 failed, 13 ignored); `cargo clippy --workspace --all-targets --locked
  -- -D warnings`; web `npm run typecheck`, `npm test` (43 passed),
  `npm run build`; `nix fmt -- --check nix/module.nix flake.nix`;
  `nix flake check --offline --no-build --print-build-logs`;
  `nix build .#checks.x86_64-linux.module-eval --offline --no-link
  --print-build-logs`. All passed. Worktree clean. Manual/unrun gates remain
  documented (live network/SMTP/real state/browser/NixOS staging/Phase 8).

## Startup reconciliation (2026-12-23, resume run)

- Re-read README/SPEC/PARITY/ROADMAP and reconciled log with `git log`/tree.
  HEAD `d9cfdc3` (clean tree) contains Phases 0–7, Hub parity HUB-01..10,
  and GAP-SPECS-CAT/SYNC/DOCS completion; no Phase 8 cutover/migration.
- Independent verification on clean HEAD passed: `cargo fmt --check`,
  `cargo test --workspace --locked`, `cargo clippy --workspace --all-targets
  --locked -- -D warnings`, web `npm run typecheck`/`npm test` (43 passed)/
  `npm run build`, `nix fmt -- --check nix/module.nix flake.nix`,
  `nix flake check --offline --no-build --print-build-logs`.
- Remaining unblocked Phase 0–7 parity work found during reconciliation:
  PARITY.md Specs row "Fetch invoked by Hub action without direct file writes"
  and ROADMAP Phase 1 deliverable require Hub fetch/refresh actions to call
  Specs through its internal API; GAP-SPECS-SYNC-1 exposed the Specs internal
  fetch/sync/operation routes, but Hub jobs only support `command` and `scas`
  and cannot trigger them. Tracked as `GAP-HUB-SPECS`.
- Remaining optional/documented items not scheduled:
  `GAP-SCAS-DEBUG` (library-only debug exports; SPEC says "where useful" —
  pending), `GAP-STATS-DEVIATIONS` (keyring absent by design per SPEC §7;
  documented deviation needs cutover acceptance, not a code change), Specs
  post-fetch title refresh (documented deferred follow-up), and all
  M/M-network/M-doc/M-nix/manual gates plus Phase 8 (approval-required).

### Pre-cutover follow-up task graph

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| GAP-HUB-SPECS | Hub-triggered Specs fetch/sync jobs over Specs internal API (config, HubActions, Nix, tests, docs) | Phase 1/Hub completion / HUB-03, GAP-SPECS-SYNC-1 | glue-core::config, glue-web::hub_actions, nix/module.nix, flake.nix, docs/parity/{HUB,SPECS}.md, fixtures/hub | PARITY Specs "Fetch invoked by Hub action without direct file writes" (I-TASK), I-SPEC | done (integrated b102567; task commit 14c3c2e; full fmt/test/clippy/web/nix gate pass; workspace 2043 passed/0 failed/13 ignored at task gate, 2055 after both merges; config `type = "specs"` with `operation` sync/fetch, `documents`, tri-state `purge`/`prefer_pdf`/`force`/`dry_run`, internal API polling, Nix options/assertions; releases still from Specs role config; live network M-network not run) |
| GAP-SCAS-DEBUG | Optional `glue scas` debug table/stub export CLI subcommands over existing library APIs | Phase 3 / S3-03, S3-05 | glue-cli, glue-scas | PARITY SCAS debug exports row (optional "where still useful") | done (integrated e24f1fb; task commits d73d7f7/c077964; `glue scas tables`/`zip2tables` with `-ot`/`-dt`/`-aist` and `glue scas pytest-stub`/`zip2pyteststub` `-p`, ZIP/dir/document inputs, path-contained outputs, typed errors, offline process tests; docs/parity/SCAS.md updated; full gate pass; `.doc` real soffice and live inputs manual/not run) |

### Integrated verification gate (GAP-HUB-SPECS + GAP-SCAS-DEBUG, 2026-12-23)

- `cargo fmt --check`: passed.
- `cargo test --workspace --locked`: 2055 passed, 0 failed, 13 ignored.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cd web && npm run typecheck && npm test && npm run build`: passed (43 TS tests, build emitted app.js/app.css).
- `nix fmt -- --check nix/module.nix flake.nix`: passed.
- `nix flake check --offline --no-build --print-build-logs` and
  `nix build .#checks.x86_64-linux.module-eval --offline --no-link`: passed.
- No remaining unblocked implementation tasks in Phases 0–7 / pre-cutover
  Hub parity identified. Remaining items are optional/documented
  (`GAP-STATS-DEVIATIONS` cutover acceptance; Specs post-fetch title refresh
  deferred) or require explicit approval/manual/live state (M/M-network/
  M-doc/M-nix/browser/staging and Phase 8 migration/cutover/archival).

## Startup reconciliation (2026-12-23, resume run 2)

- Re-read README.md, SPEC.md, PARITY.md, ROADMAP.md and reconciled the log
  with `git log` and the working tree. Clean HEAD `95de48c` contains Phases
  0–7, Hub parity completion (HUB-01..10), GAP-SPECS-CAT/SYNC/FLAGS/DOCS,
  GAP-HUB-SPECS and GAP-SCAS-DEBUG. No prior task is left assigned, integrating
  or blocked; no worktree remains.
- Independent verification on clean HEAD `95de48c` passed:
  `cargo fmt --check`; `cargo test --workspace --locked` (2055 passed, 0
  failed, 13 ignored); `cargo clippy --workspace --all-targets --locked
  -- -D warnings`; `cd web && npm run typecheck && npm test && npm run build`
  (43 TS tests); `nix fmt -- --check nix/module.nix flake.nix`;
  `nix flake check --offline --no-build --print-build-logs`.
- Two previously documented, unblocked offline follow-ups remain and are
  scheduled below:
  - `GAP-SPECS-POSTFETCH`: legacy Spec Butler `_after_fetch` refreshed title
    catalog entries for fetched documents before rescanning
    (`3gpp_spec_butler/spec_butler.py`); Glue fetch currently rescans without
    refreshing titles, documented as "not implemented" in
    `docs/parity/SPECS.md`. This is legacy user-visible parity.
  - `HUB-BENCH`: `docs/parity/HUB.md` explicitly notes no repeatable Hub
    process benchmark exists yet for SPEC §10 startup-to-first-response,
    idle RSS and SSR/status read latency on migrated-data-sized state.
- Still deferred/approval-required (not scheduled): `GAP-STATS-DEVIATIONS`
  (OS keyring wording and legacy never-implemented exact-alias step need
  cutover acceptance; env/file credentials already implemented, SPEC §7 limits
  secrets to env/config files), all M/M-network/M-doc/M-nix/browser/staging
  manual gates, and Phase 8 production migration/cutover/archival.

### Post-cutover-readiness follow-up task graph (resume run 2)

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| GAP-SPECS-POSTFETCH | Post-fetch title catalog refresh for successful Specs fetch (legacy `_after_fetch` parity) with injectable title source and non-fatal warnings | Phase 1 parity / P1-GATE, GAP-SPECS-CAT-1/2 | glue-specs::{fetch,runtime,settings,lib} + tests, glue-cli/src/specs.rs wiring, docs/parity/SPECS.md | P/I-SPEC, G-SPEC (legacy fetch refresh behavior; offline fake transport/source) | done (integrated 30df9dc; task commit 09299bd; shared locked `update_catalog_locked` reused; fetch success/non-dry-run/non-empty docs refresh titles via injected source, non-fatal bounded warnings, malformed catalog never overwritten; production from_config + CLI attach NativeTitleSource, default test constructors stay offline; 5 new tests; docs/parity/SPECS.md updated; workspace 2061 passed/0 failed/13 ignored; fmt/clippy/web/nix checks pass; live M-network not run) |
| HUB-BENCH | Repeatable offline Hub process benchmark: startup-to-first-response, idle RSS, SSR/status read p95 on synthetic migrated-data-sized state; record measured values | Hub completion / HUB-10 | crates/glue-cli/tests/hub_bench.rs (+ small support helpers), docs/parity/HUB.md | B (SPEC §10 Hub targets), I-HUB | done (integrated 12b6707; task commit a514b17; workspace 2056 passed/0 failed/13 ignored; fmt/test/clippy/web 43 tests/build/offline nix flake/module-eval checks pass; release measured startup 4.74 ms, idle RSS 13.04 MiB, aggregate p95 14.84 ms on 3000 events/240 operations synthetic state; targets met on local machine; single-machine synthetic caveat documented) |

### Post-cutover-readiness follow-up integrated verification (2026-12-23, resume run 2)

- `GAP-SPECS-POSTFETCH` integrated at `30df9dc` (task commit `09299bd`):
  - Shared locked catalog update refactored as `runtime::update_catalog_locked`
    and reused by `SpecsRuntime::update_catalog_with_fetch` and the post-fetch
    hook; `specs.catalog` lock, tolerant load (malformed never overwritten),
    merge, atomic write only when `wrote_catalog`, rescan.
  - Trigger scope: successful non-dry-run `RunKind::Fetch` with non-empty
    documents only (sync/dry-run/failed/interrupted/empty do not call title
    source). All refresh errors become bounded non-fatal warning lines in fetch
    output; fetch status/history remain ok; downloaded files still indexed.
  - Production `SpecsRuntime::from_config` and `glue-cli` one-shot fetch/sync
    attach `NativeTitleSource::new()` (no I/O at construction); existing test
    constructors keep `title_source: None`; new explicit seam
    `from_settings_with_title_source` / `SpecsFetchSettings.title_source`.
  - Tests: `glue-specs/tests/runtime.rs` (injected source refresh + index
    events, production native-source config assertion without network, default
    disabled assertions) and `fetch_sync.rs` (non-fatal bounded warning +
    archive indexed, malformed catalog not overwritten, trigger-scope
    exclusions, busy lock warning); 5 new tests. `docs/parity/SPECS.md` updated
    (orchestrator fixed an "above/below" cross-reference).
- `HUB-BENCH` integrated at `12b6707` (task commit `a514b17`):
  `crates/glue-cli/tests/hub_bench.rs::hub_process_benchmark_offline` spawns the
  real Hub binary on synthetic 3,000-event/240-operation migrated-sized state
  via public APIs, measures startup-to-first `/healthz`, idle RSS/VmHWM and 60
  sequential reads each on `/`, `/health`, `/api/status`, `/activity` with
  correctness assertions. Measured release values: startup 4.74 ms (≤200 ms),
  idle RSS 13.04 MiB (≤50 MiB), aggregate read p95 14.84 ms (≤50 ms); debug
  sanity runs passed. `docs/parity/HUB.md` records commands, dataset,
  environment, exact measured output and caveats (local single machine,
  synthetic state, Unix socket). Added additive `RoleProcess::pid()` helper.
- Final integrated verification on main (clean tree after log/docs commit):
  - `cargo fmt --check`: passed.
  - `cargo test --workspace --locked`: 2061 passed, 0 failed, 13 ignored.
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
  - `cd web && npm run typecheck && npm test && npm run build`: passed
    (43 TS tests; app.js 106130 bytes / app.css 21287 bytes unchanged).
  - `nix fmt -- --check nix/module.nix flake.nix`: passed.
  - `nix flake check --offline --no-build --print-build-logs` and
    `nix build .#checks.x86_64-linux.module-eval --offline --no-link`: passed.
  - No glue test servers/processes or worktrees remain; merged task worktrees
    removed.
- Remaining non-scheduled work is unchanged: `GAP-STATS-DEVIATIONS` cutover
  acceptance (env/file-only credentials already match SPEC §7; legacy
  exact-alias step was never implemented), documented M/M-network/M-doc/
  M-nix/browser/staging manual gates, and Phase 8 production migration/
  cutover/archival (requires explicit user approval).

## Startup reconciliation (2026-12-23, resume run 3)

- Re-read README.md, SPEC.md, PARITY.md and ROADMAP.md; reconciled this log
  with `git log` and the working tree. Clean HEAD `0f299c2` contains Phases
  0–7, Hub parity completion (HUB-01..10), GAP-SPECS-CAT/SYNC/POSTFETCH/FLAGS/
  DOCS, GAP-HUB-SPECS, GAP-SCAS-DEBUG and HUB-BENCH. No task row is assigned,
  integrating or blocked; no task worktree exists. The Phase 0 task graph and
  all later phase graphs already exist and are complete, so no work was
  repeated or re-scaffolded.
- Independent verification on clean HEAD `0f299c2` passed:
  - `cargo fmt --check`
  - `cargo test --workspace --locked`: 2061 passed, 0 failed, 13 ignored
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`
  - `cd web && npm run typecheck && npm test && npm run build`: 43 TS tests
    passed; app.js 106130 bytes / app.css 21287 bytes unchanged
  - `nix fmt -- --check nix/module.nix flake.nix`
  - `nix flake check --offline --no-build --print-build-logs`
  - `nix build .#checks.x86_64-linux.module-eval --offline --no-link
    --print-build-logs`
- No unblocked implementation task remains in Phases 0–7. Remaining items are
  intentionally out of autonomous scope or blocked on gates that cannot be
  run offline:
  - **Phase 8** migration/cutover/retirement: requires explicit user approval;
    not implemented.
  - **M / M-network / M-doc / M-nix / M-web / staging gates**: need real state
    copies, live 3GPP/ETSI/BSI/portal/SMTP endpoints, LibreOffice documents,
    browsers or NixOS deployment, all disallowed in this run.
  - **`GAP-STATS-DEVIATIONS`**: env/file-only credentials already satisfy
    SPEC §7; accepting the narrower wording vs the legacy keyring reference and
    the never-implemented exact-alias step is a cutover acceptance decision,
    not a code change.
  - **SA1/SA2 agenda dialects, word-by-word SCAS diff, match-any-tag mail
    selection, better document/test matching, optional per-session cgroups and
    lftp fallback**: explicitly deferred/post-parity in SPEC §12 / PARITY.md,
    or conditional on the unrun native-transport deployment gate.
- Stop condition reached: no safe independent implementation work remains.

## Phase 8 offline state migration (parallel-run variant, 2026-12-23)

User decision: implement the Phase 8 state migration tooling, stop before
cutover/retirement, and keep the legacy and Glue variants running in parallel
so defects can be compared. Legacy services are not stopped/disabled and old
repositories are not archived; the migration tool only reads legacy state and
writes configured Glue target state.

| ID | Title | Phase / deps | Crates / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| MIG-01 | Shared non-destructive migration helpers: atomic file copy, conflict/overwrite/dry-run, symlink rejection, online SQLite snapshot/integrity check, SHA-256/mtime helpers | Phase 8 / P7-GATE | glue-core::migrate + tests, Cargo workspace rusqlite `backup` feature | copy/snapshot safety, live WAL snapshot, integrity failure cleanup | done (commit 40b17f1; 4 glue-core migration tests; fmt/test/clippy pass) |
| MIG-02 | Specs migration: legacy static archive documents + title catalog -> configured archive/catalog, index validation | Phase 8 / MIG-01 | glue-specs::migrate + tests | archive/catalog count/index validation; static assets excluded; dry-run/conflict/overwrite | done (commit 40b17f1; 3 tests; fmt/test/clippy pass) |
| MIG-03 | SCAS migration: legacy hub state canonical DB online snapshot, update log, ZIP archive, AIS inputs, reports | Phase 8 / MIG-01 | glue-scas::migrate + tests | DB integrity/core counts, optional artifacts, live writer overwrite refresh, legacy untouched | done (commit 40b17f1; 3 tests; fmt/test/clippy pass) |
| MIG-04 | Stats migration: snapshots, canonical DB, registry/workbooks, resolution CSVs, curated legacy chart artifacts imported as immutable run | Phase 8 / MIG-01 | glue-stats::migrate, runs::import_legacy_file_map + tests | validation/counts, artifact curation excludes non-output files, idempotent artifact reuse, conflict/overwrite | done (commit 40b17f1; 3 tests; fmt/test/clippy pass) |
| MIG-05 | SA3 migration: legacy cached index workbooks + generated deterministic manifests (`source=fallback`), downloads | Phase 8 / MIG-01 | glue-sa3::migrate + tests | workbook validation, manifest SHA/size/mtime, idempotent rerun, conflict/overwrite, downloads | done (commit 40b17f1; 3 tests; fmt/test/clippy pass) |
| MIG-06 | Mirko meetings migration: legacy portable folders -> supervisor sessions (folder copy, DB snapshot, registry row, fresh one-time credential) + legacy mail settings -> central mail sources | Phase 8 / MIG-01, S7-08 | glue-meetings::migrate + tests | folder/layout/DB validation, PBKDF2 hash verification, mail source persistence, legacy folder untouched, overrides/conflicts | done (commit 40b17f1; 2 tests; fmt/test/clippy pass) |
| MIG-07 | Hub migration: legacy `feed.sqlite` events -> `hub_events` aggregate under `legacy-*` sources + `daily.json` -> `hub_meta`; daily cursor initialized to avoid re-notifying history | Phase 8 / MIG-01 | glue-web::hub_migrate + tests | source read-only, payload/severity mapping, invalid rows counted, idempotent feed, daily preserve/overwrite, cursor semantics | done (commit 40b17f1; 3 tests; fmt/test/clippy pass) |
| MIG-08 | `glue migrate` CLI for specs/scas/stats/sa3/meetings(mirko)/hub (`--source`, dry-run, overwrite, JSON, human output), migration notes/rollback/parallel-run docs | Phase 8 / MIG-01..07 | glue-cli::migrate, main wiring, docs/MIGRATION.md, README | CLI/process tests for all roles, safe dry-run no-write, usage/role errors, documented mappings/rollback | done (commit 40b17f1; 3 CLI tests; fmt/test/clippy pass) |
| MIG-VERIFY | Offline verification gate (no cutover) | Phase 8 / MIG-01..08 | verification only | fmt, workspace tests, clippy, web TS, offline Nix checks | done (2026-12-23: `cargo fmt --all -- --check`; `cargo test --workspace --locked` 2085 passed/0 failed/13 ignored; `cargo clippy --workspace --all-targets --locked -- -D warnings`; web `npm run typecheck && npm test && npm run build` 43 TS tests; `nix fmt -- --check nix/module.nix flake.nix`; `nix flake check --offline --no-build`; `nix build .#checks.x86_64-linux.module-eval --offline --no-link` all passed) |

### Phase 8 migration assumptions / stopping point

- Parallel-run mode is intentional: no legacy writer is stopped, no legacy
  file is moved/deleted/modified, and migrations refuse conflicting target
  files unless `--overwrite` is explicit. SQLite sources are copied with the
  online backup API from read-only connections (consistent point-in-time
  snapshot while old services keep running). Migrations should run before
  starting/replacing the corresponding new role DB.
- Legacy mirrors/archives are copied, not hardlinked/moved, so old and new
  variants cannot mutate each other's files. Hardlink/move remains a cutover
  decision.
- Docs: `docs/MIGRATION.md` records per-role mappings, intentional changes
  (Stats clean delegate/coop filtering continues for new renders; Hub
  `warn` -> `warning`/legacy source labels; Mirko fresh supervisor credentials
  and central mail sources; old job JSON/control DB/locks/derived caches not
  migrated) and the parallel-run rollback procedure.
- **Stopped before cutover/retirement:** production cutover order execution,
  stopping/disabling old services, NixOS staging deployment, archiving old
  repositories, real migrated-state parity/RSS benchmarks, real-state rollback
  rehearsal, and all M/M-network/M-doc/M-nix/M-web gates are not run and
  remain approval/manual work. No legacy repository was modified and no
  live external service was contacted.

### Migration preflight rehearsal and next steps (2026-12-23)

- Ran `glue migrate ... --dry-run --json` and a real migration into temporary
  `/tmp/opencode/migration-preflight` state against the local legacy workspace
  data (read-only legacy sources): Specs catalog 3814; SCAS DB 196 docs/1061
  tests/2735 links + 3.0 MB log + 68 ZIPs; Stats DB 1504 meetings/16839
  persons/1695 orgs/338279 attendance + 1505 snapshots (428.9 MB) + 24
  workbooks + 52 artifacts imported as one run; SA3 6 workbooks + 6 manifests;
  Mirko `SA3-130` 476 files (43.9 MB) + DB snapshot + mail source. Hub local
  repo had no `state/` feed/daily files (expected warning; deployment state dir
  needed). No legacy file was modified.
- Defect found by real-data preflight and fixed in `582cfb8`: the SA3 default
  reader limit (100,000 rows) rejected real workbooks containing an Excel
  trailing styled row near row 1,048,550. SA3 index loading now defaults to
  Excel's 1,048,576-row limit (`SA3_MAX_ROWS`) with a regression test; this
  also unblocks the new SA3 role reading migrated real indexes.
- Added `docs/MIGRATION_NEXT_STEPS.md`: side-by-side config/state preparation,
  deployment dry-run commands, apply/record fields, per-role smoke and
  comparison checks, defect log template, rollback/retry guidance, and the
  remaining approval-required cutover gates.
- Next steps (prepared, not executed): deploy/configure parallel Glue role
  instances; dry-run against deployment legacy state; apply migration; start
  both variants and compare; record/fix defects and re-rehearse; then real-copy
  parity matrix, per-role RSS benchmarks, staging rollback rehearsal, manual
  gates, and only after explicit approval the ordered cutover/retirement.

### Parallel-run execution next steps (prepared, pending)

| ID | Title | Phase / deps | Owner / scope | Acceptance | Status |
| --- | --- | --- | --- | --- | --- |
| MIG-NEXT-01 | Prepare side-by-side Glue role configs, distinct state dirs/sockets/ports and service-user permissions | Phase 8 / MIG-08 | deployment configs/NixOS | legacy paths untouched; new targets configured separately | done (commit 389c2ce; deploy/parallel-run/nixos-parallel.nix + parallel_run.py; Nix eval assertions true with separate state/runtime/per-role users and loopback 18091..18095; local perms root 0700/state 0750/config 0640/token 0600; legacy untouched) |
| MIG-NEXT-02 | Dry-run all six roles against deployment legacy state and review counts/warnings | Phase 8 / MIG-NEXT-01 | operator runbook | JSON reports reviewed; zero unexpected conflicts/warnings | done locally (commit 389c2ce; docs/MIGRATION_NEXT_STEPS.md; all six dry-run reports reviewed, zero target state files written; Hub warning expected due no local legacy state dir; deployment-host dry-run still operator step) |
| MIG-NEXT-03 | Apply migrations into parallel target state; save reports and Mirko credentials separately | Phase 8 / MIG-NEXT-02 | operator runbook | all roles Copied; counts match legacy; target DBs validate/health | done locally (commit 389c2ce; all six Copied; target counts match legacy; SCAS/Stats/Mirko/registry integrity_check ok; Mirko password only in secrets file 0600, stripped from reports) |
| MIG-NEXT-04 | Start legacy and Glue variants side by side; compare per-role reads/operations and log defects | Phase 8 / MIG-NEXT-03 | operator + parity docs | smoke/parity checks in next-steps doc pass; defects triaged/fixed | done locally (commit 389c2ce; defects fixed in 3ab999e; all six migrated Glue roles started and 22 smoke checks passed against read-only legacy oracles; legacy local services were not running; DEF-1 Mirko degraded health process liveness, DEF-2 SQLite temp sidecars, DEF-3 Hub /meetings route doc) |
| MIG-NEXT-05 | Real-state copy parity matrix, per-role RSS benchmarks, staging rollback rehearsal and remaining M gates | Phase 8 / MIG-NEXT-04 | staging + manual gates | PARITY rows on real copies pass; RSS recorded; rollback tested once on staging | partial/blocked (local scope done in 389c2ce: real-copy read/operation checks passed, release RSS recorded Specs 20.98 / SCAS 21.91 / Stats 18.45 / SA3 21.73 / supervisor 18.95 + session 17.24 / Hub 17.34 MiB, local stop/move-aside rollback verified 2127 legacy files unchanged; remaining NixOS staging/systemd rollback, full production-copy PARITY matrix and M-network/M-doc/M-nix/M-web gates require staging/approval) |
| MIG-NEXT-06 | Ordered cutover (Specs → SCAS → Stats → SA3 → Mirko → Hub), disable old services, archive legacy repos | Phase 8 / MIG-NEXT-05 | production cutover | explicit approval; old services rollback-ready; no legacy mutation by migration | partial (2026-12-29/31: user accepted parity and cleared seven non-Mirko legacy repos for archival; GitHub `3gpp_hub`, `3gpp_stats`, `3gpp_spec_butler`, `scas_browser`, `sa3_document_manager`, `scas_doc_processor` archived, `3GPP_Spec_Downloader` intentionally left, five GitLab remotes pending GitLab token, `mirko` left for now; production cutover/disable old services still pending) |

### Parallel-run rehearsal results (2026-12-23)

- Local full rehearsal ran with release `glue` via
  `deploy/parallel-run/parallel_run.py` into `/tmp/opencode/glue-parallel-run`
  against the read-only workspace legacy repos: prepare, dry-run (no writes),
  apply (all Copied, Stats imported run 52 artifacts, Mirko 476 files/43.9 MB +
  DB snapshot + mail source, SA3 6 workbooks/manifests, SCAS 196/1061/2735 +
  log + 68 ZIPs, Specs catalog 3814), start all six roles, all smoke/DB
  integrity/credential-separation checks pass, RSS recorded, legacy manifest
  (2127 files) unchanged before/after, then stop/rollback moved target
  state/runtime aside with no leftover processes.
- Verified fixes after preflight findings: `3ab999e` (SQLite migration temp
  sidecar cleanup; Mirko session `process_healthy` liveness flag so historical
  degraded domain health does not trigger supervisor restart loop;
  docs runbook Hub `/meetings` route in `389c2ce`).
- Evidence docs: `docs/MIGRATION_NEXT_STEPS.md` (local rehearsal table, defect
  log, remaining deployment/staging gates). Remaining manual gates and
  production cutover/retirement remain approval-required; no legacy service
  was stopped/disabled, no legacy repository was modified or archived, and no
  live network source was contacted.
- Verification (2026-12-23): `cargo fmt --all -- --check`; `cargo test
  --workspace --locked` (2087 passed, 0 failed, 13 ignored); `cargo clippy
  --workspace --all-targets --locked -- -D warnings`; web `npm run typecheck &&
  npm test && npm run build` (43 TS tests); `nix fmt -- --check
  nix/module.nix flake.nix deploy/parallel-run/nixos-parallel.nix`;
  `nix flake check --offline --no-build`; parallel-run NixOS module eval with
  assertions true and separate users/state/runtime/disabled timers.



### Migration executed locally (2026-12-26)

The user unlocked the local next steps and requested the migration be done
now, with data backed up under temp first and a clear old-setup rollback via a
specific git commit.

- Pre-migration backup: `/tmp/opencode/pre-migration-backup-20261226-103147/`
  (full `rsync -a` copy of the eight legacy workspace repositories, 963 MB)
  with `legacy-commits.txt` recording each legacy HEAD. Pre-migration Glue
  commit `d18b682b36d94f0595bf644944dab3fc1e037c83` is tagged
  `old-setup-pre-migration-d18b682` and documented in
  `docs/MIGRATION_NEXT_STEPS.md` section 0, `docs/MIGRATION.md`,
  `deploy/parallel-run/README.md` and `README.md` as the explicit rollback
  checkout.
- Rebuilt release binary (`cargo build --release --locked -p glue-cli`) and
  applied the migration into persistent target root
  `/home/ben/glue-parallel-run` via `deploy/parallel-run/parallel_run.py`
  (`prepare`, `dry-run`, `migrate`). All six roles reported `Copied`/`ok`
  against read-only legacy sources; zero target files were written during
  dry-run; target state 551 MB; Mirko credentials remain only in
  `/home/ben/glue-parallel-run/secrets/mirko-credentials.json` (mode `0600`)
  and stripped from reports.
- Started all six migrated roles on loopback ports `18101..18105`; all 22
  smoke checks passed (health, Specs catalog 3814, SCAS 196 docs/1061
  tests/2735 links/search/updates, Stats 1504 meetings/16839 persons/1695
  orgs/338279 attendance + imported 52-artifact run
  `4dc3d673786f69478a70e4dd638948c8b47abf38f8d1f9d38e9e7d8889907999`, SA3 6
  indexes/manifests/search, Mirko `SA3-130` healthy with 1109 tdocs/622
  artifacts/208 emails/13 notes, Hub pages/health/peers and exports), all four
  target SQLite databases `integrity_check = ok`, and the 2127-file legacy
  manifest unchanged before/after. RSS report under
  `/home/ben/glue-parallel-run/reports/rss.json`; started PIDs in
  `started.json`.
- Scope unchanged: no production/NixOS deployment, no legacy service stopped
  or disabled, no legacy repository modified or archived, no live external
  source contacted, and no production cutover/retirement performed. Remaining
  deployment/staging/manual gates stay pending.
- Verification (2026-12-26): backup content verified identical to legacy
  sources by rsync checksums (only volatile `mirko.sqlite-shm` mtime changed on
  read-only SQLite open, excluded from the legacy manifest); `cargo fmt --all --
  --check` passed; `cargo test --workspace --locked` 2087 passed / 0 failed /
  13 ignored; `parallel_run.py verify-legacy` confirmed 2127 legacy files
  unchanged; all six migrated Glue roles plus Mirko session child remain
  running on loopback-only listeners (PIDs in
  `/home/ben/glue-parallel-run/reports/started.json`).

### Cutover continuation checkpoint (2026-12-26)

- Pushed `main` to `origin` (`d18b682..43e808f`, commit
  `43e808f Execute local migration and document old-setup rollback commit`).
- Reran cutover-readiness verification after the migration:
  `cargo clippy --workspace --all-targets --locked -- -D warnings` passed;
  web `npm run typecheck && npm test && npm run build` passed (43 TS tests);
  `nix fmt -- --check nix/module.nix flake.nix
  deploy/parallel-run/nixos-parallel.nix`, `nix flake check --offline
  --no-build` and `nix build .#checks.x86_64-linux.module-eval --offline
  --no-link` passed.
- Production/staging cutover was **not** executed: this workstation has no
  running legacy services or configured production Glue NixOS host, no
  privileged systemd/NixOS deployment access, and the legacy NFS automounts
  (`/mnt/svc-specbutler`, `/mnt/svc-scasbrowser`) are unavailable
  (`No such device`). Full production-sized PARITY matrix, `M-network`/`M-doc`/
  `M-web`/`M-nix` manual gates, `GAP-STATS-DEVIATIONS` acceptance and staging
  systemd rollback rehearsal remain unrun. Legacy repositories were not
  modified, moved or archived; migrated Glue roles remain running from
  `/home/ben/glue-parallel-run`.
- Recorded the cutover status/blocker table in
  `docs/MIGRATION_NEXT_STEPS.md` section 6. Cutover must continue on the
  deployment/staging host with real legacy services/state and the Glue NixOS
  module configured; archiving legacy repositories remains gated on final
  acceptance.

### Legacy parity acceptance and archival (2026-12-29)

- User accepted parity for the seven non-Mirko legacy tools and cleared them
  for archival: `3gpp_spec_butler`, `scas_browser`, `sa3_document_manager`,
  `3gpp_spec_downloader`, `3gpp_hub`, `scas_doc_processor`, `3gpp_stats`.
  `mirko` parity remains open and was intentionally left unarchived.
- Archived GitHub remotes `bnlrnz/3gpp_hub` and `bnlrnz/3gpp_stats` with
  `gh repo archive --yes`; verified `isArchived = true`.
- 2026-12-31: archived the GitHub mirrors `bnlrnz/3gpp_spec_butler`,
  `bnlrnz/scas_browser`, `bnlrnz/sa3_document_manager` and
  `bnlrnz/scas_doc_processor` (all verified `isArchived = true`).
  `bnlrnz/3GPP_Spec_Downloader` was intentionally left unarchived, as was
  `bnlrnz/mirko`.
- GitLab remotes under `gitlab.temislab.de:sz31/` (`3gpp_spec_butler`,
  `scas_browser`, `sa3_document_manager`, `3gpp_spec_downloader`,
  `scas_doc_processor`) could not be archived from this workstation:
  `glab` is not installed and no GitLab token/credential is configured. They
  remain pending a GitLab token or admin/UI archival.
- Local legacy checkouts and state were left untouched; no legacy service was
  stopped or disabled. Updated `docs/MIGRATION_NEXT_STEPS.md` and `README.md`
  status accordingly.

### User-facing README and migration-doc cleanup (2026-12-31)

- Rewrote `README.md` as a practical user guide (roles, requirements, build,
  configuration examples, NixOS module usage, auth, CLI/migration overview,
  documentation links and concise status).
- Cleaned stale migration/status wording across `SPEC.md`, `ROADMAP.md`,
  `docs/MIGRATION.md`, `docs/MIGRATION_NEXT_STEPS.md`, `docs/parity/HUB.md` and
  `deploy/parallel-run/README.md`: corrected the SPEC status, marked the
  historical local target `/home/ben/glue-parallel-run` as no longer present,
  noted the `/tmp` backup is ephemeral, recorded the 2026-12-29 parity
  acceptance and GitHub mirror archival, and removed machine-specific build
  instructions (`source /tmp/opencode/rust-env.sh`).
- `nix-vps` cutover state documented as tracked in the separate `nixos-config`
  repository.
