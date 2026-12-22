# Stats parity coverage (Phase 4)

This maps the `3gpp_stats -> Stats` rows and the Stats-relevant Hub/NixOS
rows in `PARITY.md` to automated tests, synthetic fixtures/goldens,
benchmarks, recorded manual checks and task commits. Phase 4 implements portal
fetch/normalize/resolve, SA3 TDoc metrics/charts/animations, attendance/country
and contribution analytics/renderers, typed recipes, immutable runs/artifacts,
the Stats internal API, `glue stats` CLI, Hub Analytics gallery, and the NixOS
Stats fetch timer.

Acceptance ids follow `PARITY.md`: **P** parsing/property tables, **G-STATS**
golden replay, **G-STATS-EXPECTED-CHANGE** intentional clean revision
filtering, **I-ARTIFACT** / **I-TASK** / **I-MANIFEST** integration, **B**
benchmark and **M*** manual verification on real state/network/browser.

All fixtures under `fixtures/stats/` are synthetic and fictional; no real
portal data, workbooks, legacy `cache/`, generated databases or private data
are committed. See `fixtures/stats/README.md` for fixture provenance,
golden structure and regeneration. Commits below are the task commits shown
in `IMPLEMENTATION_LOG.md` and their integration merge commits.

## Phase 4 implementation commits

| Task | Scope | Task commit | Integration merge |
| --- | --- | --- | --- |
| P4-01 | Shared tolerant `.xlsx` workbook reader (`calamine`) | `64a89d4` | `3fbee97` |
| P4-02 | Stats canonical DB schema/migrations, snapshots/fetch log, settings/paths | `21401c8` | `2db39d9` |
| P4-03 | Policy assets + versioned ownership resolution/review workflow | `4f13fc8` | `d2b7942` |
| P4-04 | TDoc source splitting/classification bridge | `324b29e` | `08254d8` |
| P4-05 | Portal client/pagination, immutable snapshots/fetch log (fake transports) | `5d72470` | `e4d0fdf` |
| P4-06 | Raw snapshot normalize/ingest + atomic rebuild | `d2d79d1` | `b82c85c` |
| P4-07 | SA3 registry/selectors/workbook metrics incl. uniform clean delegate/coop | `c989618` | `6be85d0` |
| P4-08 | Renderer overlay-positive and rich animation extensions | `c7e5bb5` | `835a33a` |
| P4-09 | Deterministic drawing primitives (bars/pies/lines/scatter/heatmaps) | `9b730a5` | `0883b8e` |
| P4-10 | SA3 static charts, descriptions, sidecars, `plot`/`single`/`all` recipes | `a1b73f6` | `022b0b2` |
| P4-11 | SA3 animations/frames/preparation/GIF/sidecars/raw CSV/dry-run | `084c5ca` | `dd98ef3` |
| P4-12 | Attendance/country analytics, series, HHI/newcomers/churn/graph builders | `318b84f` | `1b004fa` |
| P4-13 | Contribution/company/country analytics incl. host/negative-host/all-groups | `449b093` | `bf0c0ed` |
| P4-14 | Attendance/country/graph renderers (6 classes) + sidecars | `d7ee947` | `bd222b6` |
| P4-15 | All 22 contribution chart renderers + sidecars | `eb710dd` | `eaa28e5` |
| P4-16a | Stats control DB, immutable run/artifact store, manifests, bundles, import/prune | `e490b1e` | `70a47ae` |
| P4-16b | Recipe-to-run executor wiring every chart/analytics renderer | `cd21aa5` | `2c0792f` |
| P4-17a | Stats runtime, typed operations, locks/events, status manifest | `27f454f` | `fd2bda3` |
| P4-17b | `glue stats` CLI over the Stats runtime | `ddf3b18` | `b2eedd3` |
| P4-18 | Stats internal API + artifact streaming + AppState wiring | `0231c51` | `03ffbf1` |
| P4-19 | Hub Analytics gallery and Stats API proxy | `7f85218` | `4618180` |
| P4-20a | NixOS Stats config + weekly fetch timer + flake/process checks | `75825a2` | `2ef7c45` |
| P4-20b | Phase 4 goldens/expected-change fixture, benchmark, parity doc, gate | this task commit (`P4-20b: ...`) | see branch `task/P4-20b` |

## Stats PARITY rows

| PARITY.md capability | Acceptance | Automated tests / fixtures | Notes / assumptions |
| --- | --- | --- | --- |
| Meetings registry (`meetings.toml`), fallback discovery, selectors (`109`, label, filename, fragment), ad-hoc preference | P, G-STATS | `crates/glue-stats/tests/sa3_metrics.rs`: `registry_toml_parses_defaults_order_and_explicit_registry`, `registry_malformed_toml_is_typed_error`, `fallback_discovery_sorts_by_number_then_filename`, `fallback_discovery_without_files_is_typed_error`, `filename_helpers_match_legacy`, `workbook_load_converts_cells_and_headers`, `workbook_missing_required_column_is_typed_error_naming_sheet_and_column`, `workbook_allows_trailing_empty_styled_row_at_excel_max`, `load_meetings_loads_in_order_and_reports_missing_workbook`, `resolve_meeting_exact_number_substring_and_adhoc_preference`, `resolve_meeting_unknown_and_ambiguous_errors`, `select_range_from_to_last_step_and_errors`; `crates/glue-stats/tests/phase4_goldens.rs::sa3_plot_recipe_golden` / `sa3_animate_recipe_golden` (`fixtures/stats/dataset.json`); CLI `crates/glue-cli/tests/stats_cli.rs::stats_alias_commands_map_options_and_report_missing_sa3_inputs`, `stats_recipe_rejects_invalid_recipe_json_and_missing_inputs`. | P4-01 `64a89d4`, P4-07 `c989618`, P4-10 `a1b73f6`, P4-11 `084c5ca`, P4-16b `cd21aa5`, P4-17b `ddf3b18`, P4-20b. |
| Static charts `meetings`, `meetings-positive`, `spec`, `wi`, `scas`, `delegate`, `coop`; clean/unclean naming; source presets/regex; options only/skip/dpi/figsize/no-data | G-STATS, B | `crates/glue-stats/tests/sa3_static.rs`: `descriptions_cover_exact_legacy_keys_and_unknown_lookup`, `sidecar_writer_exact_header_lists_newlines_csv_and_atomic_writes`, `fixture_metrics_pin_clean_unclean_differences`, `plot_clean_unclean_all_sidecars_dimensions_and_determinism`, `plot_only_skip_custom_dpi_figsize_and_no_data`, `plot_source_presets_custom_regex_and_errors`, `render_all_static_uses_clean_and_unclean_defaults`, `build_static_chart_exposes_specs_and_empty_meetings_error_documentedly`; `crates/glue-stats/tests/recipes.rs::sa3_plot_recipe_outputs_sidecars_clean_unclean_and_no_data`; golden `crates/glue-stats/tests/phase4_goldens.rs::sa3_plot_recipe_golden` → `fixtures/stats/phase4/sa3_plot.golden.json`; benchmark `crates/glue-stats/examples/stats_bench.rs` (`sa3_plot_static_png_all_clean_unclean`). | P4-08 `c7e5bb5`, P4-09 `9b730a5`, P4-10 `a1b73f6`, P4-16b `cd21aa5`, P4-20b. `--top` is accepted and ignored by static charts (legacy compatibility); `--no-data` suppresses only `.txt`. Empty data surfaces a typed render error (legacy blank image is documented in code). |
| Animations: all graphs, selection, mode, top/min-value, sort, scale, durations/FPS/hold, loop, labels, title, dry-run, raw CSV, fixed stable colours/layout | G-STATS, B | `crates/glue-stats/tests/sa3_animation.rs`: `build_frames_per_meeting_cumulative_single_and_secondary`, `build_frames_aggregate_graphs_cumulative_single_and_coop_case_merge`, `prepare_frames_coop_min_value_top_precedence_and_folding`, `prepare_frames_sort_name_colors_and_per_meeting_not_folded`, `exact_sidecar_goldens_for_all_animation_graphs`, `unclean_variant_and_custom_title_sidecars_and_metric_differences`, `render_gif_dimensions_delays_holds_loop_determinism_and_suffix`, `timing_floors_fps_and_single_frame_holds`, `render_toggles_title_labels_scale_and_frame_sort_change_bytes`, `save_data_raw_csv_no_data_conflict_and_dry_run_no_writes`, `selection_last_from_to_step_and_validation_errors`, `directory_recipe_loads_selects_and_renders`, `render_all_animations_writes_all_keys_with_clean_defaults`; `crates/glue-stats/tests/recipes.rs::sa3_animate_recipe_gif_raw_csv_options_and_dry_run`; golden `crates/glue-stats/tests/phase4_goldens.rs::sa3_animate_recipe_golden` → `fixtures/stats/phase4/sa3_animate.golden.json` (clean + unclean, GIF, exact sidecar, exact frame CSV); renderer determinism `tests/rendering.rs`, `tests/render_ext.rs`, `tests/primitives.rs`; benchmark `stats_bench.rs` (`sa3_animate_gif_and_frames_csv`). | P4-08 `c7e5bb5`, P4-09 `9b730a5`, P4-11 `084c5ca`, P4-16b `cd21aa5`, P4-20b. Dry-run stores deterministic `<graph>_timeline.dry_run.json` with no GIF/sidecar; `--save-data` writes `<graph>_frames.csv`. |
| Single-meeting WI/agenda charts and clean semantics | G-STATS | `crates/glue-stats/tests/sa3_static.rs::single_charts_titles_columns_settings_and_stem`; `crates/glue-stats/tests/recipes.rs::sa3_single_and_all_recipes`; CLI `crates/glue-cli/tests/stats_cli.rs::stats_alias_commands_map_options_and_report_missing_sa3_inputs`, `crates/glue-cli/src/main.rs` parser tests `parses_stats_recipe_and_aliases_into_typed_recipes`. | P4-10 `a1b73f6`, P4-16b `cd21aa5`, P4-17b `ddf3b18`, P4-20b. Single charts are clean-only; filenames use the selected workbook stem; missing meeting/workbook is a typed error. |
| Deterministic sidecars for every image with documented header/CSV format | P, G-STATS | `crates/glue-core/tests/sidecar.rs` (7 tests: exact format/order/escaping/atomic write); `crates/glue-stats/tests/rendering.rs` (`sidecar_static_bar_is_exact_and_roundtrips`, `sidecar_animation_rows_are_exact_and_zero_filled`, `sidecar_writes_image_and_same_stem_txt`, `sidecar_rejects_bad_metadata_and_rows`); `sa3_static.rs::sidecar_writer_exact_header_lists_newlines_csv_and_atomic_writes`; `sa3_animation.rs::exact_sidecar_goldens_for_all_animation_graphs`; `attendance_render.rs::sidecar_writer_exact_format_atomic_writes_and_errors`; `contributions_render.rs::descriptions_match_legacy_and_sidecar_writer_formats_values`; all six committed goldens under `fixtures/stats/phase4/*.golden.json` pin exact `.txt` text and sidecar association. | P4-08 `c7e5bb5`, P4-10 `a1b73f6`, P4-11 `084c5ca`, P4-14 `d7ee947`, P4-15 `eb710dd`, P4-16a `e490b1e`, P4-20b. Headers keep legacy order, LF endings, `# ---` separator and minimal CSV quoting; no timestamps or host-specific data. Sidecars are associated with same-stem PNG/GIF and stored as `kind = sidecar` artifacts. |
| Portal fetch meetings/participants, login/session, backoff, env/file/keyring credentials, immutable snapshots, skip/refresh, fetch log | G-STATS, M-network | `crates/glue-stats/tests/fetch.rs`: `credentials_resolve_env_file_and_redact`, `portal_login_extracts_cookie_and_posts_with_it`, `portal_login_errors_missing_cookie_and_bad_status`, `post_retries_retryable_failures_with_backoff`, `post_non_retryable_failures_and_malformed_json_do_not_retry`, `post_retry_exhaustion_returns_last_status`, `meetings_paginate_normalize_merge_sort_and_write_atomically`, `meetings_merge_updates_existing_and_refresh_rebuilds`, `meetings_reject_malformed_portal_payloads`, `meetings_snapshots_dedupe_and_fetch_log_records_errors`, `participants_filter_paginate_skip_refresh_and_snapshot`, `participants_include_all_includes_cancelled_and_other_groups`, `participants_missing_or_malformed_meetings_file_is_typed`, `participants_truncation_reports_full_max_pages`, `participants_malformed_portal_response_preserves_existing_file`, `participants_failure_keeps_old_file_and_records_error`, `import_legacy_raw_dir_is_idempotent_and_read_only`, `import_missing_or_non_directory_raw_dir_is_typed`, `portal_fetch_service_uses_stats_paths_and_persists_snapshots`; `crates/glue-stats/tests/snapshots.rs` (5 tests); runtime/API/CLI coverage in `runtime.rs::fetch_meetings_and_participants_persist_snapshots_fetch_log_and_events`, `glue-web/tests/stats_api.rs`, `glue-cli/tests/stats_cli.rs::stats_fetch_missing_credentials_fails_before_network`, `crates/glue-cli/src/main.rs::parses_stats_fetch_commands_without_password_flags`. | P4-02 `21401c8`, P4-05 `5d72470`, P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-20a `75825a2`. **Documented limitation/deviation:** env (`GPPSTATS_USER`/`GPPSTATS_PASSWORD`) and config-referenced secret files are implemented; there is deliberate **no OS keyring fallback** in Glue (headless service; SPEC limits secrets to env/config-referenced files; See `fetch/client.rs`/`fetch/mod.rs` docs and `credentials_resolve_env_file_and_redact`). This is narrower than the literal "keyring" wording in the PARITY row and should be accepted or revised before cutover. **M-network not run**: all HTTP is injected fake transport; no live portal login/fetch or real credentials were used. |
| Normalize snapshots into documented schema, role mapping, cancellation | G-STATS | `crates/glue-stats/tests/ingest.rs`: `full_fixture_normalizes_exact_rows_and_counts`, `presence_online_and_unresolved_invariants_hold`, `truncation_uses_results_per_page_threshold`, `duplicate_meeting_id_keeps_last_entry_with_warning_and_missing_id_is_error`, `connection_level_normalization_preserves_snapshots_and_rolls_back_facts`, `atomic_ingest_creates_db_first_time_preserves_metadata_and_backs_up_previous`, `atomic_ingest_failures_leave_canonical_and_backup_untouched`, `atomic_ingest_handles_wal_database_with_uncheckpointed_rows`, `rebuild_helper_failure_is_wrapped_as_db_error`; schema/rebuild/backup `crates/glue-stats/tests/db.rs` (11 tests: `new_database_has_exact_legacy_schema_and_records_migration`, `legacy_database_without_migrations_is_preserved_and_migration_is_idempotent`, `validate_*`, `rebuild_*`, `restore_*`); runtime/CLI `runtime.rs::ingest_failure_records_failed_operation_and_leaves_database_intact`, `stats_cli.rs::stats_run_no_fetch_ingests_and_executes_attendance_run`; golden `phase4_goldens.rs::attendance_country_pie_recipe_golden` builds facts from a synthetic DB and renders. | P4-02 `21401c8`, P4-06 `d2d79d1`, P4-17a `27f454f`, P4-17b `ddf3b18`, P4-20b. Legacy quirks preserved and tested: only meeting ids with a part file inserted; `.NET` dates parsed; `group_code` rules; role mapping/other; online forces `presence_type=1`; Python truthiness for presence; sequential org/alias ids; ownership versions 0/1; duplicate ids warn/keep last; atomic staging/validation/backup. |
| Resolution pipeline/provenance/review CSV/seed/versioning/unresolved coverage | P, G-STATS | `crates/glue-stats/tests/resolve.rs`: `embedded_labels_preserve_policy_sections_and_bucket_order`, `labels_parse_custom_yaml_with_ordered_duplicate_keys`, `country_policy_matches_legacy_test_cases`, `canonical_country_and_display_name_are_exact`, `entities_normalize_base_candidates_and_stopwords`, `resolve_v1_methods_confidences_and_registration`, `resolve_v0_uses_raw_legacy_lookup_then_portal_fallback`, `seed_key_collapses_variants_and_handles_unknowns`, `resolver_overrides_reload_and_merge_shadow_seed_policy`, `malformed_overrides_return_typed_errors_without_panicking`, `export_review_writes_unresolved_rows_ordered_and_filters_version_attendance`, `read_merge_overrides_merges_sorted_and_preserves_existing_names`, `read_review_decisions_trims_countries_and_ignores_empty_rows`, `apply_review_merges_reloads_re_resolves_all_target_version_orgs`, `apply_review_with_no_decisions_is_a_noop`, `workflow_helpers_export_and_reject_bad_override_csv`; runtime/CLI `runtime.rs::resolution_export_apply_records_operations_and_confines_paths`, `stats_cli.rs::stats_resolve_export_and_apply_review_workflow`; policy assets in `crates/glue-stats/assets/`. | P4-03 `4f13fc8`, P4-17a `27f454f`, P4-17b `ddf3b18`. Version 1 order is `review override -> seed exact -> subsidiary -> geographic policy -> unresolved`; the documented legacy "exact alias" step is intentionally not implemented (legacy also did not implement it), unresolved is first-class/no guessing. Review apply is deterministic with injected/recorded timestamps and merges reloads; paths are confined to Stats state. No real ownership/portal data is committed. |
| Country/role pies; attendance timelines, animations, series/weighted metrics, chair/HHI/newcomers/retention/churn; graph builders and community/brokerage/lift reports | G-STATS, B | `crates/glue-stats/tests/analytics.rs`: `country_shares_presence_definitions_and_cancelled_filter`, `country_shares_basis_versions_weighting_and_filters`, `country_shares_top_folding_and_coverage`, `enum_parsing_and_errors`, `country_series_grains_display_names_and_filters`, `hhi_skips_unresolved_and_reports_top_country`, `hhi_from_series_is_bounded`, `newcomers_counts_first_confirmed_month_and_country`, `f2f_ratio_uses_registered_base_and_sorts_descending`, `org_churn_paths_movements_and_order`, `betweenness_path_and_triangle`, `org_graph_threshold_copresence_and_symmetry`, `group_bridges_unique_pairs_and_people_counts`, `org_lift_shape_labels_matrix_rounding_and_filters`; renderers `crates/glue-stats/tests/attendance_render.rs` (8 tests: `descriptions_match_legacy_exactly`, `sidecar_writer_exact_format_atomic_writes_and_errors`, `country_pie_png_sidecar_rows_and_options`, `roles_pie_series_order_rows_and_dimensions`, `country_timeline_gap_fill_smoothing_min_attendees_and_errors`, `animated_pie_keys_others_unresolved_frames_delays_and_errors`, `group_bridges_heatmap_selection_matrix_sidecar_and_empty`, `org_lift_heatmap_upper_triangle_sidecar_and_query_source`); recipe coverage `recipes.rs::attendance_recipes_from_db_and_data_level_inputs`, `countries_composite_renders_legacy_suite_and_contributions`; golden `phase4_goldens.rs::attendance_country_pie_recipe_golden` → `fixtures/stats/phase4/attendance_country_pie.golden.json`; benchmark `stats_bench.rs` (`attendance_country_pie_png`, `attendance_country_timeline_png`). | P4-09 `9b730a5`, P4-12 `318b84f`, P4-14 `d7ee947`, P4-16b `cd21aa5`, P4-20b. Legacy attendance definitions/weighting/version basis/presence filters/cancelled meeting exclusion, chair role ordering, HHI unresolved skip, first-seen/insertion-order ties and graph thresholds are retained; tests pin them. |
| All contribution/company/country charts: contributions/timeline, leverage(+zoom), outcomes, concentration, host/negative host (+ per-year/all groups/US-UK overlay), efficiency, spec/WI/cooperation heatmaps, presence, rework, lifecycle, cross-group | G-STATS, B | Analytics `crates/glue-stats/tests/contributions.rs` (28 tests: `totals_split_one_over_n`, `totals_excludes_unresolved_and_unclean`, `outcome_table_technical_only`, `concentration_series_basic_and_attendance`, `cooperation_pairs_uses_doc_id`, `portfolio_row_normalised`, `location_country_mapping`, `host_effect_single_meeting`, `host_effect_nonhost_baseline`, `host_effect_baseline_is_era_matched`, `display_names_prefer_exact_then_base`, `rework_table_ratio_and_threshold`, `lifecycle_series_threshold`, `cooperation_pairs_group_gov`, `negative_host_effect_sa3`, `negative_host_effect_all_groups_impl`, `negative_host_effect_all_groups_by_year_impl`, `negative_host_effect_major_countries_only`, `negative_host_effect_keeps_ten_largest_delegate_countries`, `negative_host_effect_gov_columns`, `negative_host_effect_all_groups_gov_columns`, `all_groups_coverage_counts_no_f2f`, `outcome_classification`, `norm_spec_and_adhoc_and_text`, `load_contributions_explodes_sources_and_normalizes`, `match_attendance_meetings_rules`, `attendance_tables_countries_companies_gov_and_presence`, `load_contributions_from_registry_and_xlsx`); renderers `crates/glue-stats/tests/contributions_render.rs` (13 tests incl. `render_all_renders_all_chart_classes_with_exact_sidecars_and_is_deterministic`, `country_contributions_rows_cutoffs_and_no_data`, `country_contributions_gif_frames_delays_sidecar_and_options`, `country_leverage_writes_main_and_zoom_with_cutoffs`, `outcomes_concentration_and_presence_effect_rows`, `host_effect_rows_global_baseline_and_no_data`, `negative_host_effect_mask_reasons_coverage_and_normal_chart`, `negative_host_effect_all_insufficient_by_year_and_custom_mask_reasons`, `company_efficiency_and_portfolio_heatmaps_rows_and_cutoffs`, `cooperation_lift_nodes_rows_cutoffs_and_no_data`, `rework_lifecycle_and_cross_group_cutoffs_ordering_and_rows`, `db_wrappers_render_all_groups_and_cross_group`); recipes `recipes.rs::contribution_chart_and_render_all_recipes`; goldens `phase4_goldens.rs::contribution_country_contributions_recipe_golden` → `fixtures/stats/phase4/contribution_country_contributions.golden.json`, `contribution_company_outcomes_recipe_golden` → `fixtures/stats/phase4/contribution_company_outcomes.golden.json`; benchmark `stats_bench.rs` (`contributions_country_contributions_png`, `contributions_company_outcomes_png`). | P4-04 `324b29e`, P4-13 `449b093`, P4-15 `eb710dd`, P4-16b `cd21aa5`, P4-20b. Covers all 22 chart classes including leverage+zoom, US/UK synthetic government columns, negative-host mask/coverage/by-year, tie/insertion order, `1/n` weights, cutoff defaults and no-data errors. |
| Recipe semantics (`plot`, `animate`, `single`, `all`, `countries`, `run`; period/presence/basis/version/weighted/grain options; skip-countries) | G-STATS | `crates/glue-stats/tests/recipes.rs`: `recipe_identity_normalizes_output_paths_and_validates_options`, `sa3_plot_recipe_outputs_sidecars_clean_unclean_and_no_data`, `sa3_animate_recipe_gif_raw_csv_options_and_dry_run`, `sa3_single_and_all_recipes`, `attendance_recipes_from_db_and_data_level_inputs`, `contribution_chart_and_render_all_recipes`, `legacy_import_recipe_reuses_import_semantics`, `failure_path_aborts_cleans_and_emits_failed_event`, `countries_composite_renders_legacy_suite_and_contributions`; CLI parsers `crates/glue-cli/src/main.rs` (`split_stats_args_accepts_leading_config`, `parses_stats_status_ingest_resolve_import_and_prune`, `parses_stats_recipe_and_aliases_into_typed_recipes`, `stats_parser_rejects_bad_arguments_and_unsupported_options`) + `crates/glue-cli/tests/stats_cli.rs` (9 tests incl. `stats_recipe_runs_from_json_and_file_params_and_reuses_runs`, `stats_alias_commands_map_options_and_report_missing_sa3_inputs`, `stats_run_no_fetch_ingests_and_executes_attendance_run`); API `glue-web/tests/stats_api.rs::status_recipes_ingest_import_and_resolve_flow`, `recipe_run_validation_prune_operations_events_and_missing_credentials`; Hub `glue-web/tests/analytics.rs::analytics_run_import_prune_auth_csrf_status_and_audit`. | P4-16b `cd21aa5`, P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-19 `7f85218`, P4-20b. Output-path params are stripped from identity; invalid inputs fail before creating a run; failure aborts staging and emits `stats.run.failed`; all 22 contribution charts + `render_all`; `sa3.all` defaults `skip_countries=false`; `countries` renders chart suite + org lift/bridges + contribution render all. |
| Reachability of output dirs/static charts and import of existing outputs | I-ARTIFACT | Run store `crates/glue-stats/tests/runs.rs` (`control_store_*`, `task_runner_uses_stats_source_reconciles_orphans_and_runs_operations`, `run_spec_canonicalizes_params_and_derives_deterministic_key_and_id`, `begin_run_is_immutable_reuses_existing_key_and_writes_inspectable_manifest`, `staging_publish_failure_cleanup_and_terminal_transitions`, `concurrent_begin_and_add_for_same_key_are_idempotent`, `artifacts_support_kinds_sidecars_reads_streams_hashes_and_visibility`, `artifact_paths_are_confined_and_reject_traversal_absolute_and_symlink_escapes`, `visible_bundle_zip_is_deterministic_sorted_timestamped_and_excludes_hidden`, `prune_runs_keeps_newest_skips_running_removes_dirs_and_emits_events`, `legacy_import_copies_supported_files_recursively_with_provenance_and_is_idempotent`, `identical_inputs_produce_identical_manifest_bytes_across_stores`, `list_runs_paginates_newest_first_and_persists_manifest_across_reopen`, `sidecar_candidate_scan_handles_multibyte_names_without_panicking`); runtime/CLI `runtime.rs::recipe_execution_loads_inputs_reuses_runs_and_updates_status`, `recipe_missing_inputs_return_typed_errors_and_failed_operations`, `legacy_import_and_prune_operations_record_runs_and_events`, `lock_contention_fails_cleanly_and_reopen_preserves_state_and_reconciles_orphans`, `stats_cli.rs::stats_import_and_prune_manage_immutable_runs`, `stats_recipe_rejects_invalid_recipe_json_and_missing_inputs`; API `glue-web/tests/stats_api.rs::artifact_streaming_content_types_and_path_safety`, `visible_bundles_are_deterministic_and_exclude_hidden_artifacts`, `recipe_run_validation_prune_operations_events_and_missing_credentials`; Hub `glue-web/tests/analytics.rs::analytics_manifest_and_artifact_proxy_stream_stats_bytes_safely`, `analytics_bundles_proxy_visible_artifacts_only`, `analytics_run_import_prune_auth_csrf_status_and_audit`; golden reuse assertions in all `phase4_goldens.rs` tests. | P4-16a `e490b1e`, P4-16b `cd21aa5`, P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-19 `7f85218`, P4-20b. Old static output directories are represented as immutable canonical runs under Stats state (output-path options normalized away; legacy output dirs are read-only import sources), artifacts carry kind/media/hash/visibility/sidecar association, bundles are deterministic sorted stored ZIPs with fixed 1980 timestamps excluding hidden artifacts, path traversal/symlink escapes are rejected, and prune keeps newest runs/skips active runs. |
| **Intentional change:** clean revision filtering applies to every chart including `delegate`/`coop`; unclean includes revisions | G-STATS-EXPECTED-CHANGE | `crates/glue-stats/tests/sa3_metrics.rs::revision_filter_metrics`, `delegate_fixed_order_and_intentional_clean_revision_filtering`, `coop_intentional_clean_revision_filtering`, `agenda_counts_all_sources_clean_vs_unclean`; `crates/glue-stats/tests/sa3_static.rs::fixture_metrics_pin_clean_unclean_differences`, `plot_clean_unclean_all_sidecars_dimensions_and_determinism`; `crates/glue-stats/tests/sa3_animation.rs::unclean_variant_and_custom_title_sidecars_and_metric_differences`; explicit committed fixture `fixtures/stats/expected_change.json` + golden `fixtures/stats/phase4/expected_change.golden.json` replayed by `crates/glue-stats/tests/phase4_goldens.rs::expected_change_clean_revision_filtering_golden`; also `phase4_goldens.rs::sa3_plot_recipe_golden`. | P4-07 `c989618`, P4-10 `a1b73f6`, P4-11 `084c5ca`, P4-20b. See explicit section below with numeric expectations and legacy difference note. Existing legacy-semantics tests remain unchanged; new behavior is asserted without hiding the difference. |
| Existing semantic quirks retained: source presets, coop grouping/min threshold, attendance definitions, host cutoffs, no guessing | G-STATS | `crates/glue-stats/tests/sa3_metrics.rs` (`config_constants_match_legacy_exactly`, `source_presets_and_regex_validation_errors`, `coop_parsing_artifacts_absent`, `coop_consolidates_duplicate_companies`, `coop_nokia_replacement_and_bsi_stripping`, `removed_roaming_status_and_type_metrics_are_absent`, `spec_wi_agenda_normalization_and_positive_counts`, `status_revision_and_positive_semantics`, `wi_skips_nan_and_missing_cells`, `sum_dicts_and_helpers`); `crates/glue-stats/tests/source_bridge.rs` (33 tests incl. `split_sources_cases`, `huawei_hisilicon_two_china_companies`, `bsi_variants_are_german_companies`, `company_key_*`, `classification_pass_countries`, `functional_roles_are_institutions`, `tolerance` of legacy constants); `analytics.rs` (presence/basis/version/weighting, cancelled filter, series/HHI/newcomers/churn/graph thresholds/ties); `contributions.rs` (1/n weight, unresolved exclusion, compliance/host era baseline, host/negative-host cutoffs, portfolio/rework/lifecycle/cooperation quirks, government grouping); `resolve.rs` (embedded labels/seed/legacy maps, no guessing unresolved); `ingest.rs` (legacy normalization quirks). | P4-04 `324b29e`, P4-07 `c989618`, P4-12 `318b84f`, P4-13 `449b093`, P4-14 `d7ee947`, P4-15 `eb710dd`. All historical quirks listed are pinned by deterministic unit/golden tests; no "guessing" of unresolved countries/orgs is added. |

## Parsing and property coverage check

Existing coverage was inspected and found sufficient; no padding parsing tests
were added in P4-20b beyond the golden/benchmark tests.

| Area | Existing coverage |
| --- | --- |
| Spec/release/archive filename rules | `crates/glue-3gpp/src/filename.rs` unit tests (`version_parse_matches_legacy_table`, `archive_format_and_suffix_detection`, `archive_filename_parses_butler_and_downloader_examples`, `archive_filename_rejects_non_matching_names`, `duplicate_style_detection_matches_stem_suffix`, `version_of_archive_filename_matches_downloader`, `entry_sort_key_matches_legacy_order`); `release.rs` (`release_from_letter_and_number_cover_a_to_k`, `release_rejects_letters_and_numbers_outside_a_to_k`, `release_orders_by_number`, `release_dir_letter_maps_ten_to_thirty_five`, `parse_release_dir_requires_uppercase_prefix_and_digits`); `spec_ref.rs` (`canonical_accepts_strict_archive_forms`, `canonical_rejects_non_matching_forms`, `tolerant_parse_document_matches_downloader_partition_semantics`, `tolerant_parse_document_rejects_legacy_invalid_tokens`). |
| Tolerant workbook/registry parsing | `crates/glue-3gpp/tests/workbook.rs` (5 tests: `reads_values_sheets_sparse_rows_and_formulas`, `cell_value_helpers_keep_blank_and_string_sentinels_distinct`, `opens_from_path_and_reads_first_sheet`, `reports_missing_corrupt_and_unreadable_workbooks`, `enforces_configured_limits`); `crates/glue-stats/tests/sa3_metrics.rs` registry/workbook tests; `fixtures/stats/dataset.json` / `expected_change.json` replayed through `TdocWorkbook::from_rows` in `phase4_goldens.rs`. |
| Source splitting/classification, company keys, country policy | `crates/glue-stats/tests/source_bridge.rs` (33 tests) and `resolve.rs` (16 tests); embedded text assets in `crates/glue-stats/assets/{seed.csv,legacy_companies_mapped.csv,labels.yaml}` are validated by those tests. |
| Resolution/review workflow and coverage | `crates/glue-stats/tests/resolve.rs` (all 16 tests listed in the resolution row); `runtime.rs::resolution_export_apply_records_operations_and_confines_paths`; `stats_cli.rs::stats_resolve_export_and_apply_review_workflow`. |
| Sidecar format/headers/CSV escaping | `crates/glue-core/tests/sidecar.rs` (7 tests); `crates/glue-stats/tests/rendering.rs` sidecar tests; `sa3_static.rs`, `sa3_animation.rs`, `attendance_render.rs`, `contributions_render.rs` exact sidecar tests; all six Phase 4 goldens pin exact sidecar text and image/sidecar association. |
| Policy tables (source presets, delegates, SCAS contributors, cooperation grouping) | `sa3_metrics.rs::config_constants_match_legacy_exactly`, `source_presets_and_regex_validation_errors`, `scas_counts_all_sources_in_fixed_order`, `delegate_fixed_order_and_intentional_clean_revision_filtering`, `coop_intentional_clean_revision_filtering`; `source_bridge.rs::exported_legacy_constants_are_populated`, `classification_pass_countries`; `analytics.rs::enum_parsing_and_errors`. |

## Intentional change: `G-STATS-EXPECTED-CHANGE`

SPEC §9.5 and `PARITY.md` deliberately change the legacy Python clean
revision filter to apply uniformly:

- **clean** excludes revised TDocs from every metric, including `delegate` and
  `coop`;
- **unclean** includes revised TDocs everywhere;
- other legacy semantics (delegate ignoring selected-source filter; coop using
  selected-source rows with grouping/thresholds; no guessing) are retained.

The explicit committed fixture `fixtures/stats/expected_change.json` has a
synthetic SA3 registry with 2 meetings/workbooks, including revised TDocs, and
the committed golden `fixtures/stats/phase4/expected_change.golden.json` is
replayed by
`crates/glue-stats/tests/phase4_goldens.rs::expected_change_clean_revision_filtering_golden`.
It pins exact sidecar text and the numeric expectations:

| Metric | New clean | New unclean | Legacy Python clean (documented only; no longer desired) |
| --- | --- | --- | --- |
| `delegate` | Joerg Andreas 1, Ben Lorenz 1, Michael Doubrava 0, Andreas Pashalidis 0, Lisanne Gebhardt 0 | Joerg Andreas 2, Ben Lorenz 1, Michael Doubrava 0, Andreas Pashalidis 0, Lisanne Gebhardt 1 | Joerg Andreas 2, Ben Lorenz 1, Michael Doubrava 0, Andreas Pashalidis 0, Lisanne Gebhardt 1 |
| `coop` | Nokia 1, Vivo 1 | Vivo 2, Nokia 1 | Vivo 2, Nokia 1 |

Legacy clean delegate counted every row (no revision/source filter), and
legacy clean coop counted selected-source rows including revised TDocs; those
old clean numbers matched the unclean values. The fixture stores them under
`expected_numeric.legacy_python_clean_documentation_only` with an explicit
`intentional_change_note`; the test asserts new clean differs from unclean and
from legacy clean, and pins both exact sidecars. Existing legacy-defaults
expectations were not altered or weakened (see
`sa3_metrics.rs::delegate_fixed_order_and_intentional_clean_revision_filtering`
and `coop_intentional_clean_revision_filtering`, which also retain the legacy
behavior notes in comments). `sa3_plot.golden.json` additionally shows the
clean/unclean sidecar difference on the broader synthetic corpus
(`delegate` Joerg 1→2, `coop` Vivo 2→3).

## Hub and NixOS rows relevant to Stats

| PARITY.md row | Acceptance | Automated coverage / fixtures | Commits / notes |
| --- | --- | --- | --- |
| Analytics gallery: recipes, cached parameterised runs, manifests, artifact kinds, sidecars, zip download of visible artifacts, run cap/import of existing outputs, status polling, live run | G-STATS, I-ARTIFACT | Hub `crates/glue-web/tests/analytics.rs`: `analytics_unavailable_without_stats_peer_and_status_keeps_hub_operations`, `analytics_gallery_renders_stats_status_recipes_runs_and_selected_manifest`, `analytics_manifest_and_artifact_proxy_stream_stats_bytes_safely`, `analytics_bundles_proxy_visible_artifacts_only`, `analytics_run_import_prune_auth_csrf_status_and_audit`; Stats internal API `crates/glue-web/tests/stats_api.rs` (6 tests: `stats_wiring_injects_runtime_and_rejects_non_stats_roles`, `status_recipes_ingest_import_and_resolve_flow`, `artifact_streaming_content_types_and_path_safety`, `visible_bundles_are_deterministic_and_exclude_hidden_artifacts`, `recipe_run_validation_prune_operations_events_and_missing_credentials`, `stats_internal_routes_are_absent_from_other_roles`); runtime `runtime.rs`; CLI `stats_cli.rs`; golden reuse in `phase4_goldens.rs`; benchmark `stats_bench.rs`. | P4-16a `e490b1e`, P4-16b `cd21aa5`, P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-19 `7f85218`, P4-20b. Hub renders/generates via injected Stats internal Unix socket only; no direct Stats file reads; artifact streaming streams bytes with stored media type/path containment, visible bundles are deterministic ZIPs, recipe/import/prune actions use Hub TaskRunner auth+CSRF and audit, status polling handles unavailable Stats peer. |
| NixOS module/package, state dir, daily timer, config generation, secrets outside store / Stats fetch timer integration | M-nix, B, I-ARTIFACT | `nix/module.nix` Stats role config/paths, `services.glue.stats.fetch` options/assertions, `glue-stats-fetch` oneshot + timer calling `/internal/v1/stats/fetch/meetings`, `/fetch/participants`, `/ingest` over the internal Unix socket; `flake.nix` module-eval fixture checks (defaults disabled, enabled fetch service/timer, hardening, no secret inheritance, endpoint order, no `GPPSTATS_*`/`/run/secrets`/`systemctl`/`sudo` in fetch script, no public/auth section in Stats config); process test `crates/glue-cli/tests/processes.rs::stats_role_serves_internal_stats_status_without_public_listener` (and `all_roles_start_and_report_health_and_manifests`). | P4-20a `75825a2` / `2ef7c45`. **Hub daily-timer note:** `services.glue.hub.daily` remains the Phase 0 placeholder (`glue daily` not implemented); Stats fetch is the independent Nix `glue-stats-fetch` weekly timer (`OnCalendar Sun *-*-* 03:00:00`, persistent, randomized delay 1h) calling the Stats internal API, not a Hub daily job. Credentials stay in Stats env; fetch fails closed without `GPPSTATS_USER`/`GPPSTATS_PASSWORD`. Nix evaluation/build checks passed offline (see gate); NixOS staging deployment is **M not run**. |
| Status manifest (`/healthz`, `/api/status`) with version/health/counts/capabilities/links; health page/status degraded semantics | I-MANIFEST | `crates/glue-stats/tests/runtime.rs::runtime_from_config_creates_state_and_status_transitions_degraded_to_ok`, `status_manifest_json_shape_and_degraded_database_cases`, `bounded_error_messages_are_truncated_to_the_limit`; `crates/glue-stats/src/status.rs` read-only collection; `glue-web/tests/stats_api.rs::status_recipes_ingest_import_and_resolve_flow`, `stats_internal_routes_are_absent_from_other_roles`; CLI `glue-cli/tests/stats_cli.rs::stats_status_is_read_only_and_reports_degraded_then_healthy`; process `glue-cli/tests/processes.rs::all_roles_start_and_report_health_and_manifests`, `stats_role_serves_internal_stats_status_without_public_listener`. | P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-20a `75825a2`. Stats has **internal-only** status/health endpoints (`/internal/v1/stats/status`, `/health`, no public listener/auth); read-only collection returns degraded health with explicit reasons/counts when DB/control DB/artifact dirs are missing/corrupt, derives deterministic `updated_at` from data or injected now, reports capabilities/links/latest run/last fetch, and reports degraded/unhealthy operation counts. |
| Old direct Hub writes into Spec Butler/SCAS/stats/data paths removed; internal APIs and role ownership | Architecture check | `glue-web/tests/analytics.rs` proxy tests and `glue-web/tests/stats_api.rs::stats_internal_routes_are_absent_from_other_roles`, `stats_wiring_injects_runtime_and_rejects_non_stats_roles`; `glue-web/tests/hub_aggregation.rs::hub_config_peers_parse_and_validate`; `nix/module.nix` Stats state dir owned by `glue-stats`. | P4-17a `27f454f`, P4-18 `0231c51`, P4-19 `7f85218`, P4-20a `75825a2`. Hub talks to Stats only through configured `[hub.peers] stats` Unix socket; Stats config has no public listener/auth; Hub never reads/writes Stats directories. |
| Unified operations/activity polling for Stats-triggered operations (run/import/prune/fetch/ingest/resolve) | I-TASK, I-ARTIFACT | `runtime.rs` operation/event tests (all runtime tests), `runs.rs` task-runner/reconcile tests, `glue-web/tests/stats_api.rs::recipe_run_validation_prune_operations_events_and_missing_credentials`, `glue-web/tests/analytics.rs::analytics_run_import_prune_auth_csrf_status_and_audit`, `glue-cli/tests/stats_cli.rs` operation outcomes, `glue-cli/tests/processes.rs` hub/peer event tests. | P4-17a `27f454f`, P4-17b `ddf3b18`, P4-18 `0231c51`, P4-19 `7f85218`. Stats persists operations and typed events (`stats.fetch.*`, `stats.ingest`, `stats.recipe`, `stats.run.*`, `stats.prune`, `stats.legacy_import`, resolve ops) with bounded errors and cross-process `fetch`/`db`/`runs`/`resolve` locks; startup reconciliation marks orphans. |

## Phase 4 golden replays and benchmark

### Synthetic fixtures and golden replays (`G-STATS` / `G-STATS-EXPECTED-CHANGE`)

`crates/glue-stats/tests/phase4_goldens.rs` adds six replay tests (plus one
ignored regeneration helper) that run synthetic fixtures through the full
P4-16b recipe executor and P4-16a immutable run store, and byte-compare
pretty-printed snapshots against committed goldens under
`fixtures/stats/phase4/`:

| Test | Fixture(s) → golden | Pipeline / pinned evidence |
| --- | --- | --- |
| `sa3_plot_recipe_golden` | `dataset.json` → `phase4/sa3_plot.golden.json` | `sa3.plot` (`meetings`, `delegate`, `coop`; clean+unclean; dpi 40 5x3in) → 12 artifacts: 6 PNG + 6 exact `.txt` sidecars; pins manifest, kinds/media/association, dimensions/SHA-256, exact sidecar texts, immutable rerun/reuse. |
| `sa3_animate_recipe_golden` | `dataset.json` → `phase4/sa3_animate.golden.json` | `sa3.animate` `delegate` clean and unclean (cumulative, fps 2, top 5, name sort, fixed scale, dpi 40 5x3.5in, `save_data=true`) → 3 artifacts each: GIF, exact sidecar, raw `delegate_frames.csv`; clean/unclean CSV differ; exact manifest/signature/sidecar/CSV + reuse. |
| `attendance_country_pie_recipe_golden` | `dataset.json` attendance DB → `phase4/attendance_country_pie.golden.json` | `attendance.country_pie` (v1, owner basis, confirmed F2F, 2024 period, top 5, dpi 40) over a synthetic SQLite facts DB built with the production schema; exact PNG signature, sidecar rows, manifest/reuse. |
| `contribution_country_contributions_recipe_golden` | `dataset.json` SA3 workbooks → `phase4/contribution_country_contributions.golden.json` | `contributions.chart` `country_contributions` (top 5, dpi 40 5x3in) with contribution data derived through `load_contributions_from_workbooks` (source splitting/classification); exact PNG/sidecar/manifest/reuse. |
| `contribution_company_outcomes_recipe_golden` | `dataset.json` SA3 workbooks → `phase4/contribution_company_outcomes.golden.json` | `contributions.chart` `company_outcomes` (top 5, dpi 40 5x3in) on the same synthetic contribution data; exact PNG/sidecar/manifest/reuse. |
| `expected_change_clean_revision_filtering_golden` | `expected_change.json` → `phase4/expected_change.golden.json` | `sa3.plot` `delegate`/`coop` clean+unclean on revised-TDoc fixture; pins exact clean/unclean sidecars, numeric maps, intentional-change note and legacy documentation-only values; 4 PNG + 4 `.txt`. |

All golden snapshots pin the complete manifest (`schema_version`, run id/key,
recipe, canonical params, status/origin/source, deterministic caller-injected
timestamps, sorted artifact records with `name`/`kind`/`relative_path`/
`media_type`/`size_bytes`/`sha256`/`visible`/`sidecar_for`), image dimensions
and exact SHA-256 hashes (pure-Rust deterministic renderer with bundled fonts;
see `docs/decisions/CHART_RENDERING.md`), exact sidecar text and raw CSV text,
and rerun/reuse facts. No temporary paths, wall-clock timestamps, hostnames or
random ordering are stored. Regeneration command:

```sh
source /tmp/opencode/rust-env.sh
cargo test -p glue-stats --test phase4_goldens regenerate_phase4_goldens -- --ignored
git diff -- fixtures/stats/
cargo test -p glue-stats --test phase4_goldens
```

### Benchmarks (`B`)

**Chart-renderer spike baseline** (`docs/decisions/CHART_RENDERING.md`,
`crates/glue-stats/examples/chart_bench.rs`): static PNG 1440x840 at 120 dpi
12.9–18.7 ms, 3600x2100 at 300 dpi 65–101 ms, 6-frame 720x420 GIF 17.8–27.5
ms; process peak RSS ~30–31 MiB during that small spike. Still used as the
S2-12/P4-08 reference for renderer determinism; the Phase 4 benchmark below
measures full recipe-to-run operations on a larger synthetic dataset.

**Phase 4 recipe/render/run benchmark**:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-p4-20b
cargo run --release -p glue-stats --example stats_bench
```

Environment measured in this P4-20b session (2026-12-22): Linux `7.3.8`
NixOS 26.11 x86_64, 12 logical CPUs, `rustc 1.99.1`, `cargo 1.99.0`, release
profile, Node `v22.23.2`/npm `10.9.8`, Nix `2.35.6`; peak RSS read from
`/proc/self/status` `VmHWM` (per-operation `peak_rss_mib` is the process
high-water mark at that point, monotonic; `rss_current_mib` is current
`VmRSS`).

Synthetic dataset generated in memory + temporary SQLite DB and deleted on
exit (deterministic, offline, no network/subprocess): 12 SA3 meetings,
432 TDoc rows (36/workbook; fictional titles/agendas/contacts; source strings
chosen to exercise source-bridge countries and delegate/coop/grouping),
attendance DB with 24 meetings, 120 persons, 60 orgs, 60 ownership rows and
1,200 attendance rows. Operations execute through the real P4-16b recipe
executor and P4-16a run store (manifests/artifacts/hashing/publish).

Exact measured output:

```text
dataset=synthetic_stats_bench sa3_meetings=12 sa3_docs=432 attendance_meetings=24 persons=120 orgs=60 attendance_rows=1200
operation=baseline elapsed_ms=0.00 peak_rss_mib=7.93 rss_current_mib=7.93 idle_target_mib=50
operation=sa3_plot_static_png_all_clean_unclean elapsed_ms=519.61 peak_rss_mib=11.12 rss_current_mib=10.97 artifacts=28 run_id=b93608a74c3e07be2dcf635248ed3e98755e87379772f4ce50cd26a7d105eeda
operation=sa3_animate_gif_and_frames_csv elapsed_ms=102.42 peak_rss_mib=12.09 rss_current_mib=11.87 artifacts=3 run_id=e0068c11e1a98d4996e80dff912bf54b3c6d3ed76e19e9ed37326cada8f56efd
operation=attendance_country_pie_png elapsed_ms=60.31 peak_rss_mib=12.15 rss_current_mib=12.15 artifacts=2 run_id=b417661db5b57192be8d0961d32302e913cf29dc37d1a59c5d8b1beefc608b91
operation=attendance_country_timeline_png elapsed_ms=59.76 peak_rss_mib=12.15 rss_current_mib=12.15 artifacts=2 run_id=18bb0a187661fbca421dee0dfbfc4d4da058937545432f740feb1c2753486fdb
operation=contributions_country_contributions_png elapsed_ms=53.20 peak_rss_mib=12.62 rss_current_mib=12.62 artifacts=2 run_id=51e8883f04f7efaa66ac27a56ccad37b2754aba2486ad701b522f045b38aa52d
operation=contributions_company_outcomes_png elapsed_ms=53.65 peak_rss_mib=12.68 rss_current_mib=12.68 artifacts=2 run_id=c98c86bef924edacbe2883b2ea9b6263ed7088815e00ea848a931a22338a3452
rss_target_idle_mib=50 rss_target_heavy_mib=300 baseline_peak_rss_mib=7.93 final_rss_mib=12.68 final_peak_rss_mib=12.68 idle_within_target=true heavy_within_target=true runs=6 benchmark_ok=true
```

Comparison to SPEC §10 measured goals: Stats idle target ≤ 50 MiB RSS
(baseline high-water 7.93 MiB, well inside), heavy operation target ≤ 300 MiB
RSS (final high-water 12.68 MiB, well inside). This is a synthetic
representative dataset, **not** migrated production data; real portal-sized
archive state, HTTP daemon resident set under load, and longer animations/large
contributions remain part of cutover measurement. Elapsed times are wall-clock
samples and vary with host load; `benchmark_ok=true` reports successful
operations/RSS checks, not a brittle timing assertion.

## Verification / Phase 4 exit gate

Run from worktree `/tmp/opencode/wt-p4-20b`, branch `task/P4-20b`, with
`source /tmp/opencode/rust-env.sh && export CARGO_TARGET_DIR=/tmp/opencode/target-p4-20b`
on 2026-12-22 (Linux 7.3.8 NixOS 26.11 x86_64, 12 logical CPUs, rustc 1.99.1 /
cargo 1.99.0, Node v22.23.2 / npm 10.9.8, Nix 2.35.6). All commands below
passed unless noted:

- `cargo fmt --check` — passed (no diff).
- `cargo clippy --workspace --all-targets -- -D warnings` — passed.
- `cargo test --workspace` — passed; all workspace tests green (including
  `glue-stats` `phase4_goldens`: 6 passed, 1 ignored regeneration helper;
  `glue-stats` suites: analytics 14, attendance_render 8, contributions 28,
  contributions_render 13, db 11, fetch 19, ingest 9, primitives 19, recipes
  9, render_ext 8, rendering 13, resolve 16, runs 15, runtime 10,
  sa3_animation 13, sa3_metrics 28, sa3_static 9, settings 5, snapshots 5,
  source_bridge 33; `glue-3gpp` workbook 5; `glue-web` stats_api 6 /
  analytics 5; `glue-cli` stats_cli 9 / processes 6 / 14 unit tests). 0
  failures.
- `cargo test -p glue-stats --test phase4_goldens` — passed: 6 passed, 0
  failed, 1 ignored (`regenerate_phase4_goldens`).
- `cd web && npm run typecheck && npm test && npm run build` — passed with a
  temporary symlink to the workspace's existing `web/node_modules` (removed
  afterwards; no lockfile/dependency changes): typecheck clean, 13 frontend
  tests passed (6 suites, 0 failures), build emitted `web/dist/app.js` (20871
  bytes) and `web/dist/app.css` (12322 bytes) with no tracked dist diff.
- `nix build .#checks.x86_64-linux.module-eval --offline --print-out-paths` —
  passed, output path `/nix/store/rvs68dgas2fk8havxf1pacsy67bbw7xr-glue-module-eval`;
  the check validates both default (Stats fetch disabled) and fetch-enabled
  module-eval fixtures, including role configs, no public/auth Stats config,
  timer/service hardening, endpoint order and secret non-inheritance.
- `nix flake check --offline --no-build --print-build-logs` — passed: `all
  checks passed!` (offline evaluation; omitted incompatible
  `aarch64-linux`).
- `nix flake check --offline --print-build-logs` — passed in this session:
  built the `cargo-vendor-dir`/`glue` package offline, ran the package's
  release `cargoCheckHook` test suite (all tests green including
  `phase4_goldens` 6 passed/1 ignored), `all checks passed!`. (The P4-20a log
  noted an environment-only blocker from an uncached cargo-vendor-dir fetch;
  in this session the offline build completed, so no gate expectation is
  weakened. Full NixOS deployment/staging was not run.)
- `cargo run --release -p glue-stats --example stats_bench` — passed; exact
  output recorded above (baseline peak 7.93 MiB, final peak 12.68 MiB,
  within idle 50 MiB and heavy 300 MiB targets).
- `cargo test -p glue-stats --test phase4_goldens regenerate_phase4_goldens -- --ignored`
  — run once to generate the committed goldens, then reviewed via
  `git diff -- fixtures/stats/`; normal tests read committed goldens only.

## Manual / unrun verification (not automated)

- **M-network — live portal fetch: NOT RUN.** All portal tests use injected
  fake `PortalTransport`/`Http` implementations; no live 3GPP portal login or
  credentials were used. Real login cookie, pagination, retry/backoff against
  the portal, real credentials from env/config secret files and the weekly
  NixOS fetch timer against the live portal remain manual/network checks.
  Credential resolution behavior (env/file, redaction) is unit-tested; no OS
  keyring lookup exists (see limitation above).
- **M-real — migrated state/legacy import/cutover: NOT RUN.** No real portal
  exports, legacy `cache/`, generated DB, real SA3 workbooks or migrated Stats
  state were imported; all replay/import tests use synthetic tempdirs.
  Rehearsing import/prune/recipe runs on copies of real state and the Phase 8
  migration/rollback rehearsal remain unrun. No production/legacy state was
  touched.
- **M-visual / browser — visual chart spot checks and browser/Caddy/TLS:
  NOT RUN.** Numeric tables, sidecars, image dimensions/SHA-256 determinism
  and pure-Rust rendering are automated, but visual equivalence to legacy
  matplotlib output and a browser walkthrough of the Hub Analytics gallery
  (previews, downloads, no-JS Run/import/prune, live status polling) were not
  performed in a real browser/Caddy deployment. No pixel-identical output is
  claimed (`SPEC.md §1.1`); chart visual spot checks remain manual.
- **M-nix / staging deployment: NOT RUN.** Nix offline module-eval and full
  flake check/build passed; no NixOS staging system was deployed, no Caddy
  vhost/TLS was configured/tested live, and systemd Stats/fetch services were
  not exercised as deployed processes (their in-process/process tests use temp
  sockets/temp state).

## Known limitations, assumptions and documented differences

- **Intentional clean revision filtering**: clean excludes revised TDocs in
  every metric including `delegate`/`coop`; unclean includes them. Legacy
  Python clean delegate/coop counts are intentionally different (documented
  in `fixtures/stats/expected_change.json` and `G-STATS-EXPECTED-CHANGE`
  above). No other legacy metric semantics were changed; legacy tests remain
  green.
- **Keyring credentials**: PARITY wording mentions env/file/keyring; Glue
  intentionally implements env (`GPPSTATS_USER`/`GPPSTATS_PASSWORD`) and
  config-referenced secret files only (headless service; no OS keyring
  fallback, secrets redacted in `Debug`). Flag for explicit acceptance or
  wording correction before cutover; env/file workflow is tested.
- **Resolution "exact alias" step**: the legacy resolver never implemented an
  `org_alias` exact-alias step; Glue preserves that and keeps unresolved as a
  first-class no-guess outcome, exporting/importing review CSVs for manual
  decisions. No hidden guessing was added.
- **Legacy quirks retained**: source presets/regex are case-sensitive;
  `delegate` ignores selected-source filtering; `coop` uses selected-source
  rows with grouping/zero filtering and default min-value 6 for animations;
  `bsi_positive` is not revision-filtered (legacy); static `--top` is
  accepted/ignored; attendance presence/basis/version/weighted definitions,
  cancelled-meeting exclusion, chair-role ordering, HHI unresolved skip,
  newcomer/HHI/churn/graph thresholds, host-effect era-matched baselines,
  negative-host masking/coverage/US-UK government overlays, 1/n company
  weights, insertion-order tie behavior and absence of unresolved guessing
  are all deliberately retained and test-pinned.
- **Rendering parity scope**: pure Rust (`plotters` bitmap + bundled DejaVu
  Sans, `png`, deterministic palette `gif`); data/sidecar/metadata parity is
  golden-tested, image dimensions/hashes are pinned for the current stack, and
  images are deterministic. They are not expected to be pixel-identical to
  legacy matplotlib; visual equivalence remains a manual spot check. Empty
  data returns typed errors instead of a blank image; dry-run animation stores
  deterministic JSON; raw animation CSV has the documented
  `frame,meeting,series,category,value` shape.
- **Runs/artifacts/integration**: run identity is recipe+canonical params
  (output-path options stripped); runs are immutable and reused on repeat;
  manifests/artifacts are content-hashed and path-confined; bundles contain
  visible artifacts only, sorted/stored with fixed 1980 timestamps; legacy
  output imports are read-only/idempotent; prune keeps newest runs and skips
  active ones. Hub reaches Stats only over `[hub.peers] stats` internal Unix
  socket (no Stats public listener/auth; no direct file reads/writes), and
  Stats status degrades explicitly when DB/control/dirs are missing/corrupt.
  `glue-stats-fetch` calls fetch-meetings → fetch-participants → ingest via
  that socket; Hub daily timer remains a Phase 0 placeholder and is not a
  Stats fetch trigger.
- **No real/migrated data or offline network**: all fixtures synthetic; M
  items listed above remain not run. Nix full flake check/build passed offline
  here; staging deployment and real portal connectivity are not substituted
  for by any test.
