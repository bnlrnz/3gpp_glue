# SCAS parity coverage (Phase 2 read path)

This maps the `scas_browser + scas_doc_processor → SCAS` rows in `PARITY.md`
to automated tests and recorded manual checks. Phase 2 covers the read-only
viewer and the two mandatory spikes; ingestion/report rows remain Phase 3.

All SCAS fixtures are synthetic and fictional (`fixtures/scas/README.md`,
`fixtures/scas/ir/README.md`); no legacy `scas.db` or private data is
committed.

## Read-path and viewer rows

| PARITY.md Capability | Automated coverage | Notes |
| --- | --- | --- |
| Release matrix home, family filter, mobile accordion, latest edition per release/edition counts | `glue-scas` `matrix` tests; `glue-web` `scas_routes.rs` matrix/page tests; `goldens_scas.rs` | Legacy `Other` column (<17), lexicographic latest, q filter, AIS badges |
| Document family editions, test counts, open/compare links | `glue-web` `scas_routes.rs`; `glue-scas` `matrix`/`edition` tests | Family page, compare picker form, 404 behavior |
| Test case details (section/title, version links, fields, Specs links) | `glue-scas` `render`/`edition` tests; `scas_routes.rs` | Markdown via `pulldown-cmark`; commonmark fence difference documented |
| Search tests by name/section/requirement/number with release filter | `glue-scas` `search` tests; `scas_routes.rs` search route tests | SQL LIKE quirks + release validation preserved |
| Updates page (ingestion log) | `glue-scas` `updates_status.rs`; `scas_routes.rs` updates escaping test | Newest-first tail, max 100, raw lines escaped in template |
| AIS refinements/badges/detail/strike-underline/matching/ais_only/older DB | `glue-scas` `ais` tests; `scas_routes.rs`; `goldens_scas.rs` no-AIS/partial variants | Latest-version selection, name-first then section/occurrence, older schema tolerated |
| Edition/comparison exports CSV/JSON/Markdown | `glue-scas` `export` tests; `scas_routes.rs` export header/body tests | Exact legacy fields, `_plain`, attachment filenames, filters ignored |
| Compare/no-JS anchors/change panel/nav/summary/chips/selectors/swap | `glue-scas` `compare` tests (incl. SequenceMatcher parity); `scas_routes.rs` compare page tests | Diff is line/HTML-based; word diff intentionally future |
| Health/status DB missing/unreadable degraded + counts | `glue-scas` `status`/`updates_status` tests; `scas_routes.rs`; `glue-cli` process tests | Public `/healthz` and `/api/status` degraded HTTP 200; internal health stays generic |
| Status API/old public routes and links | `glue-web` `scas_routes.rs`; `glue-cli/tests/processes.rs` | Legacy root routes + `/doc/<n>`/`/scas/<doc>` aliases; compare redirect |
| Comparison diff algorithm and matching semantics | `glue-scas` `compare` tests; golden fixtures | Greedy pairing, rank rules, HTML-before-diff, anchors |

## Spikes and decisions

| Item | Evidence | Decision |
| --- | --- | --- |
| DOCX → structured IR | `fixtures/scas/ir/docx_sample.docx`, `docx_sample.ir.json`, `glue-scas` `ir_goldens.rs`/`ir_adapters.rs` | `zip` + `quick-xml` safe in-memory adapter (`src/docx.rs`) |
| PDF backend decision (PDFium preferred vs pure Rust) | `fixtures/scas/ir/{ais,etsi,verzeichnisse}_sample.pdf`, exact IR goldens; `docs/decisions/DOC_IR.md` | Pure-Rust `lopdf` prototype selected for Phase 3/CI; PDFium unavailable offline and remains documented escape hatch if real-document gate exposes font/CMap/geometry gaps |
| `.doc` → `.docx` soffice boundary | `glue-scas` `doc_convert.rs` fixed argv/timeout/atomic tests | Fixed argv, private profile, timeout process-group kill, atomic rename; no LibreOffice in CI |
| AIS ruling-line strike/underline + Verzeichnisse/ETSI extraction | `ais_sample.ir.json`, `etsi_sample.ir.json`, `verzeichnisse_sample.ir.json` goldens | Feasibility proven on synthetic PDFs; real-document validation pending M-doc |
| Chart/GIF rendering stack + bundled font + deterministic sidecars | `glue-stats` `rendering.rs`; `examples/chart_bench.rs`; `docs/decisions/CHART_RENDERING.md` | `plotters` bitmap + `ab_glyph` + bundled DejaVu Sans; `gif` + `png`; deterministic sidecars; measured PNG/GIF dimensions/bytes/ms/RSS |

## Not run / manual or later-phase rows

- **Phase 3 rows not implemented yet**: ZIP processing pipeline, SCAS
  ingestion/field parser over IR, `.doc` conversion ingestion, ETSI ingest, AIS
  N2 extraction/linking, Verzeichnisse/NESAS report, `ais_report_update`
  operation, atomic temp-DB rebuild/backup, Hub AIS report page/Run action.
- **M-doc**: real DOCX/PDF/`.doc` fixtures via LibreOffice/real AIS/ETSI/
  Verzeichnisse documents not run in this offline session; only synthetic
  fixtures and fake/fixed-argv checks were executed.
- **M / real state**: browsing a copy of real legacy `scas.db` and migrate/rollback
  rehearsal not run (Phase 8/cutover restriction; production state untouched).
- **M-network / live sources**: no live 3GPP/ETSI/BSI/portal access.
- **M-web/browser**: SSR/HTTP/static/compare behavior tested in-process without
  a browser or Caddy/TLS deployment.
- Known intentional/normalized differences: commonmark fenced code rendering
  (legacy stock Python-Markdown treated fences differently), SCAS healthz
  degraded response with role/version/counts, Specs links default base `/`
  until a configured Specs URL field exists, and downstream read connections
  are opened per request on async handlers (performance target still to be
  measured on reference-size state in Phase 3/benchmark).
