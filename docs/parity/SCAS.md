# SCAS parity coverage (Phases 2–3)

This maps the `scas_browser + scas_doc_processor → SCAS` rows and the
SCAS-relevant Hub rows in `PARITY.md` to automated tests, golden replays and
recorded manual checks. Phase 2 covers the read-only viewer and the mandatory
spikes; Phase 3 covers ZIP/DOCX/PDF ingestion, `.doc` conversion boundary,
ETSI/AIS ingestion, NESAS reports, `ais_report_update`, atomic rebuild and Hub
AIS report integration.

Acceptance ids from `PARITY.md` are `P`, `G-SCAS`, `I-TASK`, `I-ARTIFACT`,
`B` and `M*`. All SCAS fixtures are synthetic and fictional
(`fixtures/scas/README.md`, `fixtures/scas/ir/README.md`,
`fixtures/scas/phase3/README.md`); no legacy `scas.db`, real 3GPP/ETSI/BSI
documents or private data are committed. Commits below are the task commits
shown in `IMPLEMENTATION_LOG.md` (integration merges exist for each task).

## Phase 2 read-path rows

| PARITY.md Capability | Automated coverage | Task commits | Notes |
| --- | --- | --- | --- |
| Release matrix home, family filter, mobile accordion, latest edition per release/edition counts | `glue-scas` `matrix` tests; `glue-web` `scas_routes.rs` matrix/page tests; `goldens_scas.rs` | S2-01 `5b066ad`, S2-03 `c9dd575`, S2-10 `e0adaae` | Legacy `Other` column (<17), lexicographic latest, q filter, AIS badges |
| Document family editions, test counts, open/compare links | `glue-web` `scas_routes.rs`; `glue-scas` `matrix`/`edition` tests | S2-03 `c9dd575`, S2-04 `5c77cf6`, S2-10 `e0adaae` | Family page, compare picker form, 404 behavior |
| Test case details (section/title, version links, fields, Specs links) | `glue-scas` `render`/`edition` tests; `scas_routes.rs` | S2-04 `5c77cf6`, S2-10 `e0adaae` | Markdown via `pulldown-cmark`; commonmark fence difference documented |
| Search tests by name/section/requirement/number with release filter | `glue-scas` `search` tests; `scas_routes.rs` search route tests | S2-05 `33ed137`, S2-10 `e0adaae` | SQL LIKE quirks + release validation preserved |
| Updates page (ingestion log) | `glue-scas` `updates_status.rs`; `scas_routes.rs` updates escaping test | S2-09 `5296a3b`, S2-10 `e0adaae` | Newest-first tail, max 100, raw lines escaped in template |
| AIS refinements/badges/detail/strike-underline/matching/ais_only/older DB | `glue-scas` `ais` tests; `scas_routes.rs`; `goldens_scas.rs` no-AIS/partial variants | S2-08 `8e91b01`, S2-10 `e0adaae` | Latest-version selection, name-first then section/occurrence, older schema tolerated |
| Edition/comparison exports CSV/JSON/Markdown | `glue-scas` `export` tests; `scas_routes.rs` export header/body tests | S2-07 `dae675d`, S2-10 `e0adaae` | Exact legacy fields, `_plain`, attachment filenames, filters ignored |
| Compare/no-JS anchors/change panel/nav/summary/chips/selectors/swap | `glue-scas` `compare` tests (incl. SequenceMatcher parity); `scas_routes.rs` compare page tests | S2-06 `a823a38`, S2-10 `e0adaae` | Diff is line/HTML-based; word diff intentionally future |
| Health/status DB missing/unreadable degraded + counts | `glue-scas` `status`/`updates_status` tests; `scas_routes.rs`; `glue-cli` process tests | S2-01 `5b066ad`, S2-09 `5296a3b`, S2-10 `e0adaae` | Public `/healthz` and `/api/status` degraded HTTP 200; internal health stays generic |
| Status API/old public routes and links | `glue-web` `scas_routes.rs`; `glue-cli/tests/processes.rs` | S2-10 `e0adaae` | Legacy root routes + `/doc/<n>`/`/scas/<doc>` aliases; compare redirect |
| Comparison diff algorithm and matching semantics | `glue-scas` `compare` tests; golden fixtures `fixtures/scas/expected_read_model.json` | S2-06 `a823a38` | Greedy pairing, rank rules, HTML-before-diff, anchors; preserved unchanged in Phase 3 for initial parity |

## Phase 3 ingestion and report rows

| PARITY.md Capability (acceptance) | Automated coverage | Task commits | Notes / remaining gap |
| --- | --- | --- | --- |
| ZIP processing: select document, macOS junk ignore, draft rename, reject traversal, append-only skip-existing, `-d`/`-f` modes (`P`, `G-SCAS`) | `crates/glue-scas/tests/zip_ingest.rs`: `selection_helpers_match_legacy_behavior`, `docx_archive_end_to_end_renames_draft_and_is_append_only`, `safety_rejects_traversal_symlink_invalid_and_oversized_archives`, `archive_without_a_unique_or_matching_document_is_rejected`, `directory_mode_sorts_archives_continues_on_errors_and_ignores_non_zip`; `tests/operations.rs`: `zip_ingest_wrappers_collect_logs_and_append_update_log`, `zip_ingest_converter_injection_and_warning_logs`; `crates/glue-cli/tests/scas_cli.rs`: `scas_ingest_and_report_commands_write_role_state_and_logs`; golden `tests/phase3_goldens.rs::zip_ingest_pipeline_golden` (`fixtures/scas/phase3/zip_ingest.golden.json`) | S3-04 `fc06fff`, S3-10 `2887d37`, S3-12 (golden) | `-d` single archive, `-f` directory of ZIPs, safe extraction, macOS junk, draft rename, traversal/symlink/size rejection, MD5 `test_id`, append-only second-ingest skip and metadata refresh pinned. Golden uses `fixtures/scas/operations/33129-1-020.zip` (synthetic `docx_sample.docx`) and pins its legacy parser warnings/quirks. |
| `.doc` → `.docx` via `soffice`; DOCX/PDF → structured IR; SCAS parser fields/tests (`G-SCAS`, `M-doc`) | `tests/ir_goldens.rs` (exact DOCX/PDF IR goldens), `tests/ir_adapters.rs` (`soffice_docx_argv_is_fixed_and_ordered`, converter atomic/timeout/error boundary tests), `tests/parser.rs` (12 parser tests incl. `etsi_pdf_fixture_ir_parses_to_expected_tree`), `tests/zip_ingest.rs::doc_archive_uses_injected_converter_and_canonical_rename`, `tests/zip_ingest.rs::doc_archive_missing_or_failing_converter_leaves_database_untouched`, `tests/operations.rs::zip_ingest_converter_injection_and_warning_logs`, golden `phase3_goldens.rs::zip_ingest_pipeline_golden` and `etsi_ingest_pipeline_golden`; decision `docs/decisions/DOC_IR.md` | S2-11 `4b1ac72`, S3-01 `924998e`, S3-04 `fc06fff`, S3-12 (goldens) | `.doc` uses fixed-argv `soffice` only through injected/fake converter tests; real LibreOffice `.doc` conversion and real SCAS DOCX/PDF documents are **M-doc not run offline**. Pure-Rust DOCX (`zip`+`quick-xml`) and PDF (`lopdf`) adapters selected; PDFium remains documented escape hatch. |
| Table/test-stub debug exports (`zip2tables`, `zip2pyteststub`, `text_extr -ot/-dt/-aist/-p`) (`G-SCAS` debug exports) | `tests/tables.rs`: `overview_table_matches_legacy_exact`, `details_table_matches_legacy_exact`, `ais_table_matches_legacy_custom_output_and_defaults`, `render_export_dispatches_to_each_table`, `pytest_stub_contents_match_legacy_exact`, `pytest_stubs_cover_missing_names_and_ordering`, `write_pytest_stubs_writes_in_order_and_overwrites_duplicates`, `write_pytest_stubs_rejects_path_escape_and_absolute_paths`, `write_pytest_stubs_rejects_symlink_escape`, `wrap_text_matches_legacy_textwrap`, `works_with_parsed_document`; `tables.rs` unit tests `table_export_file_names_match_legacy_wrappers_and_reject_unsafe_stems`, `write_table_exports_overwrites_and_rejects_escapes`, `write_table_exports_rejects_symlink_targets_and_parents`; `crates/glue-cli/src/main.rs` parser tests `parses_scas_debug_table_exports_and_aliases`, `parses_scas_debug_pytest_stub_and_aliases`; `crates/glue-cli/tests/scas_cli.rs`: `scas_tables_exports_markdown_stdout_matches_library_and_flags`, `scas_tables_out_dir_writes_docx_exports_and_overwrites`, `scas_debug_exports_accept_zip_and_directory_inputs`, `scas_debug_exports_accept_pdf_and_ir_json_documents`, `scas_pytest_stub_markdown_defaults_to_cwd_and_alias_writes_out_dir`, `scas_debug_exports_reject_symlink_escapes`, `scas_debug_cli_help_usage_and_typed_errors` | S3-03 `55ef6b1`, GAP-SCAS-DEBUG `d73d7f7` | CLI debug subcommands: `glue scas tables` (alias `zip2tables`) with `-ot`/`--overview-table`, `-dt`/`--detailed-table`, `-aist`/`--ais-table`, and `glue scas pytest-stub` (aliases `pytest-stubs`, `zip2pyteststub`) with `-p`; inputs `-d <zip>`/`--zip`, `-f <dir>`/`--dir`, or `.md`/`.docx`/`.pdf`/`.doc`/IR `.json` document (also positional ZIP/dir). Table stdout default; `--out-dir` writes `<stem>_overview.md`, `<stem>_detail.md`, `<stem>_ais.md` via shared containment/symlink checks. Pytest stubs default to cwd and use `write_pytest_stubs`; `zip2tables` with no table flags defaults to overview+detail in cwd like legacy. `.doc` without `soffice` and legacy `-sql` return typed/usage errors, never dummy data. Path-escape and overwrite behavior pinned. |
| ETSI NFV-SEC 028–031 PDF ingestion, headings/fields and NFV metadata, retries/cache/latest-only (`G-SCAS`, `M-network`) | `tests/etsi.rs`: `version_directory_parsing_matches_legacy_cases`, `constants_and_doc_metadata_are_exact`, `deliver_listings_handle_uppercase_hrefs_numeric_sort_and_pdf_filter`, `fetch_retries_transient_failures_with_exact_backoff_delays`, `fetch_does_not_retry_non_retryable_http_404`, `etsi_fixture_pdf_parses_headings_fields_tests_and_stops_at_annex`, `ingest_fixture_pdf_into_database_and_skip_existing_doc`, `batch_ingest_caches_pdf_and_reuses_latest_only_selection`, `batch_ingest_all_versions_selects_preferred_pdfs_and_empty_cache_refetches`, `batch_ingest_collects_missing_versions_and_missing_pdf_warnings`, `batch_ingest_logs_per_edition_failure_and_continues`, `batch_ingest_selected_specs_and_unknown_spec_error`; `tests/operations.rs::update_pipeline_combined_etsi_and_zip_into_staging_database`; golden `phase3_goldens.rs::etsi_ingest_pipeline_golden` (`fixtures/scas/phase3/etsi_ingest.golden.json`) | S3-06 `72f1939`, S3-10 `2887d37`, S3-12 (golden) | Synthetic `etsi_sample.pdf` and injected HTTP fetchers only; live ETSI deliver access and latest-only network selection remain **M-network not run**. |
| AIS N2 extraction: ruling lines, baseline/refined fields, spans, links/matching/fallbacks, report JSON (`G-SCAS`) | `tests/ais_ingest.rs`: `parses_complete_ir_fields_spans_and_truncation`, `refinement_id_parsing_matches_legacy_forms`, `ruling_filters_and_thresholds_match_legacy`, `merges_repeated_field_chunks_and_label_variants`, `parse_errors_are_typed_for_missing_section_and_invalid_pdf`, `schema_creation_and_old_table_migration`, `store_refinements_and_link_to_valid_as_of_edition`, `link_uses_legacy_edition_fallbacks_and_scoring`, `version_helpers_and_doc_queries_match_legacy`, `normalization_json_and_sequence_ratio_match_python`, `ingest_ir_and_pdf_hash_source_overrides_and_store`, `store_refinements_migrates_old_campaign_schema`, `parsed_models_roundtrip_json`; `tests/ais.rs` read-path AIS tests; golden `phase3_goldens.rs::ais_report_update_pipeline_golden` (`fixtures/scas/phase3/ais_report_update.golden.json`) pins PDF parse → DB fields, strike/underline spans, token offsets, link ratios/method, and report JSON | S3-07 `1a6e079`, S3-12 (golden) | Strike/underline detection, field baseline/refined/plain text, token offsets, link fallback chain and schema migration tested. Golden pins `strike`/`underline` spans and `match_ratio`/field ratios. AIS IR analysis uses legacy default A4 page height (`LEGACY_PAGE_HEIGHT = 842.0`) because `DocumentIr` has no page geometry; real BSI AIS PDF remains **M-doc not run**. |
| Verzeichnisse/NESAS report: PDF/CSV/JSON, old/new source, AIS impact, test diffs, one-shot non-DB diffs, latest 3GPP/ETSI lookup and disable flag, warnings, Markdown/JSON (`G-SCAS`, `M-network`) | `tests/nesas.rs`: loaders (`verzeichnisse_csv_ordered_and_first_wins`, `verzeichnisse_json_preserves_order_and_stringifies`, `verzeichnisse_unsupported_and_malformed_inputs`, `verzeichnisse_pdf_sample_fixture`, `verzeichnisse_pdf_legacy_chapter_selection_and_versions`), compare/impact (`compare_docs_reports_counts_and_field_diffs`, `analyse_refinement_rollup_preamble_and_missing_tests`, `load_refinements_missing_table_returns_none_empty`, `load_refinements_partial_schema_fallback`, `classify_span_matrix`), end-to-end (`report_end_to_end_markdown_and_json`, `report_without_ais_tables_warns_and_handles_missing_docs`, `report_warnings_for_missing_old_new_editions_and_synthesized_ais_specs`, `report_lookup_injected_failing_disabled_and_new_source_verzeichnisse`, `report_one_shot_diff_change_history_truncation_and_errors`, `report_ais_pdf_ingests_before_read_only_analysis`, `report_default_generated_at_is_utc_minute_format`, `one_shot_diff_serde_field_names`); `tests/nesas_lookup.rs` (`latest_version_lookup`, ETSI/archive parsing, retries/errors, one-shot diff, DOCX text/tables/change history, `version_in_range`, etc.); `tests/operations.rs::report_operation_writes_markdown_and_json_with_trailing_newline`; golden `phase3_goldens.rs::ais_report_update_pipeline_golden` (`ais_report_update.latest.md` + `.latest.json`) | S3-08 `92f1d64`, S3-09 `c2ff1b7`, S3-10 `2887d37`, S3-12 (golden) | `glue scas report` writes JSON with trailing newline; `ais_report_update` latest.json intentionally has no trailing newline. Latest-version lookup and one-shot diffs use injected fake sources in tests; live 3GPP FTP/ETSI/BSI access is **M-network not run**. |
| AIS report update wrapper: download rules, Verzeichnisse snapshot refresh, ingest/report operation (`G-SCAS`, `I-TASK`) | `tests/operations.rs`: `ais_report_update_no_download_end_to_end_writes_markdown_and_json_without_newline`, `ais_report_update_download_refreshes_ais_but_keeps_verzeichnisse_snapshot`, `download_pdf_hashes_changes_destination_and_removes_temp_without_changes`, `download_pdf_blob_fallback_and_validation_errors`, `ensure_pdf_snapshot_refresh_and_failure_semantics`, `runtime_submits_ais_report_update_event`; `crates/glue-web/tests/scas_internal_api.rs::internal_operation_endpoints_validate_submit_persist_and_report_status`; golden `phase3_goldens.rs::ais_report_update_pipeline_golden` | S3-10 `2887d37`, S3-11 `f8d780e`, S3-12 (golden) | Downloads AIS always and Verzeichnisse only when missing/refresh requested; injected PDF fetcher tests cover change/hash/keep-on-failure semantics; no network in CI. |
| Updater backup/validate/restore canonical DB (`I-TASK`) | `tests/rebuild.rs`: `validate_good_database_reports_tables_counts_and_leaves_no_sidecars`, `validate_rejects_missing_and_non_regular_paths`, `validate_rejects_missing_tables_with_sorted_names`, `validate_rejects_garbage_and_corrupt_files`, `validate_rejects_integrity_failures`, `rebuild_creates_new_database_without_backup`, `rebuild_over_existing_retains_previous_database_as_backup`, `rebuild_closure_failure_leaves_canonical_and_existing_backup_untouched`, `rebuild_validation_failure_leaves_canonical_and_backup_untouched`, `rebuild_preserves_uncheckpointed_wal_rows_and_normalizes_staging`, `restore_backup_replaces_canonical_and_keeps_backup`, `restore_backup_errors_when_backup_missing_or_invalid`; `tests/control.rs` (SCAS control DB/migrations/task runner/orphan reconcile/processor log); `tests/operations.rs` (`update_pipeline_creates_database_backup_and_appends_logs`, `update_pipeline_bad_archive_or_etsi_failure_leaves_canonical_database_untouched`, `runtime_submits_update_and_serializes_on_database_resource_lock`); `crates/glue-cli/tests/scas_cli.rs::scas_update_command_rebuilds_database_and_creates_backup` | S3-05 `6da1c21`, S3-10 `2887d37` | Temp-DB staging, schema/integrity validation, atomic replace, `.bak` retention, restore, failure isolation, cross-process lock and persisted operations/events tested. |
| Comparison diff algorithm and matching semantics (`G-SCAS`) | `tests/compare.rs`, `goldens_scas.rs`, `fixtures/scas/expected_read_model.json` | S2-06 `a823a38`, S3-12 (unchanged) | Preserved for parity; word-by-word diff remains future optional mode (`PARITY.md` intentional changes). |

## Hub rows relevant to SCAS

| Hub PARITY.md row (acceptance) | Automated coverage | Task commits | Notes |
| --- | --- | --- | --- |
| `command`/`scas` jobs with timeout, signals/OOM reporting, status persistence (`I-TASK`, `G-SCAS`) | `glue-scas/tests/operations.rs`: `runtime_submits_report_persists_operation_event_and_update_log`, `runtime_submits_update_and_serializes_on_database_resource_lock`, `runtime_reconciles_orphaned_operation_on_startup`, `runtime_submits_zip_ingest_and_etsi_operations`, `runtime_submits_ais_report_update_event`, `operation_log_helper_accepts_explicit_timestamps_and_levels`; `glue-scas/tests/control.rs`; `glue-cli/tests/processes.rs` | S3-05 `6da1c21`, S3-10 `2887d37` | SCAS role persists operations/events and uses `TaskRunner` plus `scas.database` resource lock; orchestration timeout/OOM mapping is covered by shared `glue-core` task tests outside this module. |
| SCAS update pipeline: download changed docs → rebuild DB → optional ETSI ingest → validate tables/integrity → backup/restore (`G-SCAS`, `I-TASK`) | `glue-scas/tests/operations.rs`: `archive_download_parses_list_selects_latest_and_skips_unchanged`, `archive_download_propagates_listing_and_download_failures`, `update_pipeline_creates_database_backup_and_appends_logs`, `update_pipeline_bad_archive_or_etsi_failure_leaves_canonical_database_untouched`, `update_pipeline_combined_etsi_and_zip_into_staging_database`; `glue-scas/tests/rebuild.rs`; `glue-cli/tests/scas_cli.rs`: `scas_ingest_and_report_commands_write_role_state_and_logs`, `scas_update_command_rebuilds_database_and_creates_backup`, `scas_cli_reports_typed_runtime_failures_and_usage_errors`; goldens `phase3_goldens.rs` | S3-04 `fc06fff`, S3-05 `6da1c21`, S3-06 `72f1939`, S3-10 `2887d37` | Download source is injected fake in tests; real 3GPP FTP download of changed ZIPs is **M-network not run**. CLI `glue scas update --list` path is wired but only fake-source tested. |
| AIS report page: refinement table, links to SCAS test/compare, verdict filter/sort, CSV, rendered Markdown with TOC, Markdown download, Run button (`G-SCAS`, `I-ARTIFACT`) | `crates/glue-web/tests/ais_report.rs`: `hub_ais_report_page_renders_meta_refinements_markdown_and_links`, `hub_ais_report_path_prefix_builds_local_links`, `hub_ais_report_keep_as_is_plain_doc_ids_and_missing_markdown`, `hub_ais_report_markdown_toc_slugs_and_chapter2_links`, `hub_ais_report_filter_sort_links_and_empty_states`, `hub_ais_report_unavailable_for_missing_unreachable_or_invalid_peer`, `hub_ais_report_downloads_proxy_scas_and_ignore_local_decoy_files`, `hub_ais_report_run_button_auth_csrf_proxy_and_audit_events`, `hub_ais_report_run_peer_errors_and_missing_peer`; `crates/glue-web/tests/scas_internal_api.rs`: `internal_report_endpoints_serve_json_markdown_and_csv`, `internal_report_endpoints_404_on_missing_or_invalid_files`, `internal_scas_routes_are_not_mounted_publicly`, `internal_operation_endpoints_validate_submit_persist_and_report_status` | S3-10 `2887d37`, S3-11 `f8d780e` | Hub never reads SCAS files directly; JSON/Markdown/CSV and Run proxy over SCAS internal Unix socket. Hub `scas_public_url` is **optional**: unset falls back to plain doc IDs without Compare/Test links; configured URL builds test/compare links. CSV header/escaping, TOC slugs, filter/sort, auth/CSRF, audit events, 404/INVALID and busy/peer errors covered. |
| Unified operations / Activity feed for SCAS operations (`I-TASK`, `I-EVENTS`) | `glue-web/tests/scas_internal_api.rs` (internal operation persist/status/events); `glue-scas/tests/operations.rs` (`runtime_submits_*`); `glue-scas/tests/control.rs`; `glue-cli/tests/processes.rs` role process health/manifest tests | S3-05 `6da1c21`, S3-10 `2887d37`, S3-11 `f8d780e` | SCAS writes `scas.*` events (`scas.ingest/etsi/report/update/ais_report`), Hub Run persists an operation and audit events; live multi-process Hub pull over real sockets is covered by generic process tests, not a SCAS-specific deployed Hub. |

## Phase 3 golden replays and benchmark

### Golden replays (`G-SCAS`)

`crates/glue-scas/tests/phase3_goldens.rs` adds three end-to-end synthetic
replays that go beyond the existing field-level assertions and are byte-exact
against committed outputs under `fixtures/scas/phase3/`:

| Test / golden | Pipeline exercised | Provenance / review |
| --- | --- | --- |
| `zip_ingest_pipeline_golden` → `zip_ingest.golden.json` | `ingest_zip` of `fixtures/scas/operations/33129-1-020.zip` → DOCX IR → SCAS parser → schema writer; first ingest rows/logs/warnings, second-ingest append-only skip, final `doc`/`test`/`test_to_doc` rows with MD5 test ids | Committed synthetic ZIP; generated once by the ignored `regenerate_phase3_goldens`; golden records the legacy parser warnings from the S2-11 `Heading1`+table sample. |
| `etsi_ingest_pipeline_golden` → `etsi_ingest.golden.json` | `ingest_etsi_pdf` on `fixtures/scas/ir/etsi_sample.pdf` (NFV-SEC 029 5.3.1) → ETSI IR transform → parser → writer; metadata/logs/warnings and exact DB rows; second ingest skip | Synthetic PDF fixture; same regeneration helper; exact MD5 test id pinned. |
| `ais_report_update_pipeline_golden` → `ais_report_update.golden.json` + `.latest.md` + `.latest.json` | `ingest_document` two synthetic editions → `ais_report_update(download=false)` reading synthetic AIS N2 PDF + synthetic Verzeichnisse PDF → AIS fields/spans/link ratios, report verdicts/JSON shape/warnings, normalized Markdown + JSON outputs (no trailing newline) | In-test deterministic PDF builders (same raw PDF 1.4 writer as S2-11 fixtures) + synthetic DB; temp paths normalised to `<TMP>`; no volatile timestamps stored; strike/underline span offsets and `covered_identical`/`unaffected` verdicts reviewed. |

All goldens are generated only by
`cargo test -p glue-scas --test phase3_goldens regenerate_phase3_goldens -- --ignored`
and reviewed via `git diff -- fixtures/scas/phase3/`. Normal tests only read
the committed files; no Python, network, LibreOffice or production behavior
changes are involved. See `fixtures/scas/phase3/README.md`.

### 300 MiB heavy-operation benchmark (`B`)

Command (release build, offline, no external crates added):

```sh
source /tmp/opencode/rust-env.sh
cargo run --release -p glue-scas --example scas_bench
```

Environment measured in this session: Linux `7.3.8` x86_64, 12 logical CPUs,
`rustc 1.99.1`, `cargo 1.99.0`, release profile, peak RSS from
`/proc/self/status` `VmHWM`.

Synthetic dataset (deterministic, generated into a temp directory and deleted):
80 SCAS ZIP archives = 20 fictional families × 4 editions (`h00`, `h10`, `j00`,
`j10`), each DOCX with 64 test cases (8 groups × 8 cases), totaling 5,120
tests; plus 40 synthetic AIS refinements (fields + strike/underline spans +
links) across the 20 families and a 20-row Verzeichnisse CSV.

Measured output:

```text
dataset=synthetic_scas_zip_ais docs=80 tests=5120 families=20 editions_per_family=4 tests_per_doc=64 ais_refinements=40
operation=zip_update docs=80 tests=5120 elapsed_ms=1284.90 peak_rss_mib=17.70
operation=ais_report_build docs=80 tests=5120 refinements=40 elapsed_ms=64.45 peak_rss_mib=17.76 warnings=0 verdicts={"covered_different":20,"covered_identical":20}
rss_target_mib=300 final_peak_rss_mib=17.76 rss_within_target=true benchmark_ok=true
```

`zip_update` covers safe ZIP extraction, DOCX XML→IR→SCAS parser, 5,120 test
inserts, staging DB validation and atomic canonical replacement; the AIS report
build covers AIS refinement/span loading, old/new test comparison and Markdown
+ JSON report generation. Peak RSS is ~17.6 MiB, comfortably below the 300 MiB
heavy-operation target. This is a synthetic representative corpus, not the
reference-size migrated production archive; real-archive timing/memory remains
part of M-doc/cutover measurement.

## Spikes and decisions

| Item | Evidence | Decision |
| --- | --- | --- |
| DOCX → structured IR | `fixtures/scas/ir/docx_sample.docx`, `docx_sample.ir.json`, `glue-scas` `ir_goldens.rs`/`ir_adapters.rs` | `zip` + `quick-xml` safe in-memory adapter (`src/docx.rs`) |
| PDF backend decision (PDFium preferred vs pure Rust) | `fixtures/scas/ir/{ais,etsi,verzeichnisse}_sample.pdf`, exact IR goldens; `docs/decisions/DOC_IR.md` | Pure-Rust `lopdf` prototype selected for Phase 3/CI; PDFium unavailable offline and remains documented escape hatch if real-document gate exposes font/CMap/geometry gaps |
| `.doc` → `.docx` soffice boundary | `glue-scas` `ir_adapters.rs` fixed argv/timeout/atomic tests; `zip_ingest.rs` injected converter tests | Fixed argv, private profile, timeout process-group kill, atomic rename; no LibreOffice in CI |
| AIS ruling-line strike/underline + Verzeichnisse/ETSI extraction | `ais_sample.ir.json`, `etsi_sample.ir.json`, `verzeichnisse_sample.ir.json` goldens; `phase3_goldens.rs` | Proven on synthetic PDFs; real-document validation pending M-doc |
| Chart/GIF rendering stack + bundled font + deterministic sidecars | `glue-stats` `rendering.rs`; `examples/chart_bench.rs`; `docs/decisions/CHART_RENDERING.md` | `plotters` bitmap + `ab_glyph` + bundled DejaVu Sans; `gif` + `png`; deterministic sidecars; measured PNG/GIF dimensions/bytes/ms/RSS |

## Not run / manual or later-phase rows

- **M-doc**: real SCAS DOCX archives, real legacy `.doc` conversion through
  LibreOffice (`soffice`), real BSI AIS N2 PDFs, real ETSI NFV-SEC 028–031
  PDFs, real Verzeichnisse PDF/CSV/JSON inputs and a representative real
  migrated SCAS archive were **not run in this offline session**; only
  synthetic fixtures and injected/fake converter/fetcher tests were executed.
  In particular, pure-Rust PDF layout parity on real font/CMap/table geometry
  remains to be checked before cutover.
- **M-network**: live 3GPP FTP/HTTPS archive listing/download, ETSI deliver
  listing/PDF fetch, BSI AIS N2 / Verzeichnisse downloads and latest-version
  lookups were **not run**; tests use injected fake sources. No network,
  credentials or LibreOffice were used.
- **M / real state / Phase 8**: browsing a copy of a real legacy `scas.db`,
  running `ais_report_update` against migrated real inputs, and the
  migrate/rollback cutover rehearsal were **not run** (production/legacy state
  untouched; cutover belongs to Phase 8).
- **M-web/browser**: SSR/HTTP/internal-API behavior was tested in-process with
  fake SCAS Unix sockets; no browser/Caddy/TLS deployment smoke was run.
- **Nix/deployment**: see verification gate below for Nix flake check/build
  status; no NixOS staging deployment was run.

## Known limitations and intentional/normalized differences

- **A4 default geometry in AIS IR**: `DocumentIr` does not carry page
  dimensions; `ais_ingest.rs` uses the legacy default A4 page height
  (`LEGACY_PAGE_HEIGHT = 842.0`) for ruling filters/baseline geometry while the
  PDF adapter filters rulings using the actual MediaBox height. Non-A4 real
  PDFs need M-doc validation.
- **UTC log timestamps**: SCAS `update.log` and operation-log entries are
  stamped with UTC `YYYY-MM-DD HH:MM:SS [LEVEL] message` (legacy shape, no
  timezone suffix); legacy local-time assumptions are not reproduced. The
  report `generated_at` default is UTC minute format.
- **Hub `scas_public_url` is optional**: when unset, the Hub AIS page renders
  plain document IDs and omits Compare/Test links; configuring it enables
  SCAS test/compare links (path-prefix URLs are supported).
- **Debug exports are offline CLI/debug operations**: `glue scas tables`
  (alias `zip2tables`) and `glue scas pytest-stub` (aliases `pytest-stubs`,
  `zip2pyteststub`) expose `glue_scas::tables` with legacy `-ot`/`-dt`/`-aist`/
  `-p` flags. They accept a ZIP archive, a directory of ZIP archives, or an
  already-extracted `.md`/`.docx`/`.pdf`/`.doc`/JSON IR document without a
  database or network; tables print to stdout unless `--out-dir` is given, and
  stub files write to the cwd unless `--out-dir` is given. Legacy `-sql`
  database ingestion is rejected in favor of `glue scas ingest`; `.doc` input
  needs `soffice` in PATH and otherwise returns a typed runtime error (no
  dummy output).
- **PDF backend**: pure-Rust `lopdf` adapter chosen for offline Nix/CI; PDFium
  remains an optional future backend if real documents expose layout gaps.
- **AIS report trailing-newline contract differs intentionally between
  commands**: `ais_report_update` writes `latest.json` without trailing newline
  (legacy contract), while `glue scas report --json` appends one; both are
  pinned by tests and golden.
- **Doc metadata/ingest quirks**: append-only skip refreshes metadata on
  existing docs; duplicate MD5 test ids warn and still link the shared test row
  to later editions; section numbers shorter than 3 characters are skipped;
  legacy parser heading-level/table behavior is preserved (pinned by the ZIP
  golden using the S2-11 sample).
- **Legacy read-path differences** (from Phase 2): commonmark fenced code
  rendering, SCAS healthz degraded response with role/version/counts, Specs
  links default base `/` until a configured Specs URL field exists, and
  per-request read connections on async handlers (performance on
  reference-size state not measured offline).
- **Word-by-word SCAS diff** is intentionally not implemented; span diff is
  preserved for parity.

## Verification / exit gate

Run from worktree `/tmp/opencode/glue-s3-12`, branch `s3-12`, with
`source /tmp/opencode/rust-env.sh` (Linux 7.3.8 x86_64, rustc 1.99.1 / cargo
1.99.0, Node v22.23.2 / npm 10.9.8) on 2026-12-22. All commands below passed:

- `cargo fmt --check` — passed (no diff).
- `cargo clippy --workspace --all-targets -- -D warnings` — passed.
- `cargo test --workspace` — passed; all workspace tests green, including
  `glue-scas` `phase3_goldens` (3 passed, 1 ignored regeneration helper),
  Phase 3 test suites and all Phase 2/other-role suites; 0 failures.
- `cd web && npm run -s typecheck && npm test --silent && npm run -s build` —
  passed: TypeScript typecheck clean, 13 frontend tests passed (6 suites, 0
  failures), build emitted `web/dist/app.js` (20871 bytes) and
  `web/dist/app.css` (12322 bytes) with no tracked diff. (An existing
  workspace `web/node_modules` was temporarily linked for the npm scripts and
  removed afterwards; no dependency lockfile or build output changed.)
- `cargo run --release -p glue-scas --example scas_bench` — passed, final
  output recorded in the benchmark section above: 80 docs / 5,120 tests /
  40 refinements; `zip_update` 1284.90 ms, peak RSS 17.70 MiB;
  `ais_report_build` 64.45 ms, peak RSS 17.76 MiB; below the 300 MiB target.
- `nix flake check --extra-experimental-features 'nix-command flakes'` —
  passed: evaluated `packages`, `apps`, `checks`, `nixosModules`, `formatter`;
  ran 2 flake checks (`glue` package/check and `module-eval`), output
  `all checks passed!` (warning only: incompatible `aarch64-linux` systems
  omitted without `--all-systems`); `nix build
  --extra-experimental-features 'nix-command flakes' .#glue --no-link` also
  passed.
- No background servers or child processes were left running; no network,
  sudo, secrets or legacy-repository writes were used.

Phase 3 exit gate status: G-SCAS golden replays pass, I-TASK rebuild/restore
and operation/event tests pass, and the 300 MiB heavy-operation benchmark is
recorded well below target. Remaining gate items are the explicitly recorded
manual/environment checks above (M-doc on real SCAS DOCX/PDF/ETSI/AIS/
Verzeichnisse/LibreOffice `.doc`; M-network live downloads/lookups; real
migrated-state M/Phase 8 cutover rehearsal); they were not run in this offline
session and are not claimed as passed.

## GAP-SCAS-DEBUG verification

Debug-export CLI tests run offline against committed `fixtures/scas/ir/` and
`fixtures/scas/operations/33129-1-020.zip` (markdown fixtures are generated
in-test). No network, LibreOffice or live database was used; the `.doc`
error path clears `PATH` so `soffice` discovery is guaranteed to fail.
Commit `d73d7f7` adds the CLI/export wrappers and tests; documentation update
is follow-up commit `c077964` (integrated `e24f1fb`).

Commands run from the worktree with `source /tmp/opencode/rust-env.sh`:

- `cargo fmt --check` — passed.
- `cargo test -p glue-cli -p glue-scas --locked` — passed, including all
  `tables.rs` unit tests and 10 `crates/glue-cli/tests/scas_cli.rs` process
  tests (7 new debug-export tests plus the 3 existing SCAS CLI tests).
- `cargo clippy --workspace --all-targets --locked -- -D warnings` — passed.
- `cargo test --workspace --locked` — passed; all workspace targets and
  doc-tests green (only the pre-existing ignored regeneration helpers and
  ignored doc-tests remain ignored).
