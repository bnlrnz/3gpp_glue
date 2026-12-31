# Hub parity coverage (Hub parity completion, pre-cutover)

This maps every Hub row in `PARITY.md` (`3gpp_hub → Hub (glue-web, role hub)`)
and the Hub-relevant SPEC §4.2–4.5, §7, §9.8, §10 and §11 requirements to
concrete automated tests, fixtures, Nix checks and recorded gate evidence.
HUB-01..HUB-10 complete the pre-cutover Hub capabilities after Phase 7; Phase 8
migration/cutover status is tracked in `docs/MIGRATION_NEXT_STEPS.md`. Parity
was accepted for the seven non-Mirko tools on 2026-12-29; Mirko parity,
production cutover and the remaining GitLab archival step remain pending.

Acceptance ids follow `PARITY.md`: **P** parsing/property tests, **G-*** golden
replays, **I-HUB**/**I-TASK**/**I-DIGEST**/**I-AUTH**/**I-EVENTS**/**I-ARTIFACT**/
**I-MANIFEST** integration tests, **B** benchmark and **M*** manual verification
on real state/network/browser/staging. All Hub fixtures are synthetic and
fictional (`fixtures/hub/README.md`); no legacy `3gpp_hub` state, real
credentials, real mailboxes, production hostnames or personal data are
committed. All Hub tests are offline (loopback loopback TCP/Unix fakes, fake
SMTP/HTTP servers, temporary state directories); no external network, sudo or
legacy-repository writes are used.

## Hub implementation commits

| Task | Scope | Task commit | Integration merge |
| --- | --- | --- | --- |
| HUB-01 | Hub config schema: `apps`, `watchlist`, `notify`, `jobs`, `actions` + validation | `0ed6f08` | `d3d4fe1` |
| CORE-PROC | Bounded fixed-argv process runner: timeout/process-group kill, signals/OOM reporting, bounded output | `5b2f910` | `cf4a732` |
| HUB-02 | Hub SMTP/digest/watchlist core (plain/STARTTLS/implicit TLS, env/file password, error summary, spec normalization) | `85a4fbb` | `8801f84` |
| HUB-03 | Hub jobs/actions engine over `TaskRunner` + role internal APIs (`job`/`command`/`http`, confirm/status/audit, locks) | `9072ef3` | `e55833a` |
| HUB-04 | Hub daily orchestrator, persisted state/migration v3, `glue daily` CLI, digest silence/failure rules | `a261ee3` | `371a576` |
| HUB-05 | Hub health/inventory/manifests backend, bounded peer/app probes, meeting-window evaluation, aggregate status manifest | `26cfc44` | `f0d9f63` |
| HUB-09 | SCAS/Specs document/catalog change events (`scas.new_document`, Specs archive diff with persisted baseline) | `b1e7807` | `e1b8f05` |
| HUB-06 | Hub activity/operations routes: filters, pagination, CSV/JSON exports, refresh, Run buttons, status polling, compatibility aliases | `b674dcb` | `26d2b40` |
| HUB-08 | NixOS Hub module config generation/assertions, secret refs, real `glue daily` timer, flake module-eval fixture | `4479c94` | `0f0ab38` |
| HUB-07 | Hub landing + health SSR pages (status strip, warnings, daily state, meeting banner, tools grid, inventory, auto-refresh island) | `016db53` | `ac0598c` |
| HUB-10 | Synthetic Hub example config/TLS fixture docs, parity coverage doc, validation test, verification gate evidence (docs/test only, no behavior change) | this task commit (`HUB-10: ...`) | see branch `task/HUB-10` |
| GAP-HUB-SPECS | Hub `type = "specs"` jobs: typed fetch/sync through `[hub.peers] specs`, optional documents/flag overrides, polling/errors, config+Nix validation, offline tests, parity docs | `14c3c2e` | merged `b102567` |
| HUB-GATE | Offline pre-cutover verification gate | verification only (this document) | — |

Related pre-existing Hub/role task commits used by rows below: P0-04 auth/shell
`7daeb31` (merge `fc55a74`), P0-05 aggregation/SSE `f182342` (merge `6711059`),
P0-08 Nix skeleton `bed7454` (merge `183b181`), S3-11 SCAS internal API + Hub
AIS page `f8d780e` (merge `e6a379f`), P4-19 Hub Analytics gallery `7f85218`
(merge `4618180`), S7-26 supervisor/Hub Nix wiring `7a8c20e` (merge `a525851`).

## Hub parity row coverage

| PARITY.md capability | Acceptance | Automated coverage / fixtures | Task commits | Notes / assumptions |
| --- | --- | --- | --- | --- |
| Landing page: service status strip, warnings, last daily state, meeting window banner, tools grid, inventory, recent changes | I-HUB, M | `crates/glue-web/tests/hub_pages.rs`: `home_page_renders_overview_daily_tools_inventory_and_recent_activity`, `home_page_empty_fixture_has_no_external_links_or_inline_assets`, `unsafe_app_urls_are_not_rendered_as_links`; unit `hub_pages.rs`: `home_view_selects_active_meeting_windows_in_config_order`, `home_view_daily_summary_reads_latest_report_and_handles_missing_state`, `tools_grid_filters_unsafe_urls_and_skips_duplicate_builtin_links`, `safe_href_accepts_http_https_and_root_relative_only`; supporting `hub_health.rs` snapshot tests; fixture `fixtures/hub/example-hub.toml` + `crates/glue-core/tests/hub_example_fixture.rs::example_hub_toml_validates_and_demonstrates_all_hub_sections` | HUB-05 `26cfc44`/`f0d9f63`, HUB-06 `b674dcb`/`26d2b40`, HUB-07 `016db53`/`ac0598c`, HUB-10 | SSR/HTTP behavior tested in-process with fake loopback peers/apps; real browser/visual walkthrough is **M not run**. Built-in Hub tool cards are always present; configured apps are added with safe href filtering and duplicate suppression. |
| Optional meeting windows from config (ISO dates/datetimes, inclusive end-day, local/offset semantics) | P, I-HUB | `crates/glue-core/tests/config.rs`: `meeting_windows_parse_with_inclusive_end_day_and_validate_dates`, `meeting_windows_active_boundaries_offsets_and_inclusive_end_day`; `crates/glue-web/src/hub_pages.rs::tests::home_view_selects_active_meeting_windows_in_config_order`; `fixtures/hub/example-hub.toml` (date range + offset-aware range) validated by `hub_example_fixture.rs` | HUB-01 `0ed6f08`/`d3d4fe1`, HUB-05 `26cfc44`/`f0d9f63`, HUB-07 `016db53`/`ac0598c`, HUB-10 | `is_active_at(now, local_offset)` tests inclusive date boundaries, `end_day_inclusive=false`, local datetime, mixed date/local, offset-aware instants. `is_active` (and therefore the runtime banner) falls back to UTC because chrono `clock` is unavailable offline; local/date windows are evaluated as UTC unless an explicit offset seam is used. Mixed offset/local bounds are rejected by validation. |
| Unified operations list, Run buttons, elapsed/status live polling | I-TASK, M | `crates/glue-web/tests/hub_actions.rs` (18 tests; see jobs/actions rows); `hub_activity.rs::operations_run_buttons_confirm_csrf_busy_and_status_polling`, `hub_activity.rs::filter_and_csv_helpers_are_bounded_and_parse_dates`; `hub_aggregation.rs::activity_and_overview_render_operations_and_escaped_events`; `glue-cli/tests/processes.rs::hub_auth_and_feed_and_dummy_operation_over_sockets`; `crates/glue-core/tests/ops.rs` (12 tests incl. `create_start_finish_persists_across_reopen`, `latest_for_filters_kind_resource_and_orders_newest`) | HUB-03 `9072ef3`/`e55833a`, HUB-06 `b674dcb`/`26d2b40`, HUB-07 `016db53`/`ac0598c` | Configured jobs/actions are listed with normalized status/elapsed and `/operations/status` legacy JSON; job actions wrapping a job are deduplicated by wrapped job resource. HTML carries `data-live-poll="/operations/status"` / `data-live-interval-ms="2000"` and TS poller unit tests cover no-overlap/hidden abort. Live multi-process polling is in-process/process tests, not a browser. |
| `command`/`scas`/`specs` jobs with timeout, signals/OOM reporting, status persistence | I-TASK, G-SCAS | `crates/glue-core/tests/process.rs`: `defaults_and_validation`, `success_combines_stdout_then_stderr`, `output_tail_is_bounded_and_keeps_latest_bytes`, `concurrent_large_output_does_not_deadlock_and_keeps_tail`, `nonzero_exit_reports_code_elapsed_timeout_and_output`, `signal_termination_reports_name_and_number`, `sigkill_and_exit_137_report_possible_oom`, `timeout_kills_child_and_grandchild_process_group`, `zero_and_tiny_timeouts_are_safe`, `spawn_error_is_typed_and_maps_to_glue_error`, `env_override_and_cwd_behavior`, `describe_timeout_truncates_seconds_and_appends_tail`; `glue-core/tests/ops.rs` operation persistence/reconcile/latest tests; `glue-core/tests/config.rs`: `hub_specs_jobs_parse_operations_documents_and_flag_overrides`, `hub_specs_job_validation_rejects_misconfigured_fields`, `hub_jobs_backward_compatible_without_specs_fields`; `glue-web/tests/hub_actions.rs`: `command_job_success_records_result_status_and_events`, `command_job_nonzero_exit_and_timeout_fail_with_bounded_errors`, `command_and_job_actions_status_helpers_and_unknown_names`, `scas_update_job_polls_operation_and_result_yields_new_documents`, `scas_ais_report_update_sends_refresh_flag`, `scas_failed_operation_surfaces_remote_error`, `scas_busy_conflict_returns_bounded_error`, `scas_job_without_peer_fails_with_configuration_hint`, `scas_job_timeout_uses_bounded_error_and_leaves_remote_running`, `specs_sync_job_sends_overrides_polls_operation_and_returns_result`, `specs_fetch_job_sends_documents_and_all_flag_overrides`, `specs_failed_operation_surfaces_remote_error`, `specs_interrupted_without_error_uses_status_fallback`, `specs_busy_conflict_returns_bounded_error`, `specs_http_errors_400_503_and_other_are_bounded_and_sanitized`, `specs_job_without_peer_fails_with_configuration_hint`, `specs_job_timeout_uses_bounded_error_and_leaves_remote_running`, `specs_malformed_responses_are_rejected_defensively`, `specs_job_action_and_direct_job_share_resource_lock`; `glue-web/tests/hub_daily.rs::specs_job_daily_runs_through_internal_api_and_reports_result`; `glue-cli/tests/daily_cli.rs` (5 tests) | CORE-PROC `5b2f910`/`cf4a732`, HUB-03 `9072ef3`/`e55833a`, HUB-04 `a261ee3`/`371a576`, GAP-HUB-SPECS | Fixed-argv only, no shell; process-group SIGKILL on timeout; bounded 8 KiB tail and lossy UTF-8; `SIGKILL`/exit 137 classified with possible-OOM note; operations/events persist in Hub control DB (migration v3). SCAS role pipeline evidence is in `docs/parity/SCAS.md`. Specs jobs call only the Specs internal Unix API (`POST /internal/v1/specs/{fetch,sync}` + bounded `GET /internal/v1/specs/operations/{id}` polling) and never write Specs archive/catalog files; timeout leaves the remote Specs operation uncanceled. |
| Hub Specs job triggers fetch/sync via internal API with no direct file writes | I-TASK | `crates/glue-web/tests/hub_actions.rs` Specs tests listed above (request paths/bodies, 202→poll result, failed/interrupted fallback, 409 busy, 400/503/other bounded snippets, missing `hub.peers.specs`, timeout, malformed responses, job-action shared resource lock); `crates/glue-web/tests/hub_daily.rs::specs_job_daily_runs_through_internal_api_and_reports_result`; `crates/glue-core/tests/config.rs` Specs jobs config/validation tests; `fixtures/hub/example-hub.toml` + `hub_example_fixture.rs`; `nix/module.nix` `jobs.{type,operation,documents,purge,preferPdf,force,dryRun}` generation/assertions and `flake.nix` `module-eval` checks | GAP-HUB-SPECS | Hub validates `type = "specs"` fields (operation `sync` default/`fetch`, non-empty documents for fetch, optional tri-state `purge`/`prefer_pdf`/`force`/`dry_run`, rejects command/SCAS-only/specs-only cross-contamination). Only configured non-null fields are sent; fetch documents use the JSON string-array shape accepted by Specs `DownloadRequest`. Specs releases/selection settings still come from the Specs role config; Hub only overrides per-run flags/documents. Live network fetches remain **M-network not run**. |
| SCAS update pipeline: download changed docs → rebuild DB → optional ETSI ingest → validate tables/integrity → backup/restore | G-SCAS, I-TASK | SCAS pipeline tests and phase-3 goldens recorded in `docs/parity/SCAS.md` (`glue-scas` `operations.rs`, `rebuild.rs`, `phase3_goldens.rs`, `scas_internal_api.rs::internal_operation_endpoints_validate_submit_persist_and_report_status`); Hub trigger path `hub_actions.rs::scas_update_job_polls_operation_and_result_yields_new_documents`, `hub_actions.rs::scas_ais_report_update_sends_refresh_flag`, `hub_daily.rs::scas_job_new_documents_mail_and_existing_rerun_is_silent`, `hub_daily.rs::scas_watchlist_filters_unwatched_new_document_but_mails_watched`; event emission `glue-scas/tests/operations.rs::runtime_update_emits_new_document_event_once_and_skips_existing_docs`, `runtime_zip_ingest_emits_new_document_events_for_archive_and_directory`, `runtime_failed_operations_emit_no_new_document_events`; fixtures `fixtures/scas/` | HUB-03 `9072ef3`/`e55833a`, HUB-04 `a261ee3`/`371a576`, HUB-09 `b1e7807`/`e1b8f05` | The Hub triggers SCAS only through the internal Unix API (`[hub.peers] scas`) and captures bounded results; it never reads/writes SCAS state. Real 3GPP FTP/ETSI downloads are **M-network not run**; synthetic fixtures/fake sources only. |
| Daily jobs + digest mail only on new versions/failures, unchanged silence | I-DIGEST | `crates/glue-web/tests/hub_daily.rs`: `migration_v3_upgrades_v2_database_and_preserves_existing_state`, `last_daily_report_and_cursor_report_missing_and_corrupt_state`, `daily_jobs_run_in_map_order_skip_manual_and_persist_report_and_operations`, `failed_job_notifies_even_with_restrictive_kinds_watchlist`, `busy_job_is_not_failed_and_does_not_mail`, `unchanged_silence_watchlist_filter_and_matching_event_mail`, `scas_job_new_documents_mail_and_existing_rerun_is_silent`, `scas_watchlist_filters_unwatched_new_document_but_mails_watched`, `generated_report_events_notify_with_changes_and_noisy_events_stay_silent`, `watchlist_kinds_filters_report_events_and_matches_catalog_update`, `disabled_mail_returns_ok_false_without_error_and_advances_cursor`, `mail_error_keeps_previous_cursor_and_next_run_retries_same_event`, `pull_errors_are_recorded_but_do_not_fail_the_daily_run`, `daily_job_result_serialization_defaults_and_report_ok_helper`; `glue-cli/tests/daily_cli.rs`: `daily_runs_command_job_prints_status_and_exits_zero`, `daily_failed_job_exits_nonzero_with_error_summary`, `daily_json_output_parses_and_accepts_global_config_before_subcommand`, `daily_rejects_wrong_role_and_bad_arguments`, `daily_disabled_notify_does_not_attempt_smtp_and_advances_cursor`; formatting/matching in `hub_notify.rs` tests (`digest_formatting_and_error_summary_match_legacy`, `digest_subject_matches_legacy_ordering_and_watchlist`, `format_events_matches_legacy_rendering`, `normalize_spec_matches_legacy_cases_and_paths`, `event_subject_from_payload_uses_legacy_priority`) | HUB-02 `85a4fbb`/`8801f84`, HUB-04 `a261ee3`/`371a576`, HUB-09 `b1e7807`/`e1b8f05` | Jobs run in deterministic lexicographic config-map order, skipping manual jobs. Digest relevance has an explicit allowlist of non-`operation.*` error events, new-document kinds (`scas.new_document`, `spec.new_pdf`), SCAS/Specs change kinds, report kinds (`scas.ais_report.succeeded`, `scas.report.succeeded`, `stats.run.completed`) plus synthetic `scas.new_document` for succeeded SCAS results and `job.failed` for failed daily jobs; noisy success events stay silent. Daily report + cursor are in `hub_meta` keys `daily_report`/`daily_event_cursor`; legacy `daily.json` is not written. Cursor advances only after a successful send, disabled/no-recipient send (`Ok(false)`), or no-mail day; mail errors keep the cursor for retry. Report and cursor persist atomically in one transaction. |
| SMTP TLS/starttls/SSL, sender/recipients, password env/file, watchlist filtering; failures always notify | I-DIGEST, M | `crates/glue-web/tests/hub_notify.rs` (30 tests): `password_resolution_env_file_and_errors`, `from_config_reads_password_file_and_missing_file_is_typed`, `missing_password_fails_closed_before_connect_and_empty_username_skips_auth`, `plain_smtp_delivery_formats_headers_crlf_and_dot_stuffing`, `empty_subject_prefix_uses_subject_without_leading_space`, `send_digest_returns_false_without_connecting_when_disabled_or_empty`, `send_digest_uses_default_and_custom_subjects`, `auth_plain_succeeds_on_advertising_plain_server`, `auth_failures_are_typed_and_never_echo_password`, `auth_login_fallback_succeeds`, `username_with_no_auth_capability_is_typed_error`, `starttls_delivery_upgrades_and_sends_over_tls`, `implicit_tls_delivery_connects_with_tls`, `starttls_wrong_trust_root_fails_typed_without_plaintext_fallback`, `implicit_tls_wrong_trust_root_fails_typed_without_fallback`, `implicit_tls_against_plaintext_server_fails_typed`, `negative_replies_are_typed_status_errors`, `long_control_character_replies_are_sanitized_and_bounded`, `status_replies_redact_configured_password`, `greeting_timeout_is_bounded_and_typed`, `connection_refused_is_typed_and_bounded`, `header_injection_and_invalid_config_are_rejected_before_connect`, `normalize_spec_matches_legacy_cases_and_paths`, `event_subject_from_payload_uses_legacy_priority`, `watchlist_matching_matches_legacy_semantics`, `digest_formatting_and_error_summary_match_legacy`, `digest_error_summary_truncates_at_300_chars`, `digest_result_serialization_skips_none_and_defaults_collections`, `digest_subject_matches_legacy_ordering_and_watchlist`, `format_events_matches_legacy_rendering`; TLS fixtures `fixtures/hub/tls/{ca.cert.der,server.cert.der,server.key.der}` + `fixtures/hub/tls/README.md`; config validation `glue-core/tests/config.rs::hub_notify_rejects_invalid_settings`; example fixture `fixtures/hub/example-hub.toml` (disabled, both runtime refs) | HUB-01 `0ed6f08`/`d3d4fe1`, HUB-02 `85a4fbb`/`8801f84`, HUB-04 `a261ee3`/`371a576`, HUB-10 | Chronological SMTP client over rustls + webpki roots with a custom extra-root DER test seam. Password resolves from `password_env` (default `HUB_SMTP_PASSWORD`) or `password_file`; there is no `HUB_SMTP_USERNAME` env fallback (username is explicit config). Plain mode only authenticates when server advertises AUTH; missing password with username fails closed before connecting; `starttls=true` and `ssl=true` are rejected together; secrets are redacted from errors/logs. Failures always notify, bypassing restrictive `watchlist.kinds`. Live SMTP/mailbox delivery is **M not run**. |
| Allow-listed actions (`job`, fixed `command`, `http`), confirm, tracked status/audit events | I-TASK | `crates/glue-web/tests/hub_actions.rs`: `command_job_success_records_result_status_and_events`, `command_job_nonzero_exit_and_timeout_fail_with_bounded_errors`, `command_and_job_actions_status_helpers_and_unknown_names`, `confirm_action_rejects_without_creating_operation_or_lock`, `job_action_and_direct_job_share_resource_lock_and_report_busy`, `trigger_labels_are_sanitized_and_truncated`, `http_action_sends_json_and_reports_status_and_body`, `http_action_status_errors_are_bounded_and_do_not_leak_request_secrets`, `http_action_connection_failure_is_bounded`, `http_action_rejects_forbidden_and_injected_headers_without_connecting`, `http_action_response_body_is_bounded_to_tail`, plus SCAS tests listed above and unit `hub_actions.rs::tests::sanitize_trigger_strips_control_and_bounds_bytes`; config validation `glue-core/tests/config.rs`: `hub_actions_reject_invalid_definitions`, `hub_jobs_reject_invalid_definitions`, `hub_extended_sections_parse_full_config`, `hub_extended_sections_default_when_empty`, `hub_extended_sections_reject_unknown_fields`; example config `fixtures/hub/example-hub.toml` validates all three action types | HUB-01 `0ed6f08`/`d3d4fe1`, CORE-PROC `5b2f910`/`cf4a732`, HUB-03 `9072ef3`/`e55833a`, HUB-10 | Every run creates `hub.job`/`hub.action` operation + audit events via `TaskRunner`; job actions use the wrapped job's `hub.job:<name>` resource/lock and share its latest status; standalone actions use `hub.action:<name>`. Confirm is checked before lock/operation. Command actions are fixed argv; HTTP actions validate absolute URL, method, headers (reject forbidden/injected) and JSON/body exclusivity, cap response reads at 64 KiB and bound error lines without echoing secrets. Busy conflicts create no operation and are reported as busy. |
| Operator token/session, CSRF on mutations, constant-time token compare, secure-cookie option, login/logout | I-AUTH | `crates/glue-web/tests/integration.rs`: `public_and_internal_manifests_and_separation`, `hub_public_routes_and_shell`, `login_logout_flow_rotates_session_and_enforces_csrf`, `login_sanitizes_next_and_accepts_header_csrf`, `secure_cookie_flag_toggles_secure_attribute`, `operator_helpers_protect_page_api_and_mutation_routes`, `build_role_app_fails_closed_on_missing_or_empty_operator_secret`, `shell_renders_operator_access_off_without_auth`; `hub_activity.rs::refresh_requires_operator_and_csrf_and_pulls_new_events`; `hub_actions.rs::confirm_action_rejects_without_creating_operation_or_lock`; `hub_activity.rs::operations_run_buttons_confirm_csrf_busy_and_status_polling`; `glue-web/src/auth.rs` unit tests `constant_time_eq_handles_equal_unequal_and_length_differences`, `safe_next_path_rejects_external_protocol_relative_and_control_chars`; `crates/glue-core/tests/config.rs::secrets_resolve_from_env_and_file_without_leaking_in_debug_or_display` | P0-04 `7daeb31`/`fc55a74`, HUB-01 `0ed6f08`/`d3d4fe1`, HUB-06 `b674dcb`/`26d2b40` | Single operator credential resolved from env/file reference only; session cookie HttpOnly + configurable `Secure` (default true), CSRF token enforced on refresh/Run/mutations, login/logout rotate session, safe `next` sanitization. Missing/empty operator secret fails closed at app build; constant-time comparison used for operator/CSRF checks. |
| Health page: service HTTP checks, status manifests, job freshness, inventory counts, auto-refresh | I-HUB, M | `crates/glue-web/tests/hub_health.rs`: `manifest_summary_parsing_is_tolerant_and_bounded`, `snapshot_probes_peers_and_builds_inventory`, `inventory_falls_back_to_peer_source_key_when_manifest_role_and_name_are_custom`, `snapshot_probes_apps_and_skips_relative_unconfigured_and_duplicate_rows`, `hub_jobs_report_freshness_stale_manual_and_failures`, `hub_status_manifest_reports_config_and_db_counts`, `hub_health_data_and_status_routes_use_live_read_models`; `crates/glue-web/tests/hub_pages.rs`: `health_page_renders_services_manifests_jobs_inventory_and_auto_refresh`, `health_page_empty_fixture_shows_empty_states_and_auto_refresh`; unit `hub_pages.rs`: `health_job_row_and_service_row_map_status_and_manifest_fields`, `health_view_counts_services_jobs_and_reports_daily_failure_warning`, `helpers_format_timestamps_ages_and_dedupe_warnings`; example config `fixtures/hub/example-hub.toml` | HUB-05 `26cfc44`/`f0d9f63`, HUB-07 `016db53`/`ac0598c`, HUB-10 | Peer probes read `/internal/v1/status` over configured Unix sockets; app probes only run for absolute `http(s)` health/status URLs (relative ones are display-only/unprobed). Every probe is bounded to 2 s and 256 KiB manifests / 256 B health bodies; errors become single-line warnings. Services deduplicate peers first, then apps by case-insensitive name; daily job freshness uses a 36-hour stale threshold from Hub operation rows. Health page uses meta-refresh/head refresh marker plus safe CSP and escaping. Real browser auto-refresh is **M not run**. |
| Activity/change feed: kind/source/severity/search/date filters, pagination, CSV/JSON export, operator refresh | I-EVENTS | `crates/glue-web/tests/hub_activity.rs`: `filter_and_csv_helpers_are_bounded_and_parse_dates`, `activity_page_filters_escapes_and_shows_notices`, `activity_date_filters_and_pagination_preserve_filters`, `exports_compatibility_aliases_and_events_api_filters`, `refresh_requires_operator_and_csrf_and_pulls_new_events`, `operations_run_buttons_confirm_csrf_busy_and_status_polling`; `hub_aggregation.rs::hub_dummy_events_aggregate_filters_and_survive_restart`, `peer_aggregation_cursor_batching_error_and_restart`, `public_sse_stream_and_accept_negotiation`; `glue-cli/tests/processes.rs::hub_auth_and_feed_and_dummy_operation_over_sockets`, `hub_pulls_peer_events_across_processes_and_survives_restart`; `glue-core/tests/events.rs` / `ops.rs`; HUB-09 event tests listed below | HUB-06 `b674dcb`/`26d2b40`, HUB-09 `b1e7807`/`e1b8f05` | Filters are tolerant/bounded (HTML limit 100 default/max 500; `/changes/data` max 1000; date-only bounds UTC; search chars capped). CSV is RFC 4180 with CRLF and fixed 9 columns (`id,created_at,kind,source,severity,subject,title,detail,url`); JSON export and `/changes/data` expose the projection including raw `payload` JSON. Exports return up to 5000 matching rows and ignore page offset/limit. Event links render only safe `http(s)` or single-slash root-relative URLs. `/api/v1/events` keeps existing JSON fields and adds additive `from`/`to`/`offset` filters. Refresh requires operator auth + CSRF. |
| `/actions`, `/changes` compatibility links | I-AUTH | `hub_activity.rs::exports_compatibility_aliases_and_events_api_filters`, `hub_activity.rs::operations_run_buttons_confirm_csrf_busy_and_status_polling`; `hub_aggregation.rs::activity_and_overview_render_operations_and_escaped_events`; routes in `crates/glue-web/src/routes.rs` (`/actions` and `/changes` 303 → `/activity`, export/data/refresh aliases, `/actions/jobs/{name}/run`) | HUB-06 `b674dcb`/`26d2b40` | Compatibility pages redirect (303) to `/activity`; `/changes/export.csv`, `/changes/export.json`, `/changes/data`, `/changes/refresh`, `/actions/{name}/run` mirror the activity handlers. Legacy `/operations/status` JSON shape is kept. |
| Analytics gallery: recipes, cached parameterised runs, manifests, artifact kinds, sidecars, zip download of visible artifacts, run cap/import of existing outputs, status polling, live run | G-STATS, I-ARTIFACT | `crates/glue-web/tests/analytics.rs`: `analytics_unavailable_without_stats_peer_and_status_keeps_hub_operations`, `analytics_gallery_renders_stats_status_recipes_runs_and_selected_manifest`, `analytics_manifest_and_artifact_proxy_stream_stats_bytes_safely`, `analytics_bundles_proxy_visible_artifacts_only`, `analytics_run_import_prune_auth_csrf_status_and_audit`; Stats internal API `crates/glue-web/tests/stats_api.rs` (6 tests) and Stats tests/goldens in `docs/parity/STATS.md` (`fixtures/stats/phase4/*.golden.json`) | P4-19 `7f85218`/`4618180` (Hub view), P4-16a..20b in `docs/parity/STATS.md` | Hub talks to Stats only through `[hub.peers] stats` internal Unix socket; bundles/artifacts stream safely with path containment; Stats unavailable degrades on page while Hub operations keep working. Run/import/prune use Hub auth+CSRF+audit. No direct Stats file reads. Live browser status polling remains **M not run**. |
| AIS report page: refinement table, links to SCAS test/compare, verdict filter/sort, CSV, rendered Markdown with TOC, Markdown download, Run button | G-SCAS, I-ARTIFACT | `crates/glue-web/tests/ais_report.rs`: `hub_ais_report_page_renders_meta_refinements_markdown_and_links`, `hub_ais_report_path_prefix_builds_local_links`, `hub_ais_report_keep_as_is_plain_doc_ids_and_missing_markdown`, `hub_ais_report_markdown_toc_slugs_and_chapter2_links`, `hub_ais_report_filter_sort_links_and_empty_states`, `hub_ais_report_unavailable_for_missing_unreachable_or_invalid_peer`, `hub_ais_report_downloads_proxy_scas_and_ignore_local_decoy_files`, `hub_ais_report_run_button_auth_csrf_proxy_and_audit_events`, `hub_ais_report_run_peer_errors_and_missing_peer`; SCAS internal API `scas_internal_api.rs`: `internal_report_endpoints_serve_json_markdown_and_csv`, `internal_report_endpoints_404_on_missing_or_invalid_files`, `internal_scas_routes_are_not_mounted_publicly`, `internal_operation_endpoints_validate_submit_persist_and_report_status`; SCAS goldens in `docs/parity/SCAS.md` | S3-11 `f8d780e`/`e6a379f`, HUB-03 `9072ef3`/`e55833a`, HUB-09 `b1e7807`/`e1b8f05` | Hub fetches report JSON/Markdown/CSV and streams downloads only via SCAS internal Unix socket (local decoy files ignored); `scas_public_url` is optional (plain doc IDs when unset, links when set, path prefixes supported); Run for AIS report update uses Hub actions/auth/CSRF/proxy/audit; offline synthetic report fixtures only. |
| Route/accessibility basics: local 24h time, skip link, `aria-current`, scoped table headers | I-AUTH, M | `crates/glue-web/tests/integration.rs::hub_public_routes_and_shell` (skip link, `aria-current="page"`, embedded static assets, no external assets); `crates/glue-web/tests/hub_pages.rs` (`home_page_empty_fixture_has_no_external_links_or_inline_assets`, `health_page_empty_fixture_shows_empty_states_and_auto_refresh` CSP/no inline assets); `hub_pages.rs` unit `helpers_format_timestamps_ages_and_dedupe_warnings` (24-hour `YYYY-MM-DD HH:MM` output); template `scope="col"` headers throughout Hub templates; `web` TS tests `formatLocalTimestamp` / `formatRelativeAge` (43 TS tests) | P0-04 `7daeb31`/`fc55a74`, P0-06 `ff459a2`/`fc8b257`, HUB-07 `016db53`/`ac0598c` | Deterministic 24-hour timestamps, skip link, `aria-current`, scoped table headers, labels, escaping and no external CDN verified via SSR/unit tests. Real browser accessibility/keyboard workflow is **M not run**. |
| Status manifest (`/healthz`, `/api/status`) with version/health/counts/capabilities/links | I-MANIFEST | `crates/glue-web/tests/hub_health.rs`: `hub_status_manifest_reports_config_and_db_counts`, `hub_health_data_and_status_routes_use_live_read_models`; `crates/glue-web/tests/integration.rs`: `public_and_internal_manifests_and_separation`; `crates/glue-cli/tests/processes.rs`: `all_roles_start_and_report_health_and_manifests`, `hub_auth_and_feed_and_dummy_operation_over_sockets`; `hub_aggregation.rs::internal_routes_separation_and_events_on_non_hub_role` | HUB-05 `26cfc44`/`f0d9f63`, HUB-07 `016db53`/`ac0598c` | Manifest name `Glue Hub`, role `hub`, crate version, runtime health, config counts (`jobs`, `actions`, `daily_jobs`, `peers`) plus DB counts (`operations`, `events`, `daily_failed`, `daily_notified`), last daily `ran_at` as `updated_at` when available, capabilities (`overview`, `activity`, `health`, `daily_digest`, `actions`, `events`, `analytics`, `ais_report`, `meetings_admin`, `mail_admin`), links `/`, `/healthz`, `/api/status`. Missing/failed DB reads degrade counts to 0; no runtime reports unhealthy. |
| NixOS module/package, state dir, daily timer, config generation, secrets outside store | M-nix, B | `nix/module.nix` `services.glue.hub` options for `meetingWindows`, `peers`, `scasPublicUrl`, `mirkoPublicUrl`, `apps` (name/url/description/category/icon/healthUrl/statusUrl → `hub.apps` snake_case `health_url`/`status_url`), `watchlist` (`specs`/`scas`/`kinds`), `notify` (`enabled`/`host`/`port`/`starttls`/`ssl`/`username`/`passwordFile`→`password_file`/`passwordEnv`→`password_env`/`sender`/`recipients`/`subjectPrefix`→`subject_prefix`; secret refs only, no literal secret option), `jobs` (`description`/`type`/`schedule`/`command`/`cwd`/`env`/`timeout`/`operation`/`runEtsi`→`run_etsi`/`latestOnly`→`latest_only`/`refreshVerzeichnisse`→`refresh_verzeichnisse`), `actions` (`label`/`description`/`type`/`confirm`/`timeout`/`job`/`command`/`cwd`/`env`/`url`/`method`/`body`/`json`/`headers`), `daily` (`enable`/`interval`/`randomizedDelaySec`); generated `glue-hub-daily` oneshot/timer runs real `glue -c /etc/glue/hub.toml daily`; assertions mirror Rust config rules; `flake.nix` `module-eval` fixture validates generated TOML/sections/snake_case/secret refs/timer/hardening/no obsolete placeholder warning/invalid-Hub assertions | HUB-08 `4479c94`/`0f0ab38`, S7-26 `7a8c20e`/`a525851`, P0-08 `bed7454`/`183b181` | Offline `nix flake check --offline --no-build`, `nix build .#checks.x86_64-linux.module-eval --offline --no-link` and `nix fmt -- --check nix/module.nix flake.nix` passed (gate below). No NixOS staging deployment, systemd timer execution or Caddy/TLS vhost run (**M-nix not run**). Hub process RSS/startup/read latency on synthetic migrated-data-sized state is measured by `crates/glue-cli/tests/hub_bench.rs` (HUB-BENCH; values below). |
| Old direct Hub writes into Spec Butler/SCAS/stats/data paths | Architecture check | `hub_health.rs::snapshot_probes_peers_and_builds_inventory`, `hub_health.rs::snapshot_probes_apps_and_skips_relative_unconfigured_and_duplicate_rows`; `hub_aggregation.rs::hub_config_peers_parse_and_validate`, `internal_routes_separation_and_events_on_non_hub_role`; `hub_daily.rs::daily_jobs_run_in_map_order_skip_manual_and_persist_report_and_operations` / SCAS peer tests; `analytics.rs::analytics_manifest_and_artifact_proxy_stream_stats_bytes_safely`; `ais_report.rs::hub_ais_report_downloads_proxy_scas_and_ignore_local_decoy_files`; `glue-web/tests/scas_internal_api.rs::internal_scas_routes_are_not_mounted_publicly`; `glue-core/tests/config.rs` role-section validation; `fixtures/hub/example-hub.toml` uses only `[hub.peers]` sockets; `nix/module.nix` state directories per role | HUB-03 `9072ef3`/`e55833a`, HUB-04 `a261ee3`/`371a576`, HUB-05 `26cfc44`/`f0d9f63`, HUB-06 `b674dcb`/`26d2b40`, HUB-08 `4479c94`/`0f0ab38`, P4-19 `7f85218`/`4618180`, S3-11 `f8d780e`/`e6a379f` | Hub owns only its own state dir/control DB and reaches domain operations/inventory/events/artifacts exclusively through configured internal Unix sockets. No Hub route reads/writes Specs/SCAS/Stats/SA3 filesystem paths; role configs reject foreign sections. Verified by code structure, proxy tests that ignore decoy local files and config/Nix validation. |

## Hub fixtures, goldens and benchmark evidence

- **Synthetic example config** — `fixtures/hub/example-hub.toml` (new in HUB-10)
  plus `fixtures/hub/README.md`. Demonstrates `role = "hub"`,
  absolute `state_dir`/listeners, file-referenced operator credential, meeting
  windows (date-range inclusive and offset-aware), peers, fictional apps
  (absolute and relative URLs, icons, optional health/status URLs), watchlist
  filters, disabled SMTP notify with STARTTLS and both runtime password
  references (`password_file`, `password_env`) and no literal secret,
  command/SCAS daily/manual jobs, and `job`/fixed-`command`/`http` actions with
  JSON body and headers. `crates/glue-core/tests/hub_example_fixture.rs::example_hub_toml_validates_and_demonstrates_all_hub_sections`
  loads it with `include_str!`, validates through `Config::from_toml_str`, pins
  counts/types/fields, and asserts no literal password field exists. Secret
  files and sockets referenced by the example are never opened.
- **Synthetic TLS fixtures** — `fixtures/hub/tls/` (HUB-02): synthetic localhost
  CA/leaf DER certificates used only with the test `with_extra_root_der` seam
  in `hub_notify.rs`; provenance/regeneration commands in
  `fixtures/hub/tls/README.md`. CA/leaf key material needed to sign was deleted
  after conversion.
- **Goldens** — Hub parity rows rely on existing role/domain goldens rather
  than a separate Hub golden snapshot: SCAS phase-3 goldens
  (`fixtures/scas/phase3/`, `docs/parity/SCAS.md`), Stats phase-4 goldens
  (`fixtures/stats/phase4/`, `docs/parity/STATS.md`), and Specs/SCAS event tests
  (`glue-specs/tests/events.rs`, `glue-scas/tests/operations.rs`). Hub behavior
  itself (config validation, SMTP/digest, jobs/actions, health, activity
  exports, pages, manifests) is pinned by deterministic offline integration
  tests listed above; no HTTP golden HTML files are committed.
- **Benchmark** — SPEC §10 sets measured Hub goals of ≤ 50 MiB idle RSS,
  startup-to-first-response ≤ 200 ms and typical SSR/API read p95 ≤ 50 ms
  (alerts/goals, not brittle release blockers). HUB-10 added no dedicated Hub
  benchmark; the HUB-BENCH follow-up now adds
  `crates/glue-cli/tests/hub_bench.rs::hub_process_benchmark_offline`, which
  spawns the real `glue serve --role hub` binary on a synthetic
  migrated-data-sized state directory and records startup, idle/peak RSS and
  representative SSR/API read latency. Exact commands, dataset counts and
  measured values are in [Hub process benchmark (HUB-BENCH)](#hub-process-benchmark-hub-bench)
  below. Existing offline process tests still cover auth/feed/dummy operations
  and peer pulls across processes
  (`crates/glue-cli/tests/processes.rs::all_roles_start_and_report_health_and_manifests`,
  `hub_auth_and_feed_and_dummy_operation_over_sockets`,
  `hub_pulls_peer_events_across_processes_and_survives_restart`).

## Hub process benchmark (HUB-BENCH)

- **Test**: `crates/glue-cli/tests/hub_bench.rs::hub_process_benchmark_offline`
  spawns the real `glue serve --role hub -c <temp config>` binary through the
  shared `RoleFixture`/`RoleProcess` harness with a temporary state directory,
  public and internal Unix sockets and a temporary operator token file. No
  network, TCP listener, real migrated state, private data or new dependency
  is used. The child is terminated with SIGTERM, reaped, asserted to remove
  both sockets, and the temp directory is dropped; the process is killed on
  failure/drop so no Hub process or state is left behind.
- **Synthetic migrated-data-sized dataset**: 3,000 aggregated events across 12
  deterministic kinds (operation queued/started/succeeded/failed/interrupted,
  job.failed, scas.new_document, spec.new_pdf, stats.run.completed,
  daily.run.completed, digest.sent, hub.action.completed) with info/warning/
  error severities, realistic title/subject/detail/url/key payloads and one
  active local `hub` source; 240 terminal operations (210 succeeded, 30 failed)
  across 5 kinds (`dummy`, `hub.action`, `hub.job`, `scas.update`,
  `specs.sync`) and 32 resources. Rows are seeded through public APIs
  (`HubRuntime::open`, `EventLog::append_in` inside one transaction,
  `insert_operation`/`start_operation`/`finish_operation`, then
  `HubRuntime::pull_all` populates `hub_events`) before the server starts; no
  raw SQL is used. Payloads/params embed the fixed timestamp
  `2026-10-16T12:00:00Z`; row `created_at`/`ingested_at` values are assigned
  by the public APIs at seed time and are not compared as goldens. No peers or
  apps are configured, so health/landing probes do no external I/O.
- **Methodology**: startup-to-first-response is wall time from spawning the
  binary to the first HTTP 200 `/healthz` response on the public Unix socket
  (1 ms readiness poll, includes process startup and readiness). After a
  150 ms settle with no measured traffic, idle RSS and `VmHWM` are read from
  `/proc/<pid>/status`. Each endpoint gets 3 warm-up requests; latency is then
  measured for 60 sequential requests per endpoint over the public Unix socket
  (240 measured reads total), timing connect+request+full body read. Every
  measured response asserts HTTP 200 and an expected body marker, and a
  correctness pass asserts `/api/status` counts (events 3000, operations 240),
  `/` and `/health` SSR markers, `/activity` newest event and
  100-of-3000 page summary, filtered `/activity?kind=scas.new_document`
  rendering, and `/api/v1/events` filtered count. SPEC §10 targets are printed
  as informational booleans; only generous runaway guards fail the test
  (startup ≤ 10 s, idle/post RSS < 300 MiB, endpoint/aggregate read p95 ≤ 1 s
  plus the harness 5 s HTTP timeout).
- **Commands** (from `/tmp/opencode/wt-hub-bench`, `source
  /tmp/opencode/rust-env.sh`):

  ```sh
  cargo test --locked -p glue-cli --test hub_bench -- --nocapture
  cargo test --release --locked -p glue-cli --test hub_bench -- --nocapture
  ```

- **Environment (2026-12-23)**: Linux 7.3.8 x86_64, 12 logical CPUs,
  `rustc 1.99.1` (58cf8f9c3 2026-10-13), `cargo 1.99.0`, release and debug
  test profiles on the same machine. Test harness wall time was ~1.7 s
  release and ~2.1 s debug (including seeding, process startup, settle,
  warm-ups, 240 measured reads and shutdown).

- **Measured release values** (exact `hub_bench` output lines):

  ```text
  hub_bench dataset=synthetic_migrated_hub build_profile=release events=3000 operations=240 operations_succeeded=210 operations_failed=30 operation_kinds=5 event_kinds=12 active_sources=1 fixed_timestamp=2026-10-16T12:00:00Z
  hub_bench startup_to_first_response_ms=4.74 endpoint=/healthz target_ms=200 target_met=true runaway_guard_ms=10000 runaway_guard_met=true
  hub_bench idle_rss_mib=13.04 idle_peak_rss_mib=13.04 target_mib=50 target_met=true runaway_guard_mib=300 runaway_guard_met=true
  hub_bench endpoint=landing path=/ requests=60 warmup=3 min_ms=0.62 p50_ms=0.73 p95_ms=1.46 max_ms=1.78 target_p95_ms=50 target_met=true
  hub_bench endpoint=health path=/health requests=60 warmup=3 min_ms=0.08 p50_ms=0.09 p95_ms=0.11 max_ms=0.12 target_p95_ms=50 target_met=true
  hub_bench endpoint=status path=/api/status requests=60 warmup=3 min_ms=0.61 p50_ms=0.62 p95_ms=0.69 max_ms=0.78 target_p95_ms=50 target_met=true
  hub_bench endpoint=activity path=/activity requests=60 warmup=3 min_ms=11.61 p50_ms=12.52 p95_ms=16.12 max_ms=16.43 target_p95_ms=50 target_met=true
  hub_bench aggregate requests=240 min_ms=0.08 p50_ms=0.64 p95_ms=14.84 max_ms=16.43 target_p95_ms=50 target_met=true runaway_guard_ms=1000 runaway_guard_met=true
  hub_bench post_bench_rss_mib=18.28 post_bench_peak_rss_mib=18.28
  hub_bench result=passed shutdown=clean endpoints=4 measured_requests=240 target_booleans=informational
  test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.66s
  ```

  Against SPEC §10 goals on this run: startup 4.74 ms ≤ 200 ms (**met**);
  idle RSS 13.04 MiB ≤ 50 MiB (**met**); aggregate SSR/API read p95 14.84 ms
  ≤ 50 ms (**met**), with every endpoint p95 ≤ 50 ms (landing 1.46 ms,
  health 0.11 ms, status 0.69 ms, activity 16.12 ms). `/activity` dominates
  because each request performs the local pull/cursor write and renders 100
  events in the feed.

- **Debug sanity run** (`cargo test --locked -p glue-cli --test hub_bench --
  --nocapture`, same day/environment, two consecutive runs passed): second run
  printed `startup_to_first_response_ms=8.21`, `idle_rss_mib=31.50`
  (`idle_peak_rss_mib=31.50`), endpoint p95s landing 1.95 ms, health 0.42 ms,
  status 1.14 ms, activity 17.72 ms, aggregate p95 16.92 ms, post-bench RSS
  41.51 MiB, all SPEC targets still marked `target_met=true`. Unoptimized
  debug binaries allocate/execute more slowly, so record release numbers for
  parity comparisons.

- **Caveats**: measured on one local machine with `/proc` RSS and a Unix
  socket public listener (no TLS/Caddy/TCP, no configured peers/apps,
  synthetic state only, warm OS page cache, one process run for startup/RSS).
  These are measured goals/informational booleans, not hard CI gates, and do
  not measure production-sized state, real migrated legacy Hub data, live
  network/mail, concurrent load, heavy-operation peak RSS, or the other
  roles' benchmarks. Re-run on target hardware/state before cutover as a
  measured baseline, and investigate regressions with justification rather
  than turning the reported target booleans into tight timing assertions.

## Behavior, assumptions, deviations and limitations

- **SMTP/tls client**: synchronous chronological SMTP client (connect/timeout
  bounded, per-stage replies bounded/sanitized, CRLF + dot-stuffing, header
  injection rejection). TLS uses `rustls` + webpki roots; plain, STARTTLS and
  implicit TLS are mutually exclusive modes. A test/private-CA seam
  (`with_extra_root_der`) injects extra roots only in tests; no system trust
  store or live mail server is contacted in tests.
- **SMTP credentials**: password resolves from `password_env` (default
  `HUB_SMTP_PASSWORD`) or `password_file` (trimmed CR/LF). There is **no
  `HUB_SMTP_USERNAME` environment fallback**; username must be configured.
  Missing password with a username (or AUTH required) fails closed before
  connecting. Plain mode sends AUTH only when the server advertises a supported
  mechanism (PLAIN then LOGIN), and a username with no advertised AUTH is a
  typed error. Secrets are never stored in Hub state/events/logs/API responses
  and are redacted from SMTP reply errors.
- **Jobs/actions locking and status**: direct jobs use `hub.job:<name>`;
  standalone command/http actions use `hub.action:<name>`; a `job` action
  shares the wrapped job's `hub.job:<name>` resource/lock and latest-status
  slot, so wrapping and direct runs are mutually exclusive and wrappers of the
  same job share status. Confirmation is enforced before any operation/lock is
  created.
- **SCAS operations**: Hub SCAS jobs submit via the SCAS internal Unix API and
  poll bounded status; on Hub job timeout the remote SCAS operation is **not
  canceled** (the Hub operation fails with a bounded error while the remote
  operation may still be running). SCAS busy/409 is reported as busy; a failed
  job records a bounded error summary; successful update results are parsed
  for newly ingested document ids into synthetic `scas.new_document` digest
  events.
- **Specs operations (GAP-HUB-SPECS)**: `type = "specs"` jobs (and `job`
  actions wrapping them) call `[hub.peers] specs` only, posting
  `/internal/v1/specs/sync` (default operation) or `/internal/v1/specs/fetch`
  with `documents` (required non-empty for fetch, optional for sync) and only
  explicitly configured tri-state flag overrides (`purge`, `prefer_pdf`,
  `force`, `dry_run`). The Hub polls `GET /internal/v1/specs/operations/{id}`
  within the job timeout and returns the bounded operation result or a
  sanitized/bounded error; 409 is reported as busy, 400/503/other statuses
  include a bounded snippet, malformed/missing fields are rejected, and a
  missing socket names `hub.peers.specs`. Timeouts never cancel the remote
  Specs operation. The Hub never reads or writes Specs archive/catalog files;
  release sets, transport configuration and role defaults remain in the Specs
  role config. Live 3GPP network fetches were **not run** offline.
- **Specs config/Nix parity**: Nix options `services.glue.hub.jobs.<name>`
  expose `type = "specs"`, `operation` (`sync`/`fetch`, null/omitted means
  type default), `documents`, and `purge`/`preferPdf`/`force`/`dryRun` mapped
  to snake_case TOML keys. Module assertions mirror Rust validation (specs
  jobs have no command/SCAS-only fields; command/scas jobs have no specs-only
  fields; fetch requires non-empty documents; documents match
  `[A-Za-z0-9.-]+`).
- **Daily semantics**: daily jobs run in config-map lexicographic order and
  manual jobs are skipped. Busy jobs are reported as `"busy"` and are **not**
  counted as failed and do **not** send mail. Failures always notify via
  `job.failed` and an error summary even when a restrictive `watchlist.kinds`
  would exclude them. The digest event set uses an explicit allowlist of
  change/new-document/report kinds plus synthetic `job.failed`/
  `scas.new_document` events; noisy operation/noisy success events stay silent.
  Watchlist filters apply only to mail on watched changes, not to the feed.
  As documented in `hub_daily.rs`, the cursor advances after unchanged/no-mail
  days and successful or disabled sends; a mail error keeps the previous
  cursor and retries the same events next run. Daily report (`daily_report`)
  and cursor (`daily_event_cursor`) are written atomically in `hub_meta`
  migration v3. The legacy standalone `daily.json` filename is **not written**;
  state lives in Hub control DB `hub_meta`. Pull errors are recorded in the
  report but do not fail the run.
- **Meeting windows**: `is_active_at(now, offset)` implements inclusive
  date/datetime/offset semantics and `end_day_inclusive`; date/local bounds
  attach the supplied offset, offset-aware bounds compare instants, and mixing
  offset-aware with local/date bounds is rejected. Because this workspace
  builds chrono without its `clock` feature, `is_active` and the runtime
  overview banner fall back to **UTC** for naive local/date windows; explicit
  local offset is covered by `is_active_at` tests.
- **Health/probes**: every peer/app probe is bounded to 2 s and 256 KiB
  (health body 256 B); failures become bounded warnings. Services deduplicate
  **peers first, then apps** (case-insensitive name/peer key). App health and
  status URLs are probed only when absolute `http(s)` URLs; relative paths are
  display-only and skipped. Daily job freshness uses a 36 h stale threshold;
  manual jobs are reported without staleness failures. The Hub status manifest
  always reports config counts (`jobs`, `actions`, `daily_jobs`, `peers`) and
  adds DB counts (`operations`, `events`, `daily_failed`, `daily_notified`) and
  last daily time when the runtime is present; absent runtime reports unhealthy
  with zero DB counts.
- **Activity feed/exports**: HTML page limit default 100/max 500, `/changes/data`
  default 100/max 1000; CSV/JSON exports ignore paging filters and cap at 5000
  rows. CSV is RFC 4180 (CRLF, fixed 9 columns, no raw payload column); JSON
  export / `/changes/data` preserve the event projection including raw `payload`
  JSON. Event URL links are rendered as links only for safe `http(s)` or
  single-slash root-relative URLs. Filter/search/limit values are bounded and
  escaped; notices are bounded to 300 chars. `/api/v1/events` remains backward
  compatible and accepts additive `from`/`to`/`offset` filters.
- **Compatibility routes**: `/actions` and `/changes` remain **303 redirects**
  to `/activity`; `/changes/*` and `/actions/{name}/run` aliases and legacy
  `/operations/status` remain supported (HUB-06).
- **Nix wiring**: HUB-08 maps `services.glue.hub` options to generated
  `[hub]` TOML (snake_case config keys), validates the same rules as Rust
  config via module assertions, keeps secrets only as runtime file/env
  references, and runs the real `glue -c /etc/glue/hub.toml daily` command from
  the `glue-hub-daily` oneshot/timer (disabled unless
  `services.glue.hub.daily.enable = true`). No secret values are placed in the
  Nix store.
- **Intentional changes**: the `PARITY.md` intentional changes are unaffected
  by Hub work (notably Stats clean revision filtering for `delegate`/`coop`, the
  Mirko/SA3 web UI and MCP replacement, and Hub-managed Mirko sessions/gateway/
  mail as new capabilities). Hub direct filesystem writes remain removed and
  replaced by role internal APIs.
- **Manual/browser/network scope**: Hub pages are SSR + small TS islands tested
  in-process; no real browser, Caddy/TLS, live SMTP, real network, real legacy
  state or Phase 8 cutover exercise was run.

## Verification gate evidence (HUB-10)

Run from worktree `/tmp/opencode/wt-hub-10`, branch `task/HUB-10` on
2026-12-23 with `source /tmp/opencode/rust-env.sh` (Linux 7.3.8 x86_64, 12
logical CPUs, `rustc 1.99.1`, `cargo 1.99.0`, Node `v22.23.2`, npm `10.9.8`,
Nix `2.35.6`). All commands below passed unless noted; no live
network/systemctl/sudo/secrets were used and no background servers were left.

- `cargo fmt --check` — **passed** (no diff after formatting the new test).
- `cargo test -p glue-core --test hub_example_fixture --locked` — **passed**:
  1 passed, 0 failed, 0 ignored
  (`example_hub_toml_validates_and_demonstrates_all_hub_sections`).
- `cargo test --workspace --locked` — **passed**: **1989 passed, 0 failed,
  13 ignored** (193 test result blocks across unit/integration/doc-test
  targets). Key Hub-related suites: `glue-core` `config` 27, `process` 12,
  `ops` 12, `hub_example_fixture` 1; `glue-web` `hub_actions` 18,
  `hub_activity` 6, `hub_aggregation` 10, `hub_daily` 14, `hub_health` 7,
  `hub_notify` 30, `hub_pages` 5, `integration` 11, `analytics` 5,
  `ais_report` 9, `scas_internal_api` 4; `glue-cli` `daily_cli` 5,
  `processes` 7. The 13 ignored are pre-existing ignored tests/doc-tests
  (including SCAS golden regeneration helpers and doc examples).
- `cargo test -p glue-web --test hub_activity --test hub_daily --test hub_health --test hub_pages --test hub_actions --test hub_notify --test hub_aggregation --test integration --locked`
  — **passed**: 101 tests total (18 + 6 + 10 + 14 + 7 + 30 + 5 + 11),
  0 failed, 0 ignored.
- `cargo clippy --workspace --all-targets --locked -- -D warnings` — **passed**
  (no warnings, exit 0).
- `cd web && npm run typecheck && npm test && npm run build` — **passed** with
  a temporary symlink to the existing workspace `web/node_modules` removed
  afterwards (no lockfile/dependency changes, no tracked `web/dist` diff):
  TypeScript typecheck clean; **43 tests passed** across 14 suites, 0 failures;
  build emitted `web/dist/app.js` (106130 bytes) and `web/dist/app.css` (21287
  bytes).
- `nix flake check --offline --no-build --print-build-logs` — **passed**:
  evaluated `packages`, `apps`, `checks` (`glue`, `module-eval`),
  `nixosModules.default`, `formatter`; output `all checks passed!` with the
  expected warning that incompatible `aarch64-linux` was omitted. (An initial
  invocation ran concurrently with the web build while `web/dist/app.css` was
  temporarily absent and failed evaluation; rerun after the build completed
  passed cleanly.)
- `nix build .#checks.x86_64-linux.module-eval --offline --no-link` —
  **passed** (built `/nix/store/71ddig2wg09hnjhlasflhwwbwsy2dv0s-glue-module-eval.drv`;
  one transient `eval-cache-v6` SQLite busy message was ignored by Nix and the
  build exited 0). This validates the valid and intentionally invalid Hub
  module-eval fixtures/assertions.
- `nix fmt -- --check nix/module.nix flake.nix` — **passed** (exit 0, no diff).

## Manual / unrun verification (explicitly NOT RUN offline)

- **Live SMTP/mailboxes**: connecting to a real SMTP server, STARTTLS/implicit
  TLS with real public roots, real username/password env/file secrets, real
  `password_file`/`password_env` delivery and watchlist digest delivery to real
  recipients were **not run**. Tests use loopback fake SMTP servers and
  synthetic DER certificates only. No real secrets or mailboxes were accessed.
- **Live 3GPP/ETSI/BSI/portal/FTP**: Hub-triggered SCAS update/download/ETSI/
  AIS report update, Specs fetch, Stats portal fetch and SA3 FTP operations
  against real external systems were **not run**; all flows use injected/
  loopback fakes and synthetic fixtures. Real network credentials/connectivity
  remain manual checks.
- **Real migrated state / legacy Hub**: running the Hub against a copy of real
  legacy `3gpp_hub` state, real migrated operations/events/config, real digest
  history or old direct-write fixtures was **not run**. No legacy
  repositories/state were modified; only temporary state dirs were used.
- **Browser/visual/accessibility**: no real browser walkthrough of Hub pages
  (landing status strip, meeting banners, tools grid, health auto-refresh,
  activity filters/exports/live polling, Run confirmations, Analytics gallery,
  AIS report page, login/logout, keyboard navigation/screen-reader checks) was
  performed. SSR/HTTP/TS unit tests are automated; visual/accessibility
  behavior remains manual.
- **Caddy/TLS/vhosts**: no Caddy vhost/TLS termination, secure-cookie HTTPS
  deployment or cross-subdomain access test was run.
- **NixOS/systemd staging**: no NixOS deployment, systemd service/timer
  execution (`glue-hub-daily`, `glue-hub`), role user/permission/hardening
  exercise or generated `/etc/glue/hub.toml` runtime startup was performed;
  only offline Nix evaluation/build checks passed.
- **Production load/RSS/latency**: no production-sized Hub load or
  heavy-operation RSS measurement was run, and production migration state was
  not loaded. The offline HUB-BENCH benchmark now records startup, idle/peak
  RSS and representative SSR/API read latency on synthetic
  migrated-data-sized state (see above); those local single-machine numbers
  are a baseline, not a production load test.
- **Phase 8 migration/cutover/rollback**: local migration and rollback
  rehearsal are recorded in `docs/MIGRATION_NEXT_STEPS.md`; parity was accepted
  for the seven non-Mirko tools on 2026-12-29 and their GitHub mirrors were
  archived. Production cutover, Mirko parity and GitLab remote archival remain
  pending. The Hub cuts over last, only after every role and its migrated-state
  acceptance pass; old state directories remain untouched.
