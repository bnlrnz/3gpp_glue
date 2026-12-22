# Specs parity coverage

Coverage map for the Specs rows in `PARITY.md`
(`3gpp_spec_butler + 3gpp_spec_downloader -> Specs`). This document does not
change `PARITY.md` semantics; it links each row to automated tests/fixtures and
records manual or unrun verification honestly.

Acceptance ids follow `PARITY.md`: **P** parsing/property tables, **G-SPEC**
golden replay, **I-SPEC** integration, **B** benchmark, **M** manual
verification on real state.

## Automated coverage by PARITY row

| PARITY row | Acceptance | Automated tests / fixtures | Notes |
| --- | --- | --- | --- |
| Index top-level `.pdf/.doc/.docx`; DOC/DOCX fallback without same-version PDF; duplicate marking; non-conforming names listed | P, G-SPEC | `crates/glue-specs/tests/index.rs` (`discovery_reads_top_level_supported_non_hidden_regular_files`, `doc_and_docx_fallback_suppression_and_duplicate_canonical`, `legacy_filename_table_marking_and_sort_order`, `latest_and_duplicate_marking_covers_sequences_and_malformed_codes`, `catalog_join_uses_doc_key_trimmed_fields_and_fallbacks`, `json_shape_matches_legacy_to_dict_and_url_quotes_like_python`); `fixtures/specs/archive_manifest.json` + `expected_entries.json` replayed by `crates/glue-specs/tests/goldens.rs` (`archive_manifest_and_catalog_match_expected_entries_golden`). | Same-stem `.docx` suppression is exercised by the golden fixture's raw manifest and real `discover_archive_files` path. `.doc` serializes as legacy format `"docx"` intentionally. |
| Filename parsing: document, release letters a–k, versions/multipart, search by `33.328`/`33328`/full archive name | P | `crates/glue-3gpp/src/filename.rs` unit tests (`version_parse_matches_legacy_table`, `archive_filename_parses_butler_and_downloader_examples`, `archive_filename_rejects_non_matching_names`, `duplicate_style_detection_matches_stem_suffix`, `version_of_archive_filename_matches_downloader`, `entry_sort_key_matches_legacy_order`); `crates/glue-3gpp/src/release.rs` unit tests; `crates/glue-3gpp/src/spec_ref.rs` unit tests; `crates/glue-specs/tests/goldens.rs` search cases (`numeric_exact_dotted`, `numeric_exact_compact`, `compact_filename_query`, `query_trimmed`). | Covers digits 1–9 and letters a–k, malformed three-character release fallback (`gh0`), multipart digits, uppercase suffixes, and unparsed names. |
| Title catalog from series pages, merge-safe updates (`--series`, `--all-series`, `--documents`, `--check`), packaged seed, fallback title | G-SPEC, I-SPEC | `crates/glue-3gpp/src/catalog.rs` unit tests (`catalog_entry_deserializes_tolerantly`, `catalog_json_validation_errors_and_defaults`, `load_tolerant_handles_missing_valid_and_malformed_files`, `writer_is_deterministic_sorted_pretty_and_roundtrips`, `title_lookup_and_display_fallback`, `series_page_parser_matches_legacy_and_handles_entities_whitespace`, `merge_series_update_retains_existing_entries_and_unions_series`, `merge_packaged_seed_fills_gaps_and_keeps_existing_precedence`, `document_and_series_parsing_validation_dedupe_and_uppercase`, `all_series_is_fixed_21_through_38`, `selection_unions_explicit_series_and_document_prefixes`, `default_series_detection_scans_top_level_supported_files`, `check_catalog_reports_sorted_missing_doc_keys`, `update_*`, `packaged_seed_parses_expected_entries_and_unicode`); `crates/glue-3gpp/tests/goldens.rs` (`catalog_update_cases_match_expected_golden`, fixture `fixtures/specs/catalog_update_cases.json`); `crates/glue-specs/tests/runtime.rs` (`ensure_seed_catalog_*`, `merge_seed_catalog_*`, `runtime_startup_creates_dirs_seeds_catalog_and_scans_archive`, `runtime_preserves_existing_custom_catalog`, `runtime_malformed_catalog_is_not_overwritten_and_index_reports_error`); `crates/glue-specs/tests/index.rs` (`catalog_join_uses_doc_key_trimmed_fields_and_fallbacks`); golden catalog `fixtures/specs/catalog.json`. | Typed update/merge orchestration is covered offline with injectable fetch and synthetic pages. The current `glue` binary in Phase 1 only exposes `serve`; dedicated catalog-update CLI subcommands (`--series`/`--all-series`/`--documents`/`--check`) and live series-page network refresh are not wired/verified yet (see gaps). |
| Fuzzy title/filename search, release filter, latest-only, latest/duplicate badges, result fields | P, B, I-SPEC | `crates/glue-specs/src/search.rs` unit tests; `crates/glue-specs/tests/search.rs` (`score_tiers_match_legacy_exact_values`, `numeric_search_title_and_filters_match_legacy_fixture`, `duplicate_rank_breaks_equal_score_ties`, `results_rank_by_tier_using_legacy_score_key`, `search_options_and_custom_cutoff_apply`, `effective_cutoff_is_85_for_long_numeric_and_70_for_short`, `numeric_typo_fallback_returns_top_20_deterministically`, `unparsed_entries_are_included_and_sort_last`, `docx_fallback_entry_is_latest_and_searchable_by_title`, `search_order_is_deterministic_across_repeated_runs`); `fixtures/specs/search_cases.json` replayed by `crates/glue-specs/tests/goldens.rs` (`search_cases_match_expected_filenames_golden`); `crates/glue-specs/tests/benchmark_50k.rs`; benchmark example `crates/glue-specs/examples/specs_bench.rs`; `crates/glue-web/tests/specs_routes.rs` (`search_and_specs_aliases_parse_legacy_parameters`, `home_ssr_search_filters_badges_and_escaping`). | Fuzzy scoring is a deterministic pure-Rust approximation of legacy WRatio/token-set, not bit-identical; exact/contains/compact tiers, cutoffs, ranking, filters, and badges are golden-tested. |
| Directory watcher + periodic rescan, atomic index swap, no restart for new files | I-SPEC, M | `crates/glue-specs/tests/watcher.rs` (`watcher_indexes_new_file_and_stops_promptly`, `watcher_records_scan_errors_and_recovers`, `scan_once_and_clamped_interval_and_drop_joins`); `crates/glue-specs/tests/store.rs` (`hot_scan_add_update_and_delete`, `missing_archive_dir_keeps_snapshot_and_restore_recovers`, `catalog_only_change_rebuilds_index_without_archive_changes`, `malformed_catalog_retains_previous_catalog_without_degrading_health`, `catalog_removal_and_reappearance_are_picked_up`, `concurrent_readers_observe_complete_monotonic_snapshots`); `crates/glue-specs/tests/runtime.rs` (`runtime_watcher_starts_and_stops_cleanly`, `runtime_drop_stops_watcher`, `runtime_handles_archive_scan_error_without_failing_startup`). | Automated tests cover watcher add/rescan/error/recovery/atomic snapshot swap. Real migrated-archive long-running/manual watcher check on staging is not recorded (see manual checks). |
| Weekly/configured sync by release set and on-demand document fetch, dry-run, background single-run status/error output | I-SPEC, M-network | `crates/glue-specs/tests/fetch_sync.rs` (`fetch_status_shape_and_input_validation`, `fetch_archive_success_persists_status_history_events_and_reindexes`, `fetch_running_status_and_single_run_lock_across_services`, `fetch_direct_pdf_and_pdf_source_fallbacks`, `fetch_output_exists_skip_force_and_existing_destination`, `fetch_failures_absent_documents_and_output_tail`, `fetch_multiple_documents_continue_after_failure_and_dedupe`, `fetch_conversion_failure_keeps_intermediates_and_reports_process_error`, `fetch_timeout_fails_deterministically`, `fetch_dry_run_avoids_transport_and_mutations`, `startup_reconciliation_marks_dead_running_fetch_failed`, `existing_control_db_upgrades_non_destructively`, `sync_auto_detects_empty_noop_validation_and_dry_run`, `sync_runs_shared_pipeline_and_shares_lock_with_fetch`); `crates/glue-specs/tests/settings_env.rs`; `crates/glue-specs/tests/runtime.rs`; `crates/glue-web/tests/specs_routes.rs` (`fetch_auth_csrf_validation_and_capabilities`, `fetch_without_downloader_returns_legacy_503`, `fetch_busy_returns_legacy_409_and_recovers`, `default_runtime_assembly_seeds_catalog_and_serves_status`); `crates/glue-3gpp/tests/transport.rs` offline fake FTP/HTTP tests. | Offline fake transports cover fetch/sync/lock/status; live 3GPP archive connectivity and the lftp fallback gate are not run (offline rule). |
| Absorb `spec_downloader`: 3GPP listing/fetch/convert latest PDFs, purge/prefer-pdf/release flags used by deployments | G-SPEC, M-network | `crates/glue-3gpp/tests/goldens.rs` + `fixtures/specs/downloader_cases.json` (`select_versions`, `select_downloads`, `output_exists`); `crates/glue-3gpp/tests/downloader.rs` (`document_list_*`, `document_and_series_arguments_match_legacy_parsing`, `major_version_argument_matches_legacy_parsing`, `series_selection_combines_documents_series_and_list_semantics`, `version_of_handles_multi_part_documents`, `select_versions_legacy_cases`, `select_downloads_legacy_cases`, `output_exists_matches_legacy_artifact_rules`, `pdf_*`, `discover_pdf_source_*`); `crates/glue-3gpp/tests/downloader_archive.rs` (safe extraction/limits/traversal, `process_archive_converts_multiple_documents_and_purges`, keep-on-failure, bounded `ArchiveProcessor`); `crates/glue-3gpp/tests/downloader_convert.rs` (fixed argv, fake `soffice` success/failure/timeout/output bounds); `crates/glue-3gpp/src/downloader/archive.rs`, `convert.rs`, `jobs.rs` unit/integration coverage. | Deterministic offline replay of selection/PDF/purge/fake-conversion. Native transport live gate and real `soffice` are manual/unrun; see below. |
| Fetch invoked by Hub action without direct file writes | I-TASK | `crates/glue-specs/tests/fetch_sync.rs` lock/status/event tests; `crates/glue-web/tests/specs_routes.rs` (operator-protected `/api/fetch` via Specs role); `crates/glue-cli/tests/processes.rs` role process health/manifest tests; `crates/glue-web/tests/hub_aggregation.rs` / `crates/glue-cli/tests/processes.rs` internal-Hub operation/event plumbing. | Specs fetch operations stay inside the Specs role/state. Full Hub-triggered Specs fetch UI/action on a deployed Hub is not separately browser/manual-verified. |
| Existing HTTP/API: `/api/search`, `/api/specs`, `/api/fetch`, `/api/fetch/status`, `/api/status`, `/healthz`, `/filter`; legacy POST/JSON keys | I-SPEC | `crates/glue-web/tests/specs_routes.rs` (`search_and_specs_aliases_parse_legacy_parameters`, `filter_aliases_match_legacy_map_shape`, `status_and_health_shapes_ok_catalog_error_and_degraded_archive`, `fetch_auth_csrf_validation_and_capabilities`, `fetch_without_downloader_returns_legacy_503`, `fetch_busy_returns_legacy_409_and_recovers`, `home_ssr_search_filters_badges_and_escaping`, `default_runtime_assembly_seeds_catalog_and_serves_status`); `crates/glue-cli/tests/processes.rs` (`all_roles_start_and_report_health_and_manifests`). | Route shapes, GET/POST aliases, JSON keys, CSRF/auth, status/health degraded shapes and SSR page covered over axum test router/process. No web browser automation. |
| Static document serving behind Caddy | I-SPEC | `crates/glue-web/tests/specs_routes.rs` (`static_archive_serving_security_assets_and_symlink_escape`); `crates/glue-specs/tests/index.rs` (`json_shape_matches_legacy_to_dict_and_url_quotes_like_python`); `crates/glue-specs/src/index.rs` URL quoting. | Route-level static serving and path/symlink confinement tested in-process; Caddy vhost/TLS and browser asset loading remain deployment/manual checks. |
| Config env equivalents (`STATIC`, `CATALOG`, scan interval, no-watcher, downloader/releases/timeout) | I-SPEC | `crates/glue-specs/tests/settings_env.rs` (`defaults_use_canonical_state_paths_and_legacy_defaults`, `explicit_toml_paths_override_env_and_env_fills_missing`, `empty_env_paths_are_treated_as_unset`, `releases_parse_trim_lowercase_dedupe_and_preserve_order`, `fetch_timeout_parses_integer_and_fraction_and_rejects_invalid`, `scan_interval_parses_and_rejects_negative_or_non_finite_values`, `no_watcher_only_disables_when_exactly_one`, `downloader_env_enables_native_transport_configuration`, `non_specs_role_is_rejected_with_clear_error`, `env_map_can_be_built_from_process_environment_snapshot`, `seed_catalog_settings_default_true`); `crates/glue-specs/tests/runtime.rs` (`runtime_from_config_builds_native_transport_without_connecting`, `runtime_without_downloader_reports_fetch_capability_off`, `runtime_injected_transport_overrides_disabled_env_flag`). | Avoids live connections; config/env/precedence paths are covered. |

## Benchmark baseline (B)

Command:

```sh
source /tmp/opencode/rust-env.sh
cargo run --release -p glue-specs --example specs_bench
```

Measured baseline on 2026-12-22 (Linux, release build, synthetic 10,000
documents × 5 versions = 50,000 archive entries; 20 iterations per query):

- Build: `build_ms=395.878`, `entries=50000`, `latest=10000`, `duplicates=0`
- `33.117` (exact): p50 `75.668 ms`, p95 `76.996 ms`, results `5`
- `33.1` (numeric prefix/contains): p50 `70.963 ms`, p95 `72.825 ms`, results `690`
- `33117k40` (compact filename): p50 `72.654 ms`, p95 `73.184 ms`, results `1`
- `mobility` (title word): p50 `182.014 ms`, p95 `183.815 ms`, results `6250`
- `mobilty` (fuzzy typo): p50 `197.467 ms`, p95 `199.866 ms`, results `6250`
- RSS: `rss_peak_kib=61112` (~59.7 MiB), `rss_current_kib=56384` (~55.1 MiB)

SPEC.md §10 sets measured goals (not hard release blockers): Specs memory
≤ 75 MiB with 50,000 indexed entries (measured peak ~59.7 MiB, within goal) and
search p95 ≤ 50 ms for 10k entries (this benchmark runs 50k entries, 5× the
goal dataset; no separate 10k run was measured). The correctness smoke test is
`crates/glue-specs/tests/benchmark_50k.rs`; it has only a generous runaway
guard and does not assert brittle timing thresholds.

## Manual / unrun verification (not automated)

- **M-network — live archive connectivity and lftp fallback decision: NOT RUN.**
  The offline safety rule forbids external network access during this phase.
  Native FTP/HTTPS transport is the default implementation; FTPS/HTTPS code is
  compiled and exercised only against local fake servers in
  `crates/glue-3gpp/tests/transport.rs`. A live connection to the 3GPP
  FTP/FTPS/HTTPS archive and the real-environment connectivity gate that decides
  whether an lftp adapter is required have not been run. The fixed-argv lftp
  fallback adapter is therefore not implemented/verified at this point.
- **Live series-page/title catalog refresh: NOT RUN.** `parse_series_page`,
  merge/update flow, selection validation and packaged seed are tested offline
  with synthetic HTML/JSON; no live 3GPP series-page fetch was performed. The
  Phase 1 `glue` binary exposes `serve` only, so standalone catalog update CLI
  subcommands (`--series`/`--all-series`/`--documents`/`--check`) are not wired
  into the executable yet.
- **M-doc — real `.doc` conversion: NOT RUN in CI.** LibreOffice (`soffice`)
  is not available/required in tests. The conversion boundary is tested with
  the fixed argv, private profile, timeout/kill/reap, output bounds and cleanup
  rules using injected fake converters/executables
  (`crates/glue-3gpp/tests/downloader_convert.rs`,
  `crates/glue-3gpp/tests/downloader_archive.rs`); real legacy `.doc` conversion
  quality remains a manual check.
- **M-web/browser check: NOT AUTOMATED.** Specs SSR/no-JS search/filter/badges,
  static file responses, security headers and path confinement are covered by
  in-process HTTP tests, but an actual browser walkthrough of the Specs UI and
  Caddy vhost/static serving has not been run. Accessibility/browser smoke
  remains a manual check.
- **M — real migrated state watcher/cutover check: NOT RUN.** Automated watcher
  and snapshot tests use temp directories/fake clocks; starting Specs against a
  copy of the real migrated archive/catalog and observing live rescan/cutover
  behavior is recorded for staging/Phase 8, not this offline task.

## Intentional assumptions / documented quirks

- `.doc` and `.docx` entries serialize with legacy `format: "docx"` and
  `fallback: true`; `.doc` is not represented as a separate public format.
- Fuzzy search uses a deterministic pure-Rust approximation of legacy
  WRatio/token-set scoring; exact/contains/compact tiers, numeric cutoffs,
  filters and ranking behavior are preserved and golden-tested, while individual
  fuzzy scores are not expected to be bit-identical to RapidFuzz.
- ZIP extraction is hardened (path containment, symlink/special-entry rejection,
  size/entry/ratio limits) relative to legacy Python `zipfile`; this is an
  intentional safety change per SPEC §7, with legacy extraction/purge behavior
  preserved for valid archives.
- `soffice` runs with fixed argv, a private profile and a hard timeout, with
  injectable fake conversion in CI; `.doc` conversion remains the only optional
  external converter.
- Packaged seed catalog data is public 3GPP-derived titles copied from the
  legacy repository with its own provenance note in
  `crates/glue-3gpp/data/README.md`; synthetic fixtures contain no real data.
