# SA3 parity coverage (Phase 5)

This maps the `sa3_document_manager -> SA3` rows and the SA3-relevant Hub/NixOS
rows in `PARITY.md` to automated tests, synthetic fixtures/goldens, benchmarks,
recorded manual checks and task commits. Phase 5 implements archive meeting
listing/cache/selection, meeting-index workbook cache/manifest/conditional
download/manual upload, the shared filter AST/evaluator and structured builder
+ advanced text mode, contribution tables and Markdown export, filtered TDoc
downloads, the legacy public routes + typed `/api/v1` + internal API + OpenAPI,
the unified server-rendered web UI with a progressive-enhancement TypeScript
island, real MCP tools over stdio/loopback HTTP, and NixOS SA3 configuration.

Acceptance ids follow `PARITY.md`: **P** parsing/property tables, **G-SA3**
golden replay, **I-SA3** / **I-MCP** / **I-OPENAPI** / **I-MANIFEST** /
**I-TASK** integration, **B** benchmark and **M*** manual verification on real
state/network/browser.

All fixtures under `fixtures/sa3/` are synthetic and fictional; no legacy
`meeting_index_TSGS3_*.xlsx`, real workbook, cached state, downloaded document,
mail or private data is committed. See `fixtures/sa3/README.md` for fixture
provenance, what each golden pins, normalization and regeneration. Commits
below are the task commits in `IMPLEMENTATION_LOG.md` and their integration
merges.

## Phase 5 implementation commits

| Task | Scope | Task commit | Integration merge |
| --- | --- | --- | --- |
| S5-01 | SA3 config/paths/models/status types | `2f86bfb` | `bae9dab` |
| S5-02 | Meeting archive listing + cache + selection + URL derivation | `910fee0` | `fa69d38` |
| S5-03 | SA3 index workbook dialect/loading, Spec repair, filter options | `96f87d5` | `be42bd8` |
| S5-04 | Index composition cache + manifest, conditional download, manual upload/selection | `f7d262d` | `12e8d68` |
| S5-05 | Filter AST + legacy parser + structured builder | `4095380` | `e094ec5` |
| S5-06 | Filter evaluator + filter options JSON/order | `9efb703` | `2f9203a` |
| S5-07 | Contribution tables own/others/company/all, sorting, Markdown export | `09fa945` | `57682f4` |
| S5-08 | Document download selection/plan/execution with extension precedence and safety | `1c31afe` | `c726335` |
| S5-09 | SA3 runtime/service facade + typed operations/status manifest/locks | `5dc6c93` | `9545eb8` |
| S5-10 | Public legacy compatibility routes (`/health`, `/api/status`, `/meetings`, `/filter_options`, `/table`, `/webui`, `/`) | `d65ebb4` | `2b5ebee` |
| S5-11 | Typed `/api/v1` + internal API + OpenAPI JSON | `8a3ddae` | `a16aefb` |
| S5-12 | SA3 web UI SSR (upload/select/filter/tables/downloads/status) | `e726d87` | `504ceeb` |
| S5-13 | SA3 progressive-enhancement TS island + focused TS tests | `1598842` | `9fe8a23` |
| S5-14 | MCP protocol/transport core (stdio default, loopback-only `--http 127.0.0.1:5555`) | `874e3c1` | `b7a2e80` |
| S5-15 | MCP tools over real typed operations (`meetings`, `table`, `search`, `fetch`) | `23b6dd2` | `529c6d6` |
| S5-16 | Nix SA3 config + process tests + docs (retire Tkinter/dummy MCP references) | `f02003c` | `cd5722a` |
| S5-13 fix | Server structured-builder row capacity raised to match TS island (`3` initial / `8` max) | `6a9f800` | — |
| S5-17 | Phase 5 synthetic fixtures/goldens, benchmark, parity doc, verification gate | this task commit (`S5-17: ...`) | branch `task/S5-17` |

## SA3 PARITY rows

| PARITY.md capability | Acceptance | Automated tests / fixtures | Commits / notes |
| --- | --- | --- | --- |
| List SA3 meetings from FTP archive, cache/publication handling, select meeting | I-SA3, M-network | `crates/glue-sa3/tests/meetings.rs`: `parser_filters_sorts_dedupes_and_derives_paths`, `parser_keeps_legacy_prefix_regex_and_deterministic_tie_order`, `parser_uses_custom_settings_paths_and_handles_root_base`, `list_cache_hit_avoids_second_remote_call_and_honors_limit`, `list_stores_full_cache_even_when_initial_limit_is_small`, `transport_failure_falls_back_to_cache_and_records_then_clears_error`, `refresh_bypasses_cache_and_returns_updated_list`, `empty_cache_failure_returns_typed_error_and_clears_last_error`, `empty_listing_is_an_error_and_falls_back_to_existing_cache`, `selection_resolves_full_names_and_bare_identifiers_from_cache`, `selection_with_empty_cache_fabricates_without_remote_call`, `selection_uses_custom_settings_paths_and_urls`, `selection_rejects_invalid_empty_and_traversal_identifiers`; runtime operation/fallback `crates/glue-sa3/tests/runtime.rs::meetings_listing_refresh_operations_fallback_and_failure_events`; HTTP `crates/glue-web/tests/sa3_routes.rs::meetings_route_limits_default_zero_and_errors`, `crates/glue-web/tests/sa3_api.rs::meetings_refresh_auth_csrf_and_locked_errors`; MCP golden `fixtures/sa3/mcp.golden.json` (`meetings` response) and `crates/glue-sa3/tests/mcp_tools.rs::meetings_lists_limits_refreshes_and_reports_legacy_shapes`; process `crates/glue-cli/tests/processes.rs::sa3_role_serves_legacy_routes_and_shared_webui_without_network`. | `910fee0`, `5dc6c93`, `d65ebb4`, `8a3ddae`, `23b6dd2`. Offline fake transports only; live `ftp.3gpp.org` listing/download is **M-network not run** (see below). Default archive base path `/tsg_sa/WG3_Security`, sync path `/Meetings_3GPP_SYNC/SA3` and `TSGS3_` prefix are explicit `[sa3]` settings (`docs/decisions/SA3_CONFIG_AND_MCP.md`). |
| Download/cache meeting index workbook, remote mtime check, local fallback/manual upload | I-SA3 | `crates/glue-sa3/tests/index_cache.rs`: `find_index_file_matches_legacy_heuristic_table`, `first_load_downloads_writes_manifest_and_later_loads_reuse_without_download`, `newer_remote_mtime_downloads_and_replaces_workbook_and_manifest`, `transport_errors_fall_back_to_valid_cache_and_fail_without_cache`, `corrupt_cache_redownloads_and_fails_without_valid_cache_on_download_error`, `downloaded_invalid_workbook_keeps_previous_cache_intact_and_errors`, `manifest_serialization_is_deterministic_validated_and_roundtrips`, `manifest_scan_load_and_remove_helpers_work_on_cache_directory`, `manual_upload_saves_replaces_and_rejects_bad_inputs_without_touching_cache`, `manual_file_selection_enforces_containment_regular_file_symlinks_and_limit`, `invalid_meetings_are_rejected_before_any_transport_call`, `symlinked_cache_root_and_cache_files_are_rejected`, `from_settings_constructs_native_transport_without_network_and_limits_apply`; golden `fixtures/sa3/manifests.golden.json` (remote/manual manifest JSON, exact SHA-256/size) replayed by `crates/glue-sa3/tests/phase5_goldens.rs::status_and_index_manifest_goldens_replay`; workbook fixture replay `crates/glue-sa3/tests/phase5_goldens.rs::workbook_fixture_and_filter_options_golden_replay`; runtime `crates/glue-sa3/tests/runtime.rs::select_load_manual_upload_and_remove_update_selected_cache_and_operations`; UI/API `crates/glue-web/tests/sa3_routes.rs::sa3_ui_upload_multipart_success_errors_auth_csrf_and_limits`, `crates/glue-web/tests/sa3_api.rs::index_cache_load_upload_delete_and_validation`. | `96f87d5`, `f7d262d`, `5dc6c93`, `d65ebb4`, `8a3ddae`, `e726d87`. Conditional reuse compares recorded remote mtime (or `updated_at` for manual uploads); transport errors fall back to a valid local cache with warnings while a missing remote index is a typed error; downloads/uploads are atomic, size-bounded (64 MiB), path-confined and validate the SA3 dialect before replacing cache. Multipart upload uses a bounded hand-written parser (no new multipart dependency). |
| Filter options and full filter language (keywords, quoting, booleans `& \| ~`, legacy fallback/OR) | P, G-SA3 | `crates/glue-sa3/tests/workbook.rs`: `loads_legacy_headers_rows_path_bytes_and_first_sheet_only`, `missing_optional_columns_become_empty_and_required_headers_are_exact`, `missing_required_columns_return_typed_errors`, `empty_sheets_headers_only_and_malformed_inputs_are_typed`, `spec_repair_matches_legacy_regex_and_rules`, `cell_conversion_handles_numbers_booleans_blanks_whitespace_and_literals`, `meeting_index_helpers_and_filter_options_follow_legacy_rules`, `filter_options_match_legacy_json_shape_key_order_and_roundtrip`; `crates/glue-sa3/tests/filter.rs` (18 parsing/builder/plan tests incl. `parse_filter_keywords_matches_legacy_table`, `shlex_split_matches_bounded_posix_rules`, `tokenize_filter_preserves_naive_operator_spacing_and_fallback`, `parse_boolean_filter_matches_legacy_table`, `parse_simple_filters_matches_legacy_dictionary_rules`, `simple_path_retains_or_fields_and_keeps_ignored_fields_for_diagnostics`, `legacy_plan_identity_and_simple_fallback_chain`, `legacy_plan_selects_boolean_path_on_raw_operator_characters`, `structured_builder_*`, `legacy_operator_spacing_is_pinned_for_values_containing_operators`); `crates/glue-sa3/tests/filter_eval.rs` (9 tests incl. `boolean_path_table_with_negation_operators_and_regexes`, `boolean_errors_and_fallback_chain_match_legacy`, `simple_or_path_quirk_table`, `simple_and_fallback_semantics_table`, `quoted_operator_text_selects_boolean_path_with_naive_spacing`, `blank_typed_cells_follow_na_false_and_negation_semantics`, `filter_options_reexport_and_helpers_match_legacy_shape`); golden fixtures `fixtures/sa3/indexes/*.xlsx` + `workbook.golden.json` + `filter.golden.json` replayed by `phase5_goldens::workbook_fixture_and_filter_options_golden_replay` / `filter_cases_golden_replay` / `committed_index_fixtures_match_deterministic_builder`; runtime `crates/glue-sa3/tests/runtime.rs::filter_options_and_filter_rows_cover_boolean_simple_fallback_and_typed_errors`; API/UI `sa3_api::filter_options_filter_rows_and_tdoc_listing`, `sa3_routes::filter_options_route_selection_envelope_and_key_order`. | `96f87d5`, `4095380`, `9efb703`, `5dc6c93`, `d65ebb4`, `8a3ddae`. Legacy quirks deliberately preserved and golden-pinned: raw operator character detection anywhere (even inside quotes); left-to-right `&`/`|` with no precedence; quote-aware comma keywords; naive operator spacing before `shlex.split`; simple OR retains only `title`/`agenda_desc`/`source`/`agenda` and silently ignores `spec`/`type`/`status`/`release`/`wi`; AND fallback for forced/tokenization-failure paths; boolean parse/eval errors fall back to the simple path; case-insensitive regex contains for non-agenda fields; exact trimmed `agenda`; blank cells behave like NA (`~` includes them); `source` filters/options use the raw combined workbook cell, not split company names. Rust `regex` deliberately lacks Python look-around/backreferences; unsupported patterns trigger the documented fallback (see limitations). |
| Simpler structured filter builder + advanced text mode over same AST | I-SA3 | Builder/AST unit tests in `crates/glue-sa3/tests/filter.rs` (`structured_builder_roundtrips_multiple_conditions_operators_and_negation`, `structured_builder_single_condition_forces_boolean_path_for_every_field`, `structured_builder_roundtrips_values_with_spaces_commas_quotes_and_escapes`, `builder_keeps_left_to_right_order_without_precedence`, `empty_builder_and_manual_ast_rendering`, `ast_types_serde_roundtrip_and_legacy_key_spellings`); SSR/API `crates/glue-web/tests/sa3_routes.rs::sa3_ui_structured_filter_matches_advanced_and_handles_invalid_input`, `sa3_ui_structured_builder_accepts_eight_rows` (new focused server-capacity test: seven AND conditions plus an eighth title predicate narrows the result, proving all 8 rows parse), `sa3_ui_renders_upload_builder_table_hooks_and_status`; TS helpers `web/tests/sa3.test.ts` (`SA3 legacy filter text helpers` 7 tests, `SA3 TDoc select-all helpers` 2 tests, `SA3 DOM guard` 1 test). | `4095380`, `e726d87`, `1598842`, `6a9f800`. Structured rows and advanced text render/parse through the same `BooleanFilter`/`FilterPlan`; mode precedence is deterministic (explicit structured/advanced wins; auto prefers non-empty advanced text else non-empty structured rows, else advanced). Server accepts up to 8 rows (`WEBUI_INITIAL_FILTER_ROWS=3`, `WEBUI_MAX_FILTER_ROWS=8`) matching the TS island. No browser automation (manual check below). |
| Contribution tables (own vs others/company), grouping/sorting, Markdown table save/export | G-SA3 | `crates/glue-sa3/tests/table.rs`: `selection_all_own_others_company_is_case_insensitive`, `selection_errors_match_legacy_messages`, `titles_match_legacy_base_context_and_override_rules`, `default_sort_uses_agenda_spec_tdoc_with_missing_last_and_stable_ties`, `sort_uses_case_insensitive_headers_and_skips_unavailable_columns`, `custom_sort_supports_direction_and_keeps_missing_last`, `grouping_is_additive_ordered_and_default_none_stays_flat`, `golden_markdown_matches_legacy_header_escaping_links_and_blanks`, `golden_markdown_with_column_subset_none_filter_and_custom_title`, `meeting_https_path_comes_from_settings_override_or_base_path`, `build_from_meeting_index_uses_headers_rows_and_meeting_metadata`, `default_filename_and_save_are_atomic_and_contained`, `save_rejects_traversal_absolute_and_unsafe_names`, `table_and_options_round_trip_through_json`; golden `fixtures/sa3/table.golden.json` (all/own/others/company, filtered, descending blanks-last, grouped by Release including blank group) replayed by `phase5_goldens::table_markdown_golden_replay`; runtime `crates/glue-sa3/tests/runtime.rs::table_build_and_save_support_options_golden_markdown_and_bounded_failure`; API/UI `crates/glue-web/tests/sa3_routes.rs::table_route_validation_filtering_markdown_and_errors`, `sa3_ui_tables_preview_save_and_safe_download`, `crates/glue-web/tests/sa3_api.rs::table_read_validation_grouping_and_save`; MCP golden `fixtures/sa3/mcp.golden.json` (`table`) and `mcp_tools::table_generates_filtered_markdown_and_handles_errors_offline`. | `09fa945`, `5dc6c93`, `d65ebb4`, `8a3ddae`, `e726d87`, `23b6dd2`. Selection is case-insensitive literal substring on the raw `Source` cell; blank `Source` stays in `others` and never matches positive selections. Default sort is Agenda item/Spec/TDoc ascending with blanks last and stable ties; custom descending sort keeps blanks last; grouping is additive (`## <column>: <value>`), blank group renders `(blank)`; Markdown uses legacy headers, blank `Comment`/`Status` columns, `.zip` doc links, `|` escaping. Golden injects `2026-12-22T23:45:09+02:00`; production uses UTC fixed offset (see deviations). |
| Filtered document download selection/downloads | I-SA3 | `crates/glue-sa3/tests/downloads.rs`: `plan_uses_legacy_extension_precedence_and_reports_missing`, `plan_handles_names_paths_directories_and_case_sensitively`, `plan_deduplicates_preserving_first_order`, `plan_rejects_empty_selection_and_invalid_tdocs`, `plan_from_listing_lists_docs_path_and_validates_before_network`, `execute_downloads_writes_content_summary_json_and_no_temp_files`, `execute_downloads_falls_back_to_next_present_extension`, `skip_existing_and_force_behavior`, `all_failed_summary_and_errors_continue_between_documents`, `max_bytes_is_forwarded_and_enforced_by_transport`, `destination_symlink_and_crafted_traversal_are_rejected`, `destination_dir_created_for_empty_plan_and_invalid_meeting_rejected`; golden `fixtures/sa3/downloads.golden.json` (plan extension precedence/dedupe/missing + fake-transport summary with `.pdf` failure fallback to `.zip`, existing skip, failed last candidate) replayed by `phase5_goldens::download_plan_and_summary_golden_replay`; runtime `crates/glue-sa3/tests/runtime.rs::downloads_use_fake_transport_summary_extension_precedence_and_all_failed_mapping`; UI/API `crates/glue-web/tests/sa3_routes.rs::sa3_ui_download_selected_uses_fake_transport_and_summary`, `crates/glue-web/tests/sa3_api.rs::downloads_plan_execute_artifact_fetch_and_errors`; fetch artifact availability `crates/glue-sa3/tests/runtime.rs::search_and_fetch_are_deterministic_no_network_and_typed_on_missing`. | `1c31afe`, `5dc6c93`, `d65ebb4`, `8a3ddae`, `e726d87`. Extension precedence `.doc`, `.docx`, `.pdf`, `.zip`; dedupes selected TDocs in first-seen order; falls through to the next present candidate on transport failure; skips identical existing destinations under default conditional options; per-document failures continue; paths confined below the downloads directory with symlink/traversal rejection. All-failed execution maps to the legacy `No documents could be downloaded from FTP server` operation error; HTTP/Web UI use injected fake transport offline. **M-network real document downloads not run.** |
| REST endpoints `/meetings`, `/filter_options`, `/table`, `/health`, `/api/status`, `/webui`/`/`, SA3 public root + `/api/v1` | I-SA3, I-MANIFEST, I-OPENAPI | `crates/glue-web/tests/sa3_routes.rs` (13 tests): `health_status_and_manifests_are_separated_without_network`, `meetings_route_limits_default_zero_and_errors`, `filter_options_route_selection_envelope_and_key_order`, `table_route_validation_filtering_markdown_and_errors`, `webui_get_rendering_escaping_csrf_and_shell`, `webui_post_select_apply_auth_csrf_and_messages`, `sa3_runtime_wiring_injection_and_rejection`, `sa3_ui_renders_upload_builder_table_hooks_and_status`, `sa3_ui_structured_filter_matches_advanced_and_handles_invalid_input`, `sa3_ui_structured_builder_accepts_eight_rows`, `sa3_ui_upload_multipart_success_errors_auth_csrf_and_limits`, `sa3_ui_tables_preview_save_and_safe_download`, `sa3_ui_download_selected_uses_fake_transport_and_summary`; `crates/glue-web/tests/sa3_api.rs` (11 normal tests + 1 ignored OpenAPI regen): `status_health_openapi_and_legacy_shapes`, `public_and_internal_routers_are_separated`, `meetings_refresh_auth_csrf_and_locked_errors`, `index_cache_load_upload_delete_and_validation`, `filter_options_filter_rows_and_tdoc_listing`, `table_read_validation_grouping_and_save`, `search_fetch_and_selected_meeting_errors`, `downloads_plan_execute_artifact_fetch_and_errors`, `internal_sa3_api_end_to_end`, `oversized_json_and_operation_error_shapes`, `openapi_normalized_golden_is_deterministic`; OpenAPI golden `fixtures/sa3/openapi.golden.json`; process test `crates/glue-cli/tests/processes.rs::sa3_role_serves_legacy_routes_and_shared_webui_without_network` and `all_roles_start_and_report_health_and_manifests`; shared integration `crates/glue-web/tests/integration.rs::public_and_internal_manifests_and_separation`. | `d65ebb4`, `8a3ddae`, `e726d87`, `f02003c`. Legacy public `/health` exact 3-key JSON, `/api/status` exact legacy six-key manifest (filesystem-only, no network), `/meetings` legacy envelope, `/filter_options` legacy envelope/order, `/table` legacy Markdown/JSON errors, `/webui`/`/` SSR; read pages open, mutating webui POSTs require operator cookie + CSRF. Typed `/api/v1` (status/health/meetings/indexes/index/filter_options/filter/tdocs/table/search/fetch/downloads/operations/events/openapi) and internal `/internal/v1/sa3/...` are separate routers with bounded bodies; public router never exposes internal routes and internal never exposes public/legacy routes. OpenAPI is deterministic 44,224 bytes (SHA-256 pinned in `openapi.golden.json`) and pins all 19 paths/methods/operationIds/security/responses, 39 schema names, MCP tool bindings and internal API metadata; full document is not duplicated. Mentions `/api/status` legacy shape vs generic internal `/internal/v1/status` in intentional changes. |
| Web UI replaces Tkinter GUI (meeting select, filters, tables, download, status) | I-SA3, M | SSR + accessibility tests `sa3_routes::{webui_get_rendering_escaping_csrf_and_shell, webui_post_select_apply_auth_csrf_and_messages, sa3_ui_renders_upload_builder_table_hooks_and_status, sa3_ui_structured_filter_matches_advanced_and_handles_invalid_input, sa3_ui_structured_builder_accepts_eight_rows, sa3_ui_upload_multipart_success_errors_auth_csrf_and_limits, sa3_ui_tables_preview_save_and_safe_download, sa3_ui_download_selected_uses_fake_transport_and_summary}`; shared shell/skip-link/`aria-current`/no-inline-assets/security headers checked in those tests and process test; TS island tests `web/tests/sa3.test.ts` (23 total TS tests across shared + SA3 helpers/DOM guard); frontend `npm run typecheck && npm test && npm run build`. | `e726d87`, `1598842`, `6a9f800`, `f02003c`. Tkinter GUI is intentionally retired; the unified web UI covers meeting select, manual upload/selection, structured builder + advanced filter, contribution table preview/save/safe `.md` download, filtered TDoc selection/download summary, cached index/status/operations/events. `web/dist` remains committed static assets. **M-web/browser/visual walkthrough not run.** |
| MCP tools `meetings`, `table`, `search`, `fetch` | I-MCP | `crates/glue-sa3/tests/mcp_protocol.rs` (9 protocol/transport tests incl. `initialize_negotiates_protocol_and_reports_server_info`, `notifications_produce_no_response_and_ids_echo_exactly`, `handle_line_returns_compact_json_without_trailing_newline`, `tools_call_maps_results_and_backend_errors`, `parse_invalid_request_and_unknown_method_errors`, `batch_arrays_are_handled_per_json_rpc`); `crates/glue-sa3/tests/mcp_tools.rs`: `tools_list_exposes_four_real_tools_with_valid_schemas`, `meetings_lists_limits_refreshes_and_reports_legacy_shapes`, `table_generates_filtered_markdown_and_handles_errors_offline`, `search_returns_real_ranked_results_and_handles_errors_offline`, `fetch_returns_metadata_artifact_and_errors_offline`; golden `fixtures/sa3/mcp.golden.json` (`tools/list` + `meetings`/`table`/`search`/`fetch` JSON-RPC responses, table timestamp normalized) replayed by `phase5_goldens::mcp_tool_response_golden_replay`; CLI `crates/glue-cli/tests/mcp_cli.rs` (5 tests: help/usage, role mismatch, config forms/stdin EOF, stdio JSON-RPC clean stdout, loopback HTTP/shutdown) and `crates/glue-cli/tests/mcp_tools_cli.rs` (`mcp_stdio_serves_real_tools_over_cached_index_without_network`, `mcp_http_serves_real_tools_over_cached_index_without_network`); unit parser tests in `crates/glue-cli/src/main.rs` (`mcp::tests::*`). | `874e3c1`, `23b6dd2`, `f02003c`. `glue mcp` defaults to stdio and accepts only explicit loopback `--http 127.0.0.1:5555`/`[::1]:<port>` (non-loopback such as `0.0.0.0`/LAN/hostnames rejected). All four tools call real typed operations over cached/selected indexes (no network, no dummy `example.org` data); success/error shapes are deterministic compact JSON mirrored in `structuredContent`; argument/structural errors map to JSON-RPC `-32602`. |

## SA3-relevant Hub and NixOS rows

| PARITY.md row | Acceptance | Automated coverage / fixtures | Commits / notes |
| --- | --- | --- | --- |
| Status manifest (`/healthz`, `/api/status`) with version/health/counts/capabilities/links; each role; Hub aggregate | I-MANIFEST | `crates/glue-sa3/tests/foundation.rs`: `status_manifest_matches_legacy_json_shape_and_health_strings`, `updated_at_format_matches_python_isoformat_for_zero_and_fractional_microseconds`, `collect_status_scans_cached_indexes_read_only_and_ignores_other_files`, `collect_status_tolerates_missing_or_non_directory_cache_without_mutating`, `collect_status_uses_fractional_file_mtime_in_updated_at`, `index_filename_helpers_match_legacy_glob`; golden `fixtures/sa3/manifests.golden.json` (0/1/N cached indexes, updated_at formatting) replayed by `phase5_goldens::status_and_index_manifest_goldens_replay`; runtime `crates/glue-sa3/tests/runtime.rs::legacy_status_shape_is_unchanged_and_typed_status_reports_ok_and_degraded_without_mutation`; HTTP `sa3_routes::health_status_and_manifests_are_separated_without_network`, `sa3_api::status_health_openapi_and_legacy_shapes`, `crates/glue-web/tests/integration.rs::public_and_internal_manifests_and_separation`, `crates/glue-cli/tests/processes.rs::all_roles_start_and_report_health_and_manifests`, `sa3_role_serves_legacy_routes_and_shared_webui_without_network`. | `2f86bfb`, `5dc6c93`, `d65ebb4`, `8a3ddae`, `f02003c`. Public SA3 `/api/status` keeps the exact legacy six-key shape (`name`, `version`, `health`, `data`, `capabilities`, `links`) with legacy link set `/`, `/meetings`, `/filter_options`; generic role status (`role`, counts including `manifests`/`operations`/`events`, links `/api/v1`, `/internal/v1`, selected meeting, latest operation) is served on `/internal/v1/status` and `/api/v1/status`, with `/healthz` generic health and `/internal/v1/health`/`/api/v1/health` compact health. Status is read-only, filesystem/control-DB only, degrades safely when directories/DB are missing, never contacts the network. Version reports crate version `0.1.0` (legacy fallback static was `1.2`, informational). |
| Old direct Hub writes into Spec Butler/SCAS/Stats/SA3 data paths removed; replaced by role internal APIs and ownership | Architecture check | `crates/glue-web/tests/sa3_api.rs::public_and_internal_routers_are_separated`, `internal_sa3_api_end_to_end`; `crates/glue-web/tests/integration.rs::public_and_internal_manifests_and_separation`; `crates/glue-web/tests/sa3_routes.rs::sa3_runtime_wiring_injection_and_rejection`; `crates/glue-cli/tests/processes.rs::sa3_role_serves_legacy_routes_and_shared_webui_without_network`; `nix/module.nix` SA3 state dirs owned by `glue-sa3`. | `d65ebb4`, `8a3ddae`, `f02003c`. SA3 workbook cache/downloads/control DB/locks live only under `services.glue.stateDir/sa3` owned by `glue-sa3`; Hub/other roles never read/write them and no Hub SA3 filesystem-write path exists. Public/internal routes are separated and internal routes require no extra token because they are mounted only on the internal Unix socket. |
| NixOS module/package, state dir, daily timer, config generation, secrets outside store | M-nix, B | `nix/module.nix` SA3 options/assertions, generated `[sa3]` TOML, tmpfiles dirs `0750`, service user `glue-sa3`, `ReadWritePaths`, public/internal socket defaults, operator token env reference; `flake.nix` module-eval fixture checks default and custom configs plus six invalid SA3 assertions (`ftpServer`, `ftpPort`, `basePath`, `syncPath`, `myCompany`, `timeoutSecs`) and state/hardening/secret checks; `crates/glue-cli/tests/processes.rs::sa3_role_serves_legacy_routes_and_shared_webui_without_network`; SA3 config parsing/validation `crates/glue-core/tests/config.rs::{sa3_config_parses_all_optional_archive_and_client_settings, sa3_config_is_optional_and_existing_paths_still_work, sa3_config_rejects_invalid_archive_and_client_settings}`; decisions `docs/decisions/SA3_CONFIG_AND_MCP.md`. | `f02003c`. Offline Nix module-eval/flake checks passed (see gate); **NixOS staging deployment and Caddy/TLS vhost not run**. SA3 has no dedicated timer; archive refresh/index operations are on-demand via web/API/MCP/CLI. |
| Route/accessibility basics: local 24h time, skip link, `aria-current`, scoped table headers | I-AUTH, M | SA3 shared-shell SSR tests `sa3_routes::{webui_get_rendering_escaping_csrf_and_shell, sa3_ui_renders_upload_builder_table_hooks_and_status, sa3_ui_structured_builder_accepts_eight_rows}` (skip link, `main id="main"`, `aria-current`, shared CSS/JS, no inline assets, escaped values, CSRF, table headers/captions/scope); process test `sa3_role_serves_legacy_routes_and_shared_webui_without_network`; shared frontend `web/tests/*.test.ts` timestamp formatting. | `d65ebb4`, `e726d87`, `1598842`. Local 24h timestamp formatting is shared with other roles; golden table timestamp uses fixed offset for deterministic Markdown; browser visual/accessibility walkthrough is **M not run**. |

## Phase 5 golden replays and fixtures (`G-SA3`, `P`, `I-MCP`, `I-OPENAPI`)

`fixtures/sa3/README.md` lists every fixture/golden and regeneration commands.
Summary of the ordinary tests in `crates/glue-sa3/tests/phase5_goldens.rs`
(7 passing + 1 ignored regeneration helper):

| Test | Fixture(s) → golden | Pinned evidence |
| --- | --- | --- |
| `committed_index_fixtures_match_deterministic_builder` | Deterministic synthetic builder → `fixtures/sa3/indexes/*.xlsx` | Committed binary bytes match fixed-timestamp stored-ZIP builder. |
| `workbook_fixture_and_filter_options_golden_replay` | `indexes/meeting_index_TSGS3_901_Synthetic.xlsx`, `..._902_Minimal.xlsx` → `workbook.golden.json` | Loaded headers/rows; legacy columns + unknown extra column; numeric/missing Spec repair including leading-space quirk; blank/missing fields; multi-source cells; exact legacy filter options and compact JSON key order/title hint. |
| `filter_cases_golden_replay` | Same rows → `filter.golden.json` | 17 cases covering identity, boolean no-precedence both orders, comma/quote keywords (boolean + simple), simple OR retained/ignored fields, forced AND fallback + tokenization failure, case-insensitive/anchored regex, agenda exact trim/non-prefix, blank negation, multi-source substring, quoted-operator spacing quirk and parse-error fallback; pins path, indices, matched TDocs. |
| `table_markdown_golden_replay` | Same rows → `table.golden.json` | 7 table cases: all/own/others/company, filtered context, custom descending sort with blanks last, grouping by Release incl. `(blank)`; exact Markdown headers/links/pipe escaping/blanks and fixed `+02:00` generated timestamp. |
| `status_and_index_manifest_goldens_replay` | Fixed injected cache metadata / fixture bytes → `manifests.golden.json` | Legacy status manifest JSON for 0/1/N indexes with deterministic `updated_at` formatting; exact pretty remote/manual index-cache manifest JSON with SHA-256/size. |
| `download_plan_and_summary_golden_replay` | Fixture rows + fake transport → `downloads.golden.json` | Extension precedence, fallback candidates, dedupe, missing, `.pdf` failure fallback to `.zip`, existing skip and failed-last-candidate summary; only temp destination prefix normalized to `<downloads>/...`. |
| `mcp_tool_response_golden_replay` | Fixture workbook + fake transport + `Sa3Runtime` → `mcp.golden.json` | JSON-RPC `tools/list` and `tools/call` responses for `meetings`, `table`, `search`, `fetch` with real tool backend and no network; only table `Generated on:` line normalized to `<current-utc>`. |
| `openapi_normalized_golden_is_deterministic` (in `crates/glue-web/tests/sa3_api.rs`) | Served `/api/v1/openapi.json` → `openapi.golden.json` | Normalized paths/methods/operationIds/security/response codes/request content types, 39 schema names, `ErrorResponse` required keys, security schemes, MCP tool bindings, internal API metadata, exact byte length/SHA-256 and repeated-request byte determinism. Full document not duplicated. |
| `regenerate_phase5_goldens` / `regenerate_openapi_golden` (`#[ignore]`) | Rewrites fixtures/goldens | Reviewed via `git diff -- fixtures/sa3/`; never run in ordinary CI. |

No Python, network, external services or `soffice` are used by normal tests or
golden generation.

## Benchmark (`B`) and SPEC §10 memory targets

Command:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s5-17
cargo run --release -p glue-sa3 --example sa3_bench
```

Environment measured in this S5-17 session (2026-12-22): Linux `7.3.8` NixOS
26.11 x86_64, 12 logical CPUs, `rustc 1.99.1`, `cargo 1.99.0`, Node `v22.23.2` /
npm `10.9.8`, Nix `2.35.6`, release profile. Peak RSS is `/proc/self/status`
`VmHWM` (monotonic high-water mark); `rss_current_mib` is `VmRSS`.

The benchmark generates its own deterministic synthetic dataset offline in a
temp directory removed on exit: one 10,000-row meeting-index workbook
(11 legacy headers, numeric Spec repair rows, missing Spec rows with title
markers, fictional companies/titles/agendas), 12 cached index files for status
scan, and an in-memory fake transport for runtime/MCP operations. No network,
subprocess, shell or real/private data is used.

Exact measured output (latest run):

```text
dataset=synthetic_sa3_bench meetings=1 index_rows=10000 cached_indexes=12 my_company=Firma Alpha
operation=baseline elapsed_ms=0.00 peak_rss_mib=3.93 rss_current_mib=3.93 idle_target_mib=50
setup_workbook elapsed_ms=34.19 bytes=8634768
operation=workbook_load_spec_repair_filter_options elapsed_ms=65.34 peak_rss_mib=37.02 rss_current_mib=37.02 rows=10000 headers=11 filter_option_values=77
operation=filter_eval_complex_boolean elapsed_ms=71.56 per_iteration_ms=1.4313 iterations=50 peak_rss_mib=37.28 rss_current_mib=37.28 rows=10000 matched=3358 path=Some(Boolean)
operation=table_build_markdown elapsed_ms=5.45 peak_rss_mib=37.34 rss_current_mib=37.34 rows=6000 markdown_bytes=1407408
operation=status_scan elapsed_ms=0.06 peak_rss_mib=63.54 rss_current_mib=63.54 indexes=12
operation=runtime_search_cached_index elapsed_ms=20.86 peak_rss_mib=69.14 rss_current_mib=69.14 total_matches=8000 results=20
operation=mcp_search_cached_index elapsed_ms=17.97 peak_rss_mib=71.23 rss_current_mib=71.23 results=20
operation=mcp_table_filtered_markdown elapsed_ms=11.18 peak_rss_mib=71.23 rss_current_mib=71.23 table_bytes=588315
rss_target_idle_mib=50 rss_target_heavy_mib=300 baseline_peak_rss_mib=3.93 final_rss_mib=71.23 final_peak_rss_mib=71.23 idle_within_target=true heavy_within_target=true benchmark_ok=true
```

(`setup_workbook` is the untimed stderr setup line; all `operation=` lines are
stdout measurements.)

Comparison to SPEC §10 measured goals: SA3 idle target ≤ 50 MiB RSS — baseline
high-water after startup/dataset constants is **3.93 MiB**, well inside.
Heavy operation target ≤ 300 MiB RSS — process high-water after loading the
10,000-row workbook, building/rendering a 6,000-row Markdown table (1.4 MB),
scanning 12 cached indexes, running cached runtime search and MCP
search/table is **71.23 MiB**, well inside. This is a synthetic representative
dataset, **not** migrated production state, a deployed long-running HTTP
service under concurrent load, or a real 3GPP workbook; production idle/resident
RSS and large real-workbook behavior remain cutover measurements. Timing
values vary with host load; `benchmark_ok=true` reports completed operations
and RSS goal checks, not brittle timing assertions.

## Verification / Phase 5 exit gate

Run from worktree `/tmp/opencode/wt-s5-17`, branch `task/S5-17`, on 2026-12-22
with `source /tmp/opencode/rust-env.sh && export CARGO_TARGET_DIR=/tmp/opencode/target-s5-17`.
All commands below passed unless noted:

- `cargo fmt --check` — passed (no diff).
- `cargo clippy --workspace --all-targets -- -D warnings` — passed.
- `cargo test --workspace` — passed; all workspace unit/integration tests green,
  0 failures (includes `glue-sa3`: 2 unit + downloads 12, filter 18,
  filter_eval 9, foundation 13, index_cache 13, mcp_protocol 9, mcp_tools 5,
  meetings 14, phase5_goldens 7 passed/1 ignored, runtime 11, table 14,
  workbook 8; `glue-web`: sa3_api 11 passed/1 ignored, sa3_routes 13,
  integration 11; `glue-cli`: mcp_cli 5, mcp_tools_cli 2, processes 7; plus all
  other crate suites).
- `cargo test -p glue-sa3 --test phase5_goldens` — passed: 7 passed, 0 failed,
  1 ignored (`regenerate_phase5_goldens`).
- `cargo test -p glue-web --test sa3_api openapi_normalized_golden_is_deterministic`
  — passed; OpenAPI bytes deterministic and match `fixtures/sa3/openapi.golden.json`.
- `cargo test -p glue-web --test sa3_routes sa3_ui_structured_builder_accepts_eight_rows`
  — passed; focused 8-row structured submission capacity test.
- Ignored regeneration helper was run once to author fixtures/goldens and
  reviewed with `git diff -- fixtures/sa3/`; normal tests read committed files
  only and do not rewrite them.
- `cd web && npm run typecheck && npm test && npm run build` — passed with a
  temporary symlink to the workspace's existing `web/node_modules` (removed
  afterwards; no lockfile/dependency changes): typecheck clean, 23 frontend
  tests passed (9 suites, 0 failures), build emitted `web/dist/app.js` (42819
  bytes) and `web/dist/app.css` (12322 bytes) with no tracked dist diff.
- `nix build .#checks.x86_64-linux.module-eval --offline --print-out-paths --no-link`
  — passed; module-eval validates default and custom SA3 generated configs,
  six invalid-setting assertions, state dirs/tmpfiles/hardening/secret
  non-inheritance. (Store output path hash depends on tree state; evaluation
  passed.)
- `nix flake check --offline --no-build --print-build-logs` — passed: `all
  checks passed!` (offline evaluation; omitted incompatible `aarch64-linux`).
- `nix flake check --offline --print-build-logs` — passed after the new
  fixture files were staged in Git: built `glue-0.1.0` offline and ran the
  full release test suite including `phase5_goldens` (7 passed/1 ignored) and
  `openapi_normalized_golden_is_deterministic`; `all checks passed!`.
  **Environment/workflow note:** an earlier full flake run failed only because
  untracked new files under `fixtures/sa3/` were excluded from the Nix Git
  source archive (`openapi.golden.json` not found); staging/tracking the files
  resolved it. No check expectation was changed.
- `cargo run --release -p glue-sa3 --example sa3_bench` — passed; exact output
  recorded above (baseline peak 3.93 MiB, final peak 71.23 MiB, within idle
  50 MiB and heavy 300 MiB targets).

## Manual / unrun verification (not automated)

- **M-network — real `ftp.3gpp.org` meeting listing/index/download: NOT RUN.**
  All archive, index download, conditional mtime cache, manual upload and
  document download tests use fake `RemoteTransport` implementations. Live
  anonymous FTP listing of `/tsg_sa/WG3_Security`, real `TSGS3_*` folder
  selection, remote MDTM check/conditional index download, real index workbook
  fetch, live document `.doc/.docx/.pdf/.zip` download and real archive
  connectivity remain manual checks before cutover.
- **M — real cached/migrated SA3 indexes: NOT RUN.** No legacy
  `meeting_index_TSGS3_*.xlsx`, real cached workbook, control DB or downloaded
  documents were imported or replayed; every replay/UI/API/MCP test uses
  synthetic workbooks/temp state and fictional data. Rehearsing Phase 8
  migration/rollback on real SA3 state copies is unrun.
- **M-web/browser/visual — browser walkthrough, visual/accessibility check,
  Caddy/TLS: NOT RUN.** SSR HTML/security headers/CSRF/auth/escaping/no-inline
  assets and TS helper behavior are automated in-process; an actual browser
  walkthrough of `/webui` (meeting select, structured builder add/remove rows,
  live filter preview, upload, table preview/save/download, TDoc selection
  download summary, status polling, no-JS fallback) over Caddy/TLS was not
  performed.
- **M-nix / staging deployment: NOT RUN.** Nix offline module-eval and full
  flake check passed; no NixOS staging system was deployed, no Caddy vhost/TLS
  was configured/tested live, no systemd SA3 service/state/permissions were
  exercised as deployed processes, and no real external MCP client was run
  beyond stdio/loopback JSON-RPC tests.
- **Phase 8 migration/cutover: NOT RUN.** Role state migration, copy/validate/
  backup, cutover order and rollback rehearsal are later-phase/manual work.

## Intentional changes, deviations and known limitations

- **Tkinter GUI replaced by unified web UI:** intentional per SPEC §9.6/§12
  and `PARITY.md`; no Tkinter runtime/dependency is shipped. Legacy workflows
  are covered by `/webui`/`/` SSR with progressive enhancement and HTTPS API,
  not a desktop window.
- **Dummy MCP `search`/`fetch` and public `0.0.0.0:5555` retired:** intentional
  per SPEC §8.1/§12. `meetings`/`table`/`search`/`fetch` call real typed
  operations over cached/selected SA3 state, return legacy-shaped JSON without
  `example.org` dummy data, and `glue mcp` defaults to stdio with explicit
  loopback-only HTTP (`127.0.0.1:5555`/`[::1]`); non-loopback addresses are
  rejected.
- **Public `/api/status` exact legacy six-key shape vs generic internal
  manifest:** preserved legacy `name`/`version`/`health`/`data`/`capabilities`/
  `links` on public `/api/status`; the generic role manifest (`role`, typed
  counts/capabilities/links, selected meeting, latest operation) lives at
  `/internal/v1/status` and `/api/v1/status`. This dual shape is a documented
  compatibility arrangement, not an accidental inconsistency.
- **Version `0.1.0` vs legacy `1.2`:** SA3 `/api/status`, `/health`, MCP
  `serverInfo` and OpenAPI report the crate/workspace version `0.1.0`; legacy
  read `pyproject.toml`/static `1.2`. Informational only.
- **Selected meeting state is process-local in-memory:** `Sa3Runtime` keeps
  the selected meeting/index in memory (`SelectedMeetingState`) for the
  process lifetime; it is not persisted to the control DB and resets on
  restart. Mutations (refresh/load/upload/remove/download/table save) persist
  operation/event rows and use `sa3.workbooks`/`sa3.downloads` cross-process
  locks, but read-only operations can target an explicit meeting/cached index
  without selection. Stateless per-request explicit meeting selection remains
  available in `/api/v1` and MCP.
- **Open GET/table vs operator+CSRF mutations:** SA3 read pages and read-only
  routes (`/`, `/webui` GET, `/meetings`, `/filter_options`, `/table`,
  `/api/v1` GET/filter/table without `save`, search/fetch/read status) stay
  open for legacy/MCP compatibility; mutating webui POSTs and typed mutations
  (refresh/load/upload/delete/download, `table` with `save=true`) require
  operator session + CSRF (or explicit operator auth on standalone API), with
  constant-time auth and path/body limits.
- **Legacy filter quirks preserved deliberately:** left-to-right `&`/`|` no
  precedence; raw operator-character path selection even inside quotes; naive
  operator spacing before shell tokenization (`R&D` inside quotes); simple OR
  ignores `spec`/`type`/`status`/`release`/`wi`; simple AND fallback; regex
  boolean matching on non-agenda fields with exact trimmed `agenda`; blank
  cells behave like NA including `~` true; comma/quoted keyword rules. The one
  deliberate implementation limit is Python regex compatibility: Rust `regex`
  supports common syntax/case-insensitive/Unicode/inline flags but not Python
  look-around/backreferences/conditionals; unsupported patterns compile-error
  and follow the legacy fallback chain rather than matching like Python. Typed
  `""` also cannot reproduce the legacy pandas `NaN` → `"nan"` agenda literal
  oddity (documented in `filter/eval.rs`).
- **Structured builder + advanced mode share one AST/evaluator:** structured
  rows and advanced text both render into the same `BooleanFilter`/`FilterPlan`
  and evaluator; builder output single-quotes each condition and appends the
  trailing legacy boolean marker for lone conditions so spec/type/status etc.
  do not fall into the simple path. Server accepts up to 8 structured rows
  (initial 3 rendered) matching the TS island, verified by focused test.
- **Source cells remain raw combined strings for filters/options:** `/filter_options`,
  filters and table selection/search operate on the raw workbook `Source` cell
  (e.g. `"Beta Systems, Firma Alpha"`), not split company lists; table
  selection is case-insensitive literal substring, consistent with legacy
  behavior and documented limitation.
- **UTC fixed-offset Markdown timestamps vs legacy local naive time:** pure
  table builder accepts an injected `DateTime<FixedOffset>`; production web/MCP
  callers pass current UTC fixed offset (`+00:00`) rather than legacy Python
  local wall-clock time, and format `Generated on: %Y-%m-%d %H:%M:%S` (no zone
  suffix) and filename `%Y%m%d_%H%M%S`. Goldens inject
  `2026-12-22T23:45:09+02:00` to pin offset rendering deterministically; this
  is a deliberate host-independent timestamp change.
- **Multipart upload uses a bounded hand-written parser:** no new dependency;
  the manual-upload web endpoint parses `multipart/form-data` with strict
  boundary/part/header/body limits and auth+CSRF, reusing the same workbook
  validation/cache path as the JSON/raw upload API.
- **8-row builder capacity:** server structured builder accepts `WEBUI_MAX_FILTER_ROWS=8`
  (initial render 3); TS add-row helpers use the same cap. `sa3_ui_structured_builder_accepts_eight_rows`
  verifies the eighth condition affects filtering.
- **Offline-only fixtures/tests:** all fixtures synthetic; M items above remain
  unrun. No real/private data or legacy workbook copies are committed; no
  network/shell/Python/soffice in CI. Nix full flake check passed offline here;
  staging deployment, live archive/network and browser checks are not
  substituted by automated tests.
