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
| Title catalog from series pages, merge-safe updates (`--series`, `--all-series`, `--documents`, `--check`), packaged seed, fallback title | G-SPEC, I-SPEC | `crates/glue-3gpp/src/catalog.rs` unit tests (`catalog_entry_deserializes_tolerantly`, `catalog_json_validation_errors_and_defaults`, `load_tolerant_handles_missing_valid_and_malformed_files`, `writer_is_deterministic_sorted_pretty_and_roundtrips`, `title_lookup_and_display_fallback`, `series_page_parser_matches_legacy_and_handles_entities_whitespace`, `merge_series_update_retains_existing_entries_and_unions_series`, `merge_packaged_seed_fills_gaps_and_keeps_existing_precedence`, `document_and_series_parsing_validation_dedupe_and_uppercase`, `all_series_is_fixed_21_through_38`, `selection_unions_explicit_series_and_document_prefixes`, `default_series_detection_scans_top_level_supported_files`, `check_catalog_reports_sorted_missing_doc_keys`, `update_*`, `packaged_seed_parses_expected_entries_and_unicode`); `crates/glue-3gpp/tests/goldens.rs` (`catalog_update_cases_match_expected_golden`, fixture `fixtures/specs/catalog_update_cases.json`); `crates/glue-3gpp/tests/catalog_source.rs` (8 source tests listed in the CAT/SYNC section); `crates/glue-specs/tests/runtime.rs` (`ensure_seed_catalog_*`, `merge_seed_catalog_*`, `runtime_startup_creates_dirs_seeds_catalog_and_scans_archive`, `runtime_preserves_existing_custom_catalog`, `runtime_malformed_catalog_is_not_overwritten_and_index_reports_error`, `runtime_fetch_with_injected_title_source_refreshes_catalog_index_and_events`, `runtime_from_config_builds_native_transport_without_connecting`); `crates/glue-specs/tests/catalog_update.rs` (9 locked update/check tests listed in the CAT/SYNC section); `crates/glue-specs/tests/fetch_sync.rs` (`fetch_title_refresh_failures_are_nonfatal_bounded_warnings_with_archive_indexed`, `fetch_title_refresh_does_not_overwrite_malformed_catalog`, `fetch_title_refresh_trigger_scope_excludes_dry_run_failure_and_sync`, `fetch_title_refresh_busy_catalog_lock_warns_without_failing_fetch`); `crates/glue-specs/tests/index.rs` (`catalog_join_uses_doc_key_trimmed_fields_and_fallbacks`); `crates/glue-cli/tests/specs_cli.rs` (4 catalog CLI tests listed below); `crates/glue-web/tests/specs_internal_api.rs` (4 catalog internal API tests listed below); golden catalog `fixtures/specs/catalog.json`. | **Historical note (superseded):** the Phase 1 binary exposed `serve` only and catalog-update CLI subcommands were not wired. GAP-SPECS-CAT-1/CAT-2 now wire native `NativeTitleSource`, locked runtime update/check, `glue specs catalog`, and Specs-role internal catalog routes (see "Catalog and sync exposure completion" below). Live 3GPP series-page refresh remains manual/unrun (**M-network**, see manual checks). |
| Fuzzy title/filename search, release filter, latest-only, latest/duplicate badges, result fields | P, B, I-SPEC | `crates/glue-specs/src/search.rs` unit tests; `crates/glue-specs/tests/search.rs` (`score_tiers_match_legacy_exact_values`, `numeric_search_title_and_filters_match_legacy_fixture`, `duplicate_rank_breaks_equal_score_ties`, `results_rank_by_tier_using_legacy_score_key`, `search_options_and_custom_cutoff_apply`, `effective_cutoff_is_85_for_long_numeric_and_70_for_short`, `numeric_typo_fallback_returns_top_20_deterministically`, `unparsed_entries_are_included_and_sort_last`, `docx_fallback_entry_is_latest_and_searchable_by_title`, `search_order_is_deterministic_across_repeated_runs`); `fixtures/specs/search_cases.json` replayed by `crates/glue-specs/tests/goldens.rs` (`search_cases_match_expected_filenames_golden`); `crates/glue-specs/tests/benchmark_50k.rs`; benchmark example `crates/glue-specs/examples/specs_bench.rs`; `crates/glue-web/tests/specs_routes.rs` (`search_and_specs_aliases_parse_legacy_parameters`, `home_ssr_search_filters_badges_and_escaping`). | Fuzzy scoring is a deterministic pure-Rust approximation of legacy WRatio/token-set, not bit-identical; exact/contains/compact tiers, cutoffs, ranking, filters, and badges are golden-tested. |
| Directory watcher + periodic rescan, atomic index swap, no restart for new files | I-SPEC, M | `crates/glue-specs/tests/watcher.rs` (`watcher_indexes_new_file_and_stops_promptly`, `watcher_records_scan_errors_and_recovers`, `scan_once_and_clamped_interval_and_drop_joins`); `crates/glue-specs/tests/store.rs` (`hot_scan_add_update_and_delete`, `missing_archive_dir_keeps_snapshot_and_restore_recovers`, `catalog_only_change_rebuilds_index_without_archive_changes`, `malformed_catalog_retains_previous_catalog_without_degrading_health`, `catalog_removal_and_reappearance_are_picked_up`, `concurrent_readers_observe_complete_monotonic_snapshots`); `crates/glue-specs/tests/runtime.rs` (`runtime_watcher_starts_and_stops_cleanly`, `runtime_drop_stops_watcher`, `runtime_handles_archive_scan_error_without_failing_startup`). | Automated tests cover watcher add/rescan/error/recovery/atomic snapshot swap. Real migrated-archive long-running/manual watcher check on staging is not recorded (see manual checks). |
| Weekly/configured sync by release set and on-demand document fetch, dry-run, background single-run status/error output | I-SPEC, M-network | `crates/glue-specs/tests/fetch_sync.rs` (`fetch_status_shape_and_input_validation`, `fetch_archive_success_persists_status_history_events_and_reindexes`, `fetch_running_status_and_single_run_lock_across_services`, `fetch_direct_pdf_and_pdf_source_fallbacks`, `fetch_output_exists_skip_force_and_existing_destination`, `fetch_failures_absent_documents_and_output_tail`, `fetch_multiple_documents_continue_after_failure_and_dedupe`, `fetch_conversion_failure_keeps_intermediates_and_reports_process_error`, `fetch_timeout_fails_deterministically`, `fetch_dry_run_avoids_transport_and_mutations`, `fetch_title_refresh_failures_are_nonfatal_bounded_warnings_with_archive_indexed`, `fetch_title_refresh_does_not_overwrite_malformed_catalog`, `fetch_title_refresh_trigger_scope_excludes_dry_run_failure_and_sync`, `fetch_title_refresh_busy_catalog_lock_warns_without_failing_fetch`, `startup_reconciliation_marks_dead_running_fetch_failed`, `existing_control_db_upgrades_non_destructively`, `sync_auto_detects_empty_noop_validation_and_dry_run`, `sync_runs_shared_pipeline_and_shares_lock_with_fetch`, `flag_overrides_apply_partial_none_and_parse_releases`, `sync_dry_run_with_flags_avoids_transport_and_mutations`, `flag_overrides_purge_prefer_pdf_and_force_change_pipeline_behavior`, `operation_list_read_and_wait_helpers`); `crates/glue-specs/tests/settings_env.rs`; `crates/glue-specs/tests/runtime.rs`; `crates/glue-web/tests/specs_routes.rs` (`fetch_auth_csrf_validation_and_capabilities`, `fetch_without_downloader_returns_legacy_503`, `fetch_busy_returns_legacy_409_and_recovers`, `fetch_accepts_optional_flag_overrides_and_rejects_bad_flag_types`, `default_runtime_assembly_seeds_catalog_and_serves_status`); `crates/glue-web/tests/specs_internal_api.rs` (`fetch_sync_routes_dry_run_status_history_and_operations`, `fetch_sync_routes_validate_json_documents_bounds_and_errors`, `fetch_sync_routes_no_downloader_and_busy_lock`); `crates/glue-cli/tests/specs_cli.rs` (`fetch_and_sync_cli_dry_run_are_offline_and_apply_flags`, `fetch_and_sync_cli_errors_and_busy_exit_codes`); `crates/glue-3gpp/tests/transport.rs` offline fake FTP/HTTP tests; `nix/module.nix` `services.glue.specs.sync` + `flake.nix` `module-eval` Specs sync checks. | Offline fake transports cover fetch/sync/lock/status, CLI dry-run, internal routes and Nix timer wiring (see "Catalog and sync exposure completion"). Live 3GPP archive connectivity and the lftp fallback gate remain **M-network NOT RUN** (offline rule); NixOS/systemd timer execution is **NOT RUN**. |
| Absorb `spec_downloader`: 3GPP listing/fetch/convert latest PDFs, purge/prefer-pdf/release flags used by deployments | G-SPEC, M-network | `crates/glue-3gpp/tests/goldens.rs` + `fixtures/specs/downloader_cases.json` (`select_versions`, `select_downloads`, `output_exists`); `crates/glue-3gpp/tests/downloader.rs` (`document_list_*`, `document_and_series_arguments_match_legacy_parsing`, `major_version_argument_matches_legacy_parsing`, `series_selection_combines_documents_series_and_list_semantics`, `version_of_handles_multi_part_documents`, `select_versions_legacy_cases`, `select_downloads_legacy_cases`, `output_exists_matches_legacy_artifact_rules`, `pdf_*`, `discover_pdf_source_*`); `crates/glue-3gpp/tests/downloader_archive.rs` (safe extraction/limits/traversal, `process_archive_converts_multiple_documents_and_purges`, keep-on-failure, bounded `ArchiveProcessor`); `crates/glue-3gpp/tests/downloader_convert.rs` (fixed argv, fake `soffice` success/failure/timeout/output bounds); `crates/glue-3gpp/src/downloader/archive.rs`, `convert.rs`, `jobs.rs` unit/integration coverage; flag wiring in `fetch_sync.rs` (`flag_overrides_apply_partial_none_and_parse_releases`, `sync_dry_run_with_flags_avoids_transport_and_mutations`, `flag_overrides_purge_prefer_pdf_and_force_change_pipeline_behavior`), public `/api/fetch` (`fetch_accepts_optional_flag_overrides_and_rejects_bad_flag_types`) and `glue specs fetch|sync` CLI tests. | Deterministic offline replay of selection/PDF/purge/fake-conversion and deployment flag overrides (`purge`, `prefer_pdf`, `force`, `dry_run`). Native transport live gate and real `soffice` are **M-network/M-doc NOT RUN**; see below. |
| Fetch invoked by Hub action without direct file writes | I-TASK | `crates/glue-web/tests/hub_actions.rs` Specs job tests: `specs_sync_job_sends_overrides_polls_operation_and_returns_result`, `specs_fetch_job_sends_documents_and_all_flag_overrides`, `specs_failed_operation_surfaces_remote_error`, `specs_interrupted_without_error_uses_status_fallback`, `specs_busy_conflict_returns_bounded_error`, `specs_http_errors_400_503_and_other_are_bounded_and_sanitized`, `specs_job_without_peer_fails_with_configuration_hint`, `specs_job_timeout_uses_bounded_error_and_leaves_remote_running`, `specs_malformed_responses_are_rejected_defensively`, `specs_job_action_and_direct_job_share_resource_lock`; `crates/glue-web/tests/hub_daily.rs::specs_job_daily_runs_through_internal_api_and_reports_result`; `crates/glue-core/tests/config.rs` (`hub_specs_jobs_parse_operations_documents_and_flag_overrides`, `hub_specs_job_validation_rejects_misconfigured_fields`, `hub_jobs_backward_compatible_without_specs_fields`); `fixtures/hub/example-hub.toml` + `crates/glue-core/tests/hub_example_fixture.rs`; `nix/module.nix` + `flake.nix` `module-eval` Specs job options/assertions; existing `crates/glue-specs/tests/fetch_sync.rs` lock/status/event tests; `crates/glue-web/tests/specs_routes.rs` (operator-protected `/api/fetch` via Specs role); `crates/glue-web/tests/specs_internal_api.rs` (typed internal fetch/sync/status/history/operations routes, including `internal_routes_are_not_mounted_on_public_or_other_roles`); `crates/glue-cli/tests/processes.rs` role process health/manifest tests; `crates/glue-web/tests/hub_aggregation.rs` / `crates/glue-cli/tests/processes.rs` internal-Hub operation/event plumbing. | GAP-HUB-SPECS is the Hub-triggered fetch/sync path (see "Hub-triggered fetch/sync completion" below). Hub jobs/actions call only `[hub.peers] specs` internal routes and never read/write Specs archive/catalog files. Specs jobs support `type = "specs"` with `operation = "sync"` (default)/`"fetch"`, optional `documents` (required non-empty for fetch), and optional tri-state `purge`/`prefer_pdf`/`force`/`dry_run` overrides; release sets and role defaults still come from Specs role config. Live 3GPP network fetch remains **M-network not run**; deployed Hub browser/manual UI check remains **manual gate**. |
| Existing HTTP/API: `/api/search`, `/api/specs`, `/api/fetch`, `/api/fetch/status`, `/api/status`, `/healthz`, `/filter`; legacy POST/JSON keys | I-SPEC | `crates/glue-web/tests/specs_routes.rs` (`search_and_specs_aliases_parse_legacy_parameters`, `filter_aliases_match_legacy_map_shape`, `status_and_health_shapes_ok_catalog_error_and_degraded_archive`, `fetch_auth_csrf_validation_and_capabilities`, `fetch_without_downloader_returns_legacy_503`, `fetch_busy_returns_legacy_409_and_recovers`, `fetch_accepts_optional_flag_overrides_and_rejects_bad_flag_types`, `home_ssr_search_filters_badges_and_escaping`, `default_runtime_assembly_seeds_catalog_and_serves_status`); `crates/glue-cli/tests/processes.rs` (`all_roles_start_and_report_health_and_manifests`). | Route shapes, GET/POST aliases, JSON keys, auth/CSRF, status/health degraded shapes, SSR page and optional `/api/fetch` flag overrides covered over axum test router/process. No web browser automation. |
| Static document serving behind Caddy | I-SPEC | `crates/glue-web/tests/specs_routes.rs` (`static_archive_serving_security_assets_and_symlink_escape`); `crates/glue-specs/tests/index.rs` (`json_shape_matches_legacy_to_dict_and_url_quotes_like_python`); `crates/glue-specs/src/index.rs` URL quoting. | Route-level static serving and path/symlink confinement tested in-process; Caddy vhost/TLS and browser asset loading remain deployment/manual checks. |
| Config env equivalents (`STATIC`, `CATALOG`, scan interval, no-watcher, downloader/releases/timeout) | I-SPEC | `crates/glue-specs/tests/settings_env.rs` (`defaults_use_canonical_state_paths_and_legacy_defaults`, `explicit_toml_paths_override_env_and_env_fills_missing`, `empty_env_paths_are_treated_as_unset`, `releases_parse_trim_lowercase_dedupe_and_preserve_order`, `fetch_timeout_parses_integer_and_fraction_and_rejects_invalid`, `scan_interval_parses_and_rejects_negative_or_non_finite_values`, `no_watcher_only_disables_when_exactly_one`, `downloader_env_enables_native_transport_configuration`, `non_specs_role_is_rejected_with_clear_error`, `env_map_can_be_built_from_process_environment_snapshot`, `seed_catalog_settings_default_true`); `crates/glue-specs/tests/runtime.rs` (`runtime_from_config_builds_native_transport_without_connecting`, `runtime_without_downloader_reports_fetch_capability_off`, `runtime_injected_transport_overrides_disabled_env_flag`); `crates/glue-specs/tests/fetch_sync.rs` (`flag_overrides_apply_partial_none_and_parse_releases`); `nix/module.nix` `services.glue.specs.sync.releases` → `SPEC_BUTLER_RELEASES` on the Specs role/sync services, verified by `flake.nix` `module-eval`. | Avoids live connections; config/env/precedence paths are covered, including CLI `--releases` overriding settings/env and the Nix sync timer setting `SPEC_BUTLER_RELEASES`. NixOS staging/systemd behavior remains **NOT RUN**. |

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

## Catalog and sync exposure completion (GAP-SPECS-CAT/SYNC)

Provenance (integrated on the current tree):

| Gap | Task commit | Merge commit | Scope |
| --- | --- | --- | --- |
| GAP-SPECS-CAT-1 | `3b573ce` | `a4ee54e` | Native title-page source; locked catalog update/check runtime; tests |
| GAP-SPECS-CAT-2 | `a1460be` | `e192604` | `glue specs catalog` CLI; Specs internal catalog update/check API; tests |
| GAP-SPECS-SYNC-1 | `40d42dd` | `f34f83c` | `FetchFlagOverrides`; operations helpers; public/internal fetch/sync routes; `glue specs fetch\|sync`; tests |
| GAP-SPECS-SYNC-2 | `cdb63bd` | `23e4282` | NixOS `services.glue.specs.sync` service/timer + thin internal-API client; module-eval checks |

### Native title source and locked catalog update/check

- `glue_3gpp::catalog_source`: object-safe `TitlePageSource` trait (closures
  implement it) and `NativeTitleSource` (`ureq`). Defaults preserve the legacy
  request: base template
  `https://www.3gpp.org/dynareport?code={series}-series.htm`, 30 s timeout,
  Chrome-like user agent, 4 MiB response bound, ≤ 5 redirects,
  `Accept-Encoding: identity`. Series must be exactly two ASCII digits before
  URL substitution (rejects path/query injection); errors are bounded (≤ 400
  chars) and never include response bodies or credentials. `with_base_url`,
  `with_timeout`, `with_user_agent`, `with_max_response_bytes`, `with_agent`
  and pure `series_url`/`series_url_with_template`/`validate_series` helpers
  exist for offline tests. Construction performs no network I/O.
- `SpecsRuntime::{update_catalog, update_catalog_with_source, check_catalog}`:
  acquire the cross-process `specs.catalog` `ResourceLock` (under
  `<state_dir>/locks`) across load, fetch/merge, atomic write and rescan.
  Existing catalog is loaded tolerantly (missing → empty; malformed →
  `SpecsCatalogError::Load` without overwrite/fetch). Check-only selections
  (`--check` with no refresh selector) never fetch, write, rescan or emit an
  event; `--check` with `--series`/`--all-series`/`--documents` refreshes first
  then checks (legacy behavior). Selection validation returns an
  `Ok(UpdateOutcome)` with `exit_code == 2`.
- Merge/write semantics reuse `glue_3gpp::update_catalog`/`merge_series_update`:
  fetched titles override existing entries for the selected series, unrelated
  existing entries are retained, series are unioned/sorted, `source` becomes
  the default title-source template, and `generated_at` is a UTC RFC3339
  timestamp with **second precision** (workspace chrono has no clock feature;
  derived from `SystemTime`). Writes go through `Catalog::write_to` →
  `glue_core::fs::atomic_write_create_parents` (no leftover temp files), then
  the index rescans; a changed catalog emits one `spec.catalog_updated` event
  keyed `spec.catalog_updated:<generated_at>`, and a second unchanged scan emits
  no duplicate event (base scan/event-diff behavior also covered by
  `crates/glue-specs/tests/events.rs`:
  `first_startup_writes_baseline_silently_and_scans_emit_diff_events`,
  `catalog_without_generated_at_emits_nothing_and_tracks_empty_values`).
  `--all-series` continues past failed/empty series, writes the partial merge
  and exits 0; all sources failing with a non-empty catalog still rewrite it
  and exit 1; all failing with an empty catalog do not write/scan and exit 1
  (`no metadata could be fetched`).
- Lock/load behavior: held `specs.catalog` → `SpecsCatalogError::Busy`
  (`a catalog update is already running`) with no catalog/index/event mutation;
  the lock is released after success/failure. Malformed existing catalog →
  `SpecsCatalogError::Load` (`failed to load title catalog`) with no overwrite.
  Write failures map to `SpecsCatalogError::Write`.
- CAT-1 tests: `crates/glue-3gpp/tests/catalog_source.rs` (8:
  `url_builder_validates_series_and_substitutes_template`,
  `source_defaults_and_types_are_send_sync_object_safe`,
  `fetch_series_success_parses_page_and_sends_configured_headers`,
  `injected_agent_is_used_and_invalid_series_never_contacts_server`,
  `http_failure_statuses_map_to_bounded_errors`,
  `request_timeout_and_connection_errors_are_bounded`,
  `oversized_declared_and_streamed_responses_are_rejected`,
  `response_read_errors_are_mapped_without_panicking`) and
  `crates/glue-specs/tests/catalog_update.rs` (9:
  `series_and_documents_update_merges_writes_rescans_events_and_releases_lock`,
  `all_series_continues_after_failed_and_empty_series_and_writes`,
  `all_sources_failing_existing_catalog_rewrites_and_exits_one`,
  `all_sources_failing_empty_catalog_does_not_write_or_scan`,
  `check_only_reports_missing_without_fetch_write_or_scan_event`,
  `check_catalog_exit_zero_when_complete_and_exit_two_for_invalid_selection`,
  `busy_lock_returns_typed_busy_without_mutation_and_releases_after_success`,
  `malformed_existing_catalog_returns_typed_load_error_without_overwrite`,
  `runtime_catalog_types_and_constants_are_send_and_sync`).

### `glue specs catalog` CLI and Specs internal catalog API

- Command shape: `glue specs catalog [--series CSV | --all-series | --documents
  CSV | --check] [--static <dir>] [--output <path>] [--timeout <secs>]
  [--user-agent <ua>] [--json] -c <config>` (leading `-c/--config` before
  `specs` is accepted; `--series` + `--documents` may be combined, while
  `--all-series` conflicts with either). `-c` is required; config must have
  role `specs`. `--static` overrides the archive/static dir, `--output`
  overrides the catalog path, `--timeout` must be a positive finite number of
  seconds, `--user-agent` overrides the native source UA; the one-shot command
  disables the watcher. Duplicate/conflicting/unknown flags/missing values are
  usage errors.
- Exit codes: **0** success (including complete `--check`); **1** update/check
  failure (`UpdateOutcome.exit_code == 1`, missing requested documents, missing
  catalog titles, failed refresh) and runtime errors (busy lock, malformed
  catalog, wrong role config); **2** selector/input validation errors (JSON
  mode still emits the summary object with `exit_code: 2`) and argument usage
  errors. `--json` emits the stable summary keys `fetched_series`,
  `failed_series`, `warnings`, `missing_requested`, `check_missing`,
  `wrote_catalog`, `exit_code`, `error`, `catalog_count`,
  `catalog_generated_at`.
- CAT-2 tests: `crates/glue-cli/tests/specs_cli.rs` (4:
  `catalog_check_reports_missing_and_success_without_rewriting_catalog`,
  `catalog_output_override_reads_the_selected_catalog`,
  `catalog_cli_rejects_invalid_selection_usage_errors_and_wrong_role_without_network`,
  `catalog_check_reports_busy_and_malformed_catalog_as_runtime_errors`); CLI
  parser unit tests in `crates/glue-cli/src/main.rs`
  (`split_specs_args_accepts_leading_config`,
  `parses_specs_catalog_args_and_config_positions`,
  `specs_parser_rejects_duplicates_conflicts_unknown_and_bad_timeouts`); Specs
  internal API tests in `crates/glue-web/tests/specs_internal_api.rs` (4:
  `check_route_reports_missing_and_success_without_rewriting_catalog`,
  `check_route_validates_json_fields_static_dir_and_body_bounds`,
  `update_route_busy_returns_409_without_mutation`,
  `internal_routes_are_not_mounted_on_public_or_other_roles`).
- Internal API (mounted only on the Specs role internal router; absent from
  the public router and `hub`/`scas`/`sa3` internal routers, returning 404):
  - `POST /internal/v1/specs/catalog/update` and
    `POST /internal/v1/specs/catalog/check`: request is one bounded JSON object
    (≤ 64 KiB; larger → `413 payload_too_large`; whitespace/empty body →
    defaults; malformed JSON or unknown fields → `400 invalid_request`).
    Optional fields: `series` (CSV string), `documents` (CSV string),
    `all_series` (bool), `check` (bool; the check route forces it true),
    `static_dir` (absolute path, no `..`; bad value → `400 invalid_request`;
    default runtime archive dir). Success → `200` with the same compact
    `CatalogSummary` keys as CLI `--json`. Selection errors →
    `400 invalid_selection`; busy lock → `409 busy`; malformed/load/catalog
    errors → `500 specs_catalog_failed`; no Specs runtime →
    `500 specs_runtime_unavailable`; task join failure →
    `500 specs_task_failed`. Network work runs via `spawn_blocking` with the
    native source.
  - `POST /internal/v1/specs/fetch` and `POST /internal/v1/specs/sync`:
    bounded JSON object with optional `documents` (CSV string or JSON array of
    strings), and tri-state boolean flags `purge`, `prefer_pdf`, `force`,
    `dry_run` (`null`/absent keeps configured default; wrong types/unknown
    fields → `400 invalid_request`). Fetch requires non-empty `documents`
    (`400 invalid_request`, message `documents are required`); sync may omit
    documents and auto-discovers the archive (missing archive → `400
    invalid_request`). Success → `202 Accepted` with
    `{"operation": Operation, "status": FetchStatus}`; operation kind is
    `specs.fetch`/`specs.sync`, resource `specs.download`, and persisted
    params include the resolved flag values. No downloader → `503
    no_downloader`; download lock held → `409 busy` with no rows/side effects;
    other failures → `500 specs_{fetch,sync}_failed`/`specs_task_failed`.
  - Reads: `GET /internal/v1/specs/fetch/status` → `FetchStatus` (same shape
    as public `/api/fetch/status`); `GET /internal/v1/specs/history?limit=N` →
    `{"history": [...], "count": n}`; `GET
    /internal/v1/specs/operations?limit=N` → `{"operations": [...],
    "count": n}`; list `limit` defaults to 20 and clamps to 1..=200. `GET
    /internal/v1/specs/operations/{id}` → `Operation`, `400
    invalid_operation_id` for non-integers, `404 operation_not_found` for
    missing ids. Reads still work without a configured downloader.
  - SYNC-1 internal API tests:
    `fetch_sync_routes_dry_run_status_history_and_operations`,
    `fetch_sync_routes_validate_json_documents_bounds_and_errors`,
    `fetch_sync_routes_no_downloader_and_busy_lock`.

### Deployment flags: public `/api/fetch`, CLI `fetch|sync`, and library

- Public `POST /api/fetch` accepts optional JSON flags `purge`, `prefer_pdf`,
  `force`, `dry_run`: absent/`null` → `None` (keep configured default);
  booleans map directly; strings/numbers map via the legacy truthy tokens
  (trimmed, case-insensitive `1`/`true`/`yes`/`on` true, otherwise false);
  arrays/objects are rejected with `400 {"error": "invalid flag <name>"}`
  (single legacy error key). Unknown JSON fields are ignored for legacy
  compatibility. Flags are applied per-run through `FetchFlagOverrides` →
  `start_fetch_with_flags`; legacy documents validation (list or CSV string),
  auth `401`, CSRF `403`, no-downloader `503` and busy `409` (legacy status
  spread, whose `error` may be `null`) remain unchanged. Test:
  `fetch_accepts_optional_flag_overrides_and_rejects_bad_flag_types`.
- CLI: `glue specs fetch --documents CSV [--releases CSV] [--purge|--no-purge]
  [--prefer-pdf|--no-prefer-pdf] [--force] [--dry-run] [--json] [-c <config>]`
  and `glue specs sync [--documents CSV] ...` (same flags; fetch requires
  non-empty documents, sync omits documents to auto-discover the archive).
  `--purge/--no-purge` and `--prefer-pdf/--no-prefer-pdf` are tri-state when
  specified (otherwise settings defaults); `--force`/`--dry-run` are
  positive-only; duplicate/conflicting flags are usage errors. `--releases`
  accepts a comma-separated list of single ASCII alphanumeric tokens
  (trimmed/lowercased/deduped; empty/multi-char rejected) and overrides
  `SpecsSettings.major_versions` from config/env `SPEC_BUTLER_RELEASES`.
  Each command creates a one-shot runtime with the shared native HTTP
  transport and discovered `soffice`, submits a background operation via
  `start_*_with_flags`, then waits with `operations.wait` for
  `max(fetch_timeout * 4, 60s)` (timeout is a runtime error exit 1); `--json`
  prints `{operation, status}`, otherwise human output prints the operation's
  history output/plan and errors. Exit codes: 0 success, 1 runtime/operation
  failure (missing downloader, wrong role, busy lock, failed operation, wait
  timeout), 2 usage/document validation errors. Tests:
  `fetch_and_sync_cli_dry_run_are_offline_and_apply_flags` and
  `fetch_and_sync_cli_errors_and_busy_exit_codes` in
  `crates/glue-cli/tests/specs_cli.rs`; parser unit tests
  `parses_specs_fetch_and_sync_args_flags_and_config_positions` and
  `specs_fetch_sync_parser_rejects_missing_duplicates_conflicts_and_bad_releases`.
  Tests use `SPEC_DOWNLOADER=http://127.0.0.1:9/unused` with `--dry-run` only
  (assert no transport/converter calls or archive mutations); no live network.
- Library: `FetchFlagOverrides` (`Option<bool>` for `purge`, `prefer_pdf`,
  `force`, `dry_run`; serde default/round-trip, `has_any`, and `apply(base)`
  that changes only set flags) and `parse_release_filter` are exported from
  `glue_specs`. `SpecsOperations` adds `start_fetch_with_flags`,
  `start_sync_with_flags`, `operation(id)`, `list_operations(limit)`, `wait(id,
  timeout)` (with `wait_operation` kept as an alias); fetch/sync operation
  params persist `latest_only`, `extract`, `pdf`, `purge`, `prefer_pdf`,
  `force`, `dry_run`. Pipeline tests:
  `flag_overrides_apply_partial_none_and_parse_releases`,
  `sync_dry_run_with_flags_avoids_transport_and_mutations`,
  `flag_overrides_purge_prefer_pdf_and_force_change_pipeline_behavior`,
  `operation_list_read_and_wait_helpers` (asserting purge keeps/removes the
  source ZIP, `prefer_pdf` selects direct PDF vs newer archive, `force`
  bypasses existing output, and dry-run avoids transport/converter and
  filesystem mutation).

### NixOS `services.glue.specs.sync` timer and module checks

- Options: `enable` (default `false`), `interval` (default
  `"Sun *-*-* 03:00:00"`), `randomizedDelaySec` (default `"1h"`),
  `persistent` (default `true`), `releases` (default `""`; comma-separated
  single alphanumeric tokens), tri-state `purge`/`preferPdf` (default `null`),
  `force`/`dryRun` (default `false`), `timeoutSecs` (default `3600`),
  `pollIntervalSecs` (default `5`). Disabled unless both
  `services.glue.specs.enable` and `services.glue.specs.sync.enable` are true.
- Generated units: `glue-specs-sync.service` is a `oneshot` (`Restart=no`,
  `TimeoutStartSec = timeoutSecs + 60`, Specs user/group `glue-specs`,
  hardened with Specs state/archive/runtime `ReadWritePaths`, `After`/`Wants`
  `network-online.target` and `glue-specs.service`, `HOME` plus Specs
  environment/env-file). `glue-specs-sync.timer` is wanted by `timers.target`
  with `OnCalendar = interval`, `Persistent = persistent`,
  `RandomizedDelaySec = randomizedDelaySec`.
- Script: a thin `writeShellScript` using only `curl` (over the internal Unix
  socket) and `jq`. It POSTs a JSON object to
  `http://localhost/internal/v1/specs/sync` containing only set flags
  (`purge`/`prefer_pdf` when non-null, `force`/`dry_run` only when true; `{}`
  by default), extracts `.operation.id` with `jq -er`, then polls
  `GET /internal/v1/specs/operations/{id}` with a bounded loop of
  `ceil(timeoutSecs / pollIntervalSecs)` iterations sleeping
  `pollIntervalSecs`: `succeeded` exits 0; `failed`/`interrupted`/`cancelled`
  prints status/error and exits 1; unknown status or exhausted deadline exits 1.
  The script references no secrets, `/run/secrets`, `/etc/glue`, public socket,
  `systemctl`, `sudo`, `https://`, operator token or downloader env var.
  Secrets stay outside the store (`extraEnvironmentFile` is only referenced by
  systemd). `releases` non-empty sets `SPEC_BUTLER_RELEASES` on both the Specs
  role and sync services, overriding the same key in `extraEnvironment`
  (a runtime env file can still override it).
- Assertions/warnings: six module assertions reject `sync.enable` without
  `specs.enable`, blank/multiline interval, invalid `randomizedDelaySec`
  systemd span, `timeoutSecs <= 0`, `pollIntervalSecs <= 0`, and invalid
  `releases`. A warning is emitted when sync is enabled without
  `SPEC_DOWNLOADER` in `specs.extraEnvironment` or `specs.extraEnvironmentFile`
  (the endpoint returns `no_downloader` until configured).
- Offline checks (`flake.nix` `module-eval`): default/minimal configs leave the
  service/timer absent (no warnings) unless enabled; the enabled fixture
  validates unit fields, hardening/dependencies, script contents, flag payload,
  poll count/sleep and forbidden strings; the minimal fixture validates default
  timer values, `{}` payload omitting unset flags, and `SPEC_BUTLER_RELEASES`
  precedence; the invalid fixture fails all six assertions and emits the
  no-downloader warning. NixOS/systemd staging execution is **NOT RUN**.
- Example commands (manual/offline):
  `glue specs catalog --check --static /var/lib/glue/specs/archive -c specs.toml`;
  `glue specs catalog --series 33 --documents 33.858 -c specs.toml`;
  `glue specs fetch --documents 33.117 --dry-run -c specs.toml`;
  `glue specs sync --releases h --no-purge --dry-run -c specs.toml`;
  on a deployed host, `systemctl list-timers glue-specs-sync.timer` and
  `journalctl -u glue-specs-sync.service` (manual, not run here).

### Post-fetch title refresh completion (GAP-SPECS-POSTFETCH)

- **Behavior**: after a successful non-dry-run `RunKind::Fetch` operation with
  an explicit non-empty document list, the fetch pipeline refreshes catalog
  entries for those documents through the shared
  `update_catalog_locked` path (`glue_3gpp::CatalogUpdateSelection` documents
  semantics: resolve series prefixes, fetch series pages through the injected
  `TitlePageSource`, merge via `glue_3gpp::update_catalog`/`merge_series_update`).
  Existing entries and unrelated catalog fields are preserved, the catalog is
  written via `Catalog::write_to` only when `wrote_catalog`, and the index is
  rescanned. The existing post-success non-dry-run `index.scan()` still runs so
  downloaded archive files are indexed even when title refresh fails or writes
  nothing. A changed catalog emits one `spec.catalog_updated` event; the
  duplicate post-refresh scan does not emit a second event. The refreshed title
  is immediately visible in index search results.
- **Trigger scope**: only `RunKind::Fetch`, operation outcome `Ok`,
  `!options.dry_run`, and non-empty documents. Successful sync operations do
  not refresh titles (matching legacy `FetchManager` behavior), and dry-run,
  failed/interrupted fetches and empty document lists never invoke the title
  source.
- **Catalog safety**: the hook shares the extracted
  `update_catalog_locked` lock/load/merge/write/rescan rules with
  `SpecsRuntime::update_catalog_with_fetch`: acquire the cross-process
  `specs.catalog` lock under `<state_dir>/locks`, load existing catalog with
  `Catalog::load_tolerant` (malformed catalog → typed `Load` error without
  overwrite or series-page fetch), run `glue_3gpp::update_catalog`, write via
  `Catalog::write_to` only when `wrote_catalog`, then rescan the index.
- **Non-fatal warnings**: catalog lock busy/I/O, malformed catalog, write
  errors, series-page failures, empty/no-title pages, `exit_code != 0`, and a
  missing title source never fail the fetch, never change `FetchStatus.status`
  from `ok`, never set `FetchStatus.error`, and never mark history failed. Each
  failure records one bounded (≤ 500 characters + `...`), single-line,
  secret-free `warning: title refresh after fetch ...` line in the fetch
  operation output, respecting the existing 4000-character output tail, and the
  archive scan continues.
- **Injection/offline safety**: production wiring (`SpecsRuntime::from_config`
  used by the Specs role, and `glue-cli` `execute_download`) attaches
  `NativeTitleSource::new()` (construction performs no network I/O; it is only
  invoked by a successful non-dry-run fetch). Existing default constructors
  (`SpecsRuntime::from_settings`, `from_settings_with_index`, and
  `SpecsOperations::new`/`with_concurrency`/`from_runner`) keep post-fetch
  title refresh disabled (`title_source: None`). The explicit seam
  `SpecsRuntime::from_settings_with_title_source` (and
  `SpecsFetchSettings.title_source`) carries the `Option<Arc<dyn
  TitlePageSource>>` through the shared worker runtime context for offline
  tests; default-constructed fetches with no source record a skipped-refresh
  warning instead of failing. `unsafe_code = "forbid"` and no shell usage are
  preserved.
- **Tests**: `crates/glue-specs/tests/runtime.rs`
  (`runtime_fetch_with_injected_title_source_refreshes_catalog_index_and_events`,
  `runtime_from_config_builds_native_transport_without_connecting` asserting
  the native source is attached while a dry-run fetch stays offline,
  `runtime_without_downloader_reports_fetch_capability_off` and
  `runtime_injected_fake_transport_fetches_rescans_index_and_updates_revision`
  asserting default constructors stay disabled);
  `crates/glue-specs/tests/fetch_sync.rs` (`fetch_title_refresh_failures_are_nonfatal_bounded_warnings_with_archive_indexed`,
  `fetch_title_refresh_does_not_overwrite_malformed_catalog`,
  `fetch_title_refresh_trigger_scope_excludes_dry_run_failure_and_sync`,
  `fetch_title_refresh_busy_catalog_lock_warns_without_failing_fetch`, and
  `fetch_archive_success_persists_status_history_events_and_reindexes`
  asserting the default-constructor skipped-refresh warning).
- **Caveats / unrun**: sync intentionally does not refresh titles (legacy
  parity); dry-run skips title refresh; live 3GPP series-page refresh through
  the native title source remains **M-network NOT RUN** (offline tests use fake
  transports/sources only).

### Remaining limitations / assumptions

- Post-fetch automatic title refresh from the legacy `_after_fetch` hook is
  **implemented** for successful non-dry-run `RunKind::Fetch` operations with a
  non-empty document list (see "Post-fetch title refresh completion" below).
  Sync, dry-run, failed/interrupted fetches and empty document lists do not
  refresh titles, matching legacy (the legacy hook only ran when the fetch
  status was `ok`). Any refresh failure is a bounded non-fatal warning on the
  fetch output; malformed catalogs are never overwritten. Live 3GPP title
  source refreshes remain **M-network NOT RUN**.
- Live 3GPP network, real title pages and real archive sync/downloads remain
  **M-network NOT RUN**; real `soffice` conversion remains **M-doc NOT RUN**.
  No migrated-state rehearsal or staging timer run was performed.
- Catalog update/check records no persistent operation row: it uses the
  `specs.catalog` lock, atomic catalog file write and `spec.catalog_updated`
  event, and returns the summary directly from the CLI/API.
- `--releases` is not accepted by the internal fetch/sync API; use role
  config/env (`SPEC_BUTLER_RELEASES`) or the CLI override. The Nix sync timer
  relies on the role/sync service environment for releases.
- The timer script uses `curl --fail --silent --show-error`: an HTTP failure
  on POST/poll exits non-zero, but the server response body may not be shown
  in the timer log.
- `generated_at` has second precision (and the catalog event key includes it),
  so two updates within the same second can share a timestamp/event key.
- Existing Specs deviations in "Intentional assumptions / documented quirks"
  (docx serialization, fuzzy approximation, hardened ZIP extraction, fixed
  `soffice` argv, packaged seed provenance) remain unchanged.

### Hub-triggered fetch/sync completion (GAP-HUB-SPECS)

| Gap | Task commit | Scope |
| --- | --- | --- |
| GAP-HUB-SPECS | `14c3c2e` (integrated `b102567`) | Hub `specs` job config schema/validation, internal Unix API client with bounded polling, NixOS options/assertions, fixture/docs, offline tests |

- **Config schema (additive, backward compatible)**:
  `[hub.jobs.<name>] type = "specs"` accepts `operation = "sync"` (default)
  or `"fetch"`, `documents = ["33.128", ...]` (required non-empty for
  `fetch`; may be omitted for sync auto-discovery), and optional tri-state
  boolean overrides `purge`, `prefer_pdf`, `force`, `dry_run` (absent keeps
  the Specs role's configured default; `false` is sent explicitly). Document
  entries must be non-empty ASCII `[A-Za-z0-9.-]+` with no whitespace/control
  characters; leading/trailing whitespace is rejected rather than silently
  trimmed. Validation rejects `command` on specs jobs, rejects SCAS-only
  `run_etsi`/`latest_only`/`refresh_verzeichnisse`/SCAS `operation` on specs
  jobs, rejects specs-only fields/operations on command/scas jobs, and keeps
  all prior command/scas validations. Existing configs without Specs fields
  parse and validate unchanged (`operation` is optional and resolves to the
  type-specific default).
- **Execution (`glue-web::hub_actions`)**: Specs jobs and `type = "job"`
  actions wrapping them resolve `[hub.peers] specs`; missing socket fails with
  an error naming `hub.peers.specs`. Requests post to
  `/internal/v1/specs/fetch` or `/internal/v1/specs/sync` with a JSON object
  containing only configured fields (`documents` as a JSON array, booleans
  only when set, no nulls). A 202 `{operation, status}` response yields the
  remote operation id; the job polls `GET /internal/v1/specs/operations/{id}`
  until terminal (`succeeded`/`failed`/`interrupted`/`cancelled`) within the
  job timeout using injectable polling, returns bounded result JSON on
  success, and maps failed/interrupted remote errors to bounded Hub errors.
  409 busy, 400 invalid request, 503 no downloader and other statuses produce
  clear bounded/sanitized errors; malformed/missing response fields,
  mismatched ids and unknown statuses fail defensively. Timeout fails the Hub
  operation bounded without canceling the remote Specs operation (same
  semantics as SCAS jobs). The job resource/lock is shared with job actions
  and busy rejections create no new operation row. Daily jobs work through the
  same path (`specs_job_daily_runs_through_internal_api_and_reports_result`)
  with no synthetic new-document extraction.
- **NixOS module**: `services.glue.hub.jobs.<name>` exposes `type = "specs"`,
  `operation` (`null`/omitted default, `sync`/`fetch`/`update`/`ais_report_update`),
  `documents`, and tri-state `purge`/`preferPdf`/`force`/`dryRun` mapped to
  snake_case TOML keys; assertions mirror the Rust cross-field and document
  validation rules. `flake.nix` `module-eval` generates/validates both a
  default-sync and an explicit-fetch specs job and asserts the invalid
  fixtures fail with the expected messages.
- **Fixtures/docs**: `fixtures/hub/example-hub.toml` includes a synthetic
  `specs_fetch` job with document selection and flag overrides; fixture test
  and README updated.
- **Assumptions/limitations**: the Hub never writes Specs files (only calls
  the Specs internal API). Document selection and per-run flag overrides are
  per job; release set, transport configuration, and default downloader flags
  still come from Specs role config/env. Live 3GPP archive fetch/sync and
  deployed Hub browser verification remain **M-network/manual not run**;
  offline tests use fake Unix-socket Specs servers only.
- **Verification (offline)**: `cargo fmt --check`, `cargo test --workspace
  --locked` (**2043 passed, 0 failed, 13 ignored**), `cargo clippy --workspace
  --all-targets --locked -- -D warnings`, web `npm run typecheck && npm test &&
  npm run build` (**43 tests passed**), `nix fmt -- --check nix/module.nix
  flake.nix`, `nix flake check --offline --no-build --print-build-logs`, and
  `nix build .#checks.x86_64-linux.module-eval --offline --no-link` all passed.

### Verification evidence (integrated tree; no network/manual checks run)

- `cargo fmt --check`: passed (recorded through SYNC-1; SYNC-2 changed only
  Nix files).
- `cargo test --workspace --locked`: **2029 passed, 0 failed, 13 ignored**
  recorded at SYNC-1 (workspace result 2029+; the Nix-only SYNC-2 commit added
  no Rust code/tests, so the Rust suite is unchanged).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed
  (recorded through SYNC-1).
- Web gate (`cd web && npm run typecheck && npm test && npm run build`):
  typecheck, **43 tests**, and build passed (recorded integrated gate).
- Offline Nix gate: `nix flake check --offline --no-build --print-build-logs`,
  `nix build .#checks.x86_64-linux.module-eval --offline --no-link`, and nixfmt
  check (`nix fmt -- --check nix/module.nix flake.nix`) passed for the Specs
  sync module/flake changes.
- No external network, live 3GPP fetch/download, real `soffice`, Caddy/browser,
  migrated-state, or NixOS/systemd staging checks were run.

## Manual / unrun verification (not automated)

- **M-network — live archive connectivity and lftp fallback decision: NOT RUN.**
  The offline safety rule forbids external network access during this phase.
  Native FTP/HTTPS transport is the default implementation; FTPS/HTTPS code is
  compiled and exercised only against local fake servers in
  `crates/glue-3gpp/tests/transport.rs`. A live connection to the 3GPP
  FTP/FTPS/HTTPS archive and the real-environment connectivity gate that decides
  whether an lftp adapter is required have not been run. The fixed-argv lftp
  fallback adapter is therefore not implemented/verified at this point. Live
  fetch/sync downloads (including via `glue specs fetch|sync` and the Nix sync
  timer) remain unrun/offline-tested only.
- **Live series-page/title catalog refresh: NOT RUN.** `parse_series_page`,
  merge/update flow, selection validation and packaged seed are tested offline
  with synthetic HTML/JSON; no live 3GPP series-page fetch was performed. The
  Phase 1 `glue` binary exposed `serve` only, so standalone catalog update CLI
  subcommands were not wired then; **historical note superseded** by
  GAP-SPECS-CAT-1/CAT-2 (native title source, `SpecsRuntime` update/check,
  `glue specs catalog`, and Specs internal catalog routes are now implemented
  and offline-tested; see "Catalog and sync exposure completion" above). Live
  series-page refresh via the native source remains **M-network NOT RUN**.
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
