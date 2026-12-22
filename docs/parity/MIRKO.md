# Mirko / Meetings parity coverage (Phase 6 and Phase 7)

This maps the `mirko -> Meetings (glue-meetings)` rows and related Hub/SA3/
CLI/Nix rows in `PARITY.md` to automated tests, synthetic fixtures/goldens,
benchmark evidence, recorded manual checks and task commits from
`IMPLEMENTATION_LOG.md`. Phase 6 implements the portable meeting folder/config
migration, content-addressed blobs/lazy fetch/mirror, native transport adapter,
adaptive sync scheduling, agenda HTML/Excel/filename/mail ingestion,
append-only assertions/conflicts/projections, tracked/notes/status/hidden/
notifications/discovery/action log, manual links, deterministic export/finalize,
the session HTTP router/auth/CSRF/SSE/typed `/api/v1`/OpenAPI, Rust lineage
filters/layout and the unified SSR + thin TypeScript SVG UI island. Phase 7
adds the Mirko supervisor, dynamic public gateway, per-session credentials and
path-scoped auth, Hub operator session/mail administration, CLI admin, and the
shared named central mail store/ingestion/backfill/migration.

Acceptance ids follow `PARITY.md`: **P** parsing/property tables, **G-MIRKO**
golden replay, **G-MAIL** mail replay, **I-MIRKO** / **I-AUTH** /
**I-OPENAPI** / **I-SUPERVISOR** / **I-GATEWAY** / **I-MAIL** integration,
**B** benchmark and **M*** manual verification on real state/network/browser.
The Phase 6 sections and row table below are retained as the Phase 6 baseline;
their "Phase 7 pending" notes record the Phase 6-time status and are superseded
by the Phase 7 task table, golden index and PARITY coverage table appended
below. Phase 7 manual/live/browser/staging gates are still explicitly unrun and
are listed in the Phase 7 manual section.

All fixtures under `fixtures/mirko/` and `fixtures/mail/` and all Phase 6/7
goldens are synthetic and fictional; no real legacy `mirko.sqlite`,
`meeting.json`, mailbox, meeting folder, private path or login-gated content is
committed. See `fixtures/mirko/README.md`, `fixtures/mirko/phase7/README.md`,
`fixtures/mail/README.md` and `fixtures/mirko/goldens/README.md` for
provenance, normalization and regeneration.

## Phase 6 implementation commits

Task commits shown in `IMPLEMENTATION_LOG.md` (each was merged to the mainline
in the integration commits recorded there):

| Task | Scope | Task commit |
| --- | --- | --- |
| S6-01 | Four-part session policy model, explicit SA3/SA2/SA1 lexical scanner, contexts, tags/first-tag compatibility, legacy config policy synthesis/overrides | `da61cb5` |
| S6-02 | Legacy v1 `meeting.json` parser/validation/defaults/unknown-key preservation, legacy lineage-filter normalization, atomic folder create/open/update | `dfda220` |
| S6-03 | Exact legacy SQLite migrations 0001..0007, adoption/reconciliation, rollback, schema validation, `MirkoDb` helpers | `af88101` |
| S6-04 | Content-addressed SHA-256 `BlobStore`, containment helpers, relative mirror symlinks, atomic writes | `e0747df` |
| S6-05 | Synthetic fixture corpus, shared test support/builders, replay harness skeleton | `dd9a545` |
| S6-06 | Manifest diff/new/changed/unchanged/missing/returned, mtime precision, manifest/sync-state persistence | `eeed921` |
| S6-07 | Transport adapter boundary, native FTP/FTPS/HTTPS mapping, local read-only transport, no lftp subprocess | `bf9626c` |
| S6-08 | Sync engine: sync paths, lazy drafts/eager downloads, artifact classification/observations, blob reuse | `6bae26e` |
| S6-09 | On-demand/lineage fetch, bounded retry/backoff, precise mtime refresh | `57f1e70` |
| S6-10 | Meeting-window/adaptive polling scheduler, backoff/jitter/next-due state machine, persistence | `6e475f1` |
| S6-11 | Policy-driven tolerant agenda HTML table parser/encoding/row interpretation | `23b35cc` |
| S6-12 | Agenda lineage/LS derivation, baseline/merge/target/duplicate issues | `d109ec3` |
| S6-13 | Agenda/Excel persistence, content-hash idempotence, HTML precedence/gap-fill, assertions/conflicts | `87dc5a7` |
| S6-14 | Policy-driven allocation workbook parser over shared tolerant `.xlsx` reader | `f0ee6ff` |
| S6-15 | Policy-driven filename hint/draft/revision/version parser and corpus replay | `c47e739` |
| S6-16 | Filename ingest: attach/provisional TDocs, ghost assertions, unfiled discovery | `7426ed9` |
| S6-17 | Mail subject/tag/agenda/TDoc/revision/hint parser, all-tag indexing and first-tag compatibility | `57cbb1f` |
| S6-18 | Local mailbox reader (mbox, EML tree, Thunderbird `.sbd`, `.msf` skip), bounded decoding, incremental cursors | `35c64d9` |
| S6-19 | Session mail consumer: portable blobs, dedup, threading, mentions, provisional TDocs, FTS, prune foreign | `c5d30d2` |
| S6-20 | TDoc/draft/timeline/mail read models and FTS/LIKE fallback | `777d2f7` |
| S6-21 | Lineage projection (active/inactive/tracked/drafts), merge sources, edge-email attachment | `dba013b` |
| S6-22 | Discovery, notifications, action log, sync-status read models | `183e524` |
| S6-23 | Tracked component expansion/untrack, notes CRUD, node status/hidden, notifications-seen, audit | `eeaa9bc` |
| S6-24 | Manual assertions, assertion state/list, conflict resolve/mute/repair, discovery promotion | `da4c7b6` |
| S6-25 | Deterministic Markdown export options, finalize ordering/idempotence, latest-agenda reingest, mirror | `c3abec0` |
| S6-26 | Settings/lineage-view mutations, raw-key preservation, write-only credentials | `74a0500` |
| S6-27 | Session runtime facade, portable sidecar `operations.db`/locks, operation runner, sync cycle, typed ops/status | `66ff034` |
| S6-28 | Artifact metadata/list, verified bounded streaming/range, safe materialization, allow-listed open, upload/import | `248cfb0` |
| S6-29 | Session internal router, legacy `/api` compatibility, session auth/CSRF, SSE, `glue meeting` runner | `15b69b6` |
| S6-30 | Typed `/api/v1` models/routes and deterministic OpenAPI document/golden | `bde7ce6` |
| S6-31 | Legacy lineage filters, visibility controls, topology helpers, draft chaining/email distribution | `2e02e91` |
| S6-32 | Deterministic Rust layout geometry: depths, agenda bands, lanes, boxes, canvas, edge/mail markers | `0007462` |
| S6-33 | Session SSR shell/pages/tabs/detail panels and no-JS authenticated forms | `a579884` |
| S6-34 | Thin TypeScript SVG lineage island, camera/selection/markers, focused TS tests, rebuilt assets | `251c17e` |
| S6-35 | Phase 6 synthetic golden replays, optional single-session benchmark, parity docs and gate evidence | this task commit (`S6-35: add Phase 6 Mirko goldens, benchmark and parity docs`) |

## Phase 6 golden fixtures and replay coverage

`crates/glue-meetings/tests/phase6_goldens.rs` has five normal replay tests
and one ignored regeneration helper (`regenerate_phase6_goldens`). Normal tests
read committed files only; no Python, network, LibreOffice or pre-existing
legacy state is used. `crates/glue-web/tests/session_api.rs` also checks the
committed session OpenAPI golden.

| Fixture/golden | Inputs and provenance | Pinned contents / test |
| --- | --- | --- |
| `fixtures/mirko/goldens/phase6/policy_equivalence.golden.json` | Replay of committed `fixtures/mirko/policy_cases.json` through S6-01 templates | SA3 (certified, 2+4=6 digits), SA2 (7-digit lexical only, uncertified agenda dialect) and SA1 (named uncertified 2+4 assumption) serialized policies; all 23 lexical/context cases (separators, lowercase, prior years, wrong width, cross-group, boundaries, all 5 contexts, bare numbers only in hint/manual contexts, UTF-8 byte offsets), 4 tag cases and 4 identity first/any cases. Replayed by `policy_equivalence_golden`. |
| `fixtures/mirko/goldens/phase6/migration_legacy.golden.json` | All five `fixtures/mirko/configs/*.json`; synthetic v7 DB built through S6-03 migrations + `support::seed_synthetic_meeting`, prepared as legacy v7 metadata (`schema_migration` rows 1..=7, `user_version = 0`, fixed timestamps/endpoints) | Config normalized/persisted JSON, redacted public JSON, warnings and effective policy (defaults, unknown-key preservation, legacy lineage string→array normalization, synthesized `meeting_tags`, policy override); DB snapshot before/after folder open: only `user_version` 0→7 adoption write, migration rows/table rows/counts/integrity unchanged, `apply_migrations` empty; read models (TDocs/detail/timeline/mail/lineage/sync status) and legacy Markdown export. Replayed by `legacy_migration_and_config_golden`. |
| `fixtures/mirko/goldens/phase6/lineage_export.golden.json` | Rich test-local synthetic v7 folder/DB with tracked/untracked/provisional/hidden TDocs, merged/inactive/muted assertions, open+resolved conflicts, notes, draft artifacts, mail/mentions and deterministic user action/notification metadata; fixed clock `2026-10-16T15:00:00Z` | Active/inactive/tracked/draft lineage queries, legacy config filter normalization, 3 filter/visibility cases (default hidden filtering, legacy 5.1/tracked view, show-hidden/inactive branch), 2 full filtered layout geometries, export options/relative filename and hashes. Replayed by `export_and_lineage_golden`. |
| `fixtures/mirko/goldens/phase6/export_default.golden.md` | Rich synthetic folder/DB from above | Exact default tracked-only export Markdown (summary, Mermaid active+muted branches, detail timeline/artifacts/notes) at fixed timestamp. Byte-compared in `export_and_lineage_golden`. |
| `fixtures/mirko/goldens/phase6/export_all_mail.golden.md` | Rich synthetic folder/DB from above | Exact all-TDocs + mail export Markdown with timeline, artifacts, notes, mail sections and inactive branch note. Byte-compared in `export_and_lineage_golden`. |
| `fixtures/mirko/goldens/phase6/mail_ingest.golden.json` | Synthetic `mail/corpus.mbox`, `mail/eml_tree/`, `mail/thunderbird/`, `mail/inventory.json` through S6-18/S6-19 with fixed mail clock | Corpus under accepted tags `SA3#900`+`SA3#901` (13 examined/9 stored/4 skipped, 12 mentions, 7 threads, 12 provisional TDocs, 18 blobs), first-tag-only `SA3#900` (same stored set; first-foreign/later-accepted message skipped), AnyDetected comparison (accepts that message; 10 stored/20 blobs), EML tree (3 messages, 3 mentions) and Thunderbird `.sbd`/`.msf` case (3 messages, 4 mentions, 3 state cursors). Pins normalized result counts, stored email metadata/inference/tags, mentions, provisional TDocs, thread keys, blob digests with verified portable blob copies, normalized cursor state and FTS hits. Replayed by `mail_ingest_local_subset_golden`. |
| `fixtures/mirko/goldens/session_openapi.json` | S6-30 deterministic session OpenAPI document (compact JSON, `info.version` normalized in test comparison) | 36 paths/methods/operationIds/security/schemas/SSE envelope; checked by `crates/glue-web/tests/session_api.rs::openapi_document_is_deterministic_and_complete` and reference-validated by `phase6_goldens::session_openapi_golden_fixture_reference`. Regenerated only by ignored `session_api::regenerate_openapi_golden`. |

Agenda HTML/Excel/filename fixture outputs are pinned by exact fixture-replay
tests in `crates/glue-meetings/tests/{agenda_html,agenda_lineage,agenda_ingest,excel,filename,filename_ingest}.rs`
rather than duplicated into additional Phase 6 JSON snapshots; the
`agenda_synthetic.htm` and `allocation_synthetic.xlsx` fixtures are also used
by `mirko_bench`.

## Mirko PARITY row coverage

| PARITY.md feature | Acceptance | Automated tests / fixtures | Task commits / notes |
| --- | --- | --- | --- |
| Portable meeting folder (`meeting.json`, SQLite, blobs, mirror, exports/imports/logs), no absolute paths | G-MIRKO, M | `crates/glue-meetings/tests/folder.rs` (`create_builds_portable_layout`, `create_writes_config_securely_and_preserves_input_document`, `create_initializes_database`, `open_does_not_rewrite_config_or_lose_unknown_keys`, `config_file_contains_no_absolute_folder_paths`, `rejects_*symlink_escape*`, `update_config_atomic_success_preserves_unknown_keys_and_mode`, `update_config_failure_leaves_old_file_unchanged`); `runtime.rs::portable_sidecar_and_files_contain_no_absolute_folder_paths`; `phase6_goldens::legacy_migration_and_config_golden` (`config_bytes_preserved`, normalized config snapshot); `fixtures/mirko/configs/*`, `goldens/phase6/migration_legacy.golden.json`. | S6-02 `dfda220`, S6-03 `af88101`, S6-04 `e0747df`, S6-27 `66ff034`, S6-35. **M on a real folder copy not run** (see manual section). |
| Validation/atomic settings save, mode 0600, secrets never returned | P, I-AUTH | `config.rs` (17 validation/redaction/serialization tests incl. `unknown_keys_warn_at_every_level_and_are_preserved`, `password_redaction_and_public_views`, `serialization_is_deterministic_and_preserves_unknown_fields`); `settings.rs` (`partial_settings_update_preserves_unknown_keys_and_validates`, `settings_patch_rejects_unknown_and_immutable_fields`, `credentials_set_keep_switch_clear_and_redaction`, `settings_view_and_loaded_config_redact_secrets`, `lineage_views_crud_select_list_and_normalization`); `folder.rs` mode/symlink/atomic tests; `phase6_goldens` config public/normalized snapshots; `session_routes.rs::login_logout_csrf_and_session_endpoint`, `session_api.rs::typed_reads_validation_and_redaction`, `session_ui.rs::settings_lineage_views_export_finalize_and_excel_upload`; `openapi_document_is_deterministic_and_complete`. | S6-02 `dfda220`, S6-26 `74a0500`, S6-29 `15b69b6`, S6-30 `bde7ce6`, S6-33 `a579884`, S6-35. Secrets stay write-only; `password_env` names are retained in persisted JSON but redacted in public/API/settings views and `Debug`. |
| Legacy schema migration and existing v1 `meeting.json` load | G-MIRKO, P | `db.rs` (15 tests: `embedded_migrations_have_legacy_versions_and_names`, `fresh_database_applies_migrations_sets_pragmas_and_has_full_schema`, `adopts_existing_v7_database_without_modifying_data_or_metadata`, `adopts_legacy_metadata_with_zeroed_user_version`, `adopts_user_version_with_missing_or_partial_schema_migration_table`, `upgrades_v4_database_*`, `upgrades_from_v5_and_v6_*`, rollback/newer-schema tests); `config.rs` (all v1 config cases, legacy filter strings); `folder.rs`; `fixtures.rs::config_fixtures_parse_through_s6_02_parser`; `phase6_goldens::legacy_migration_and_config_golden` → `migration_legacy.golden.json`. | S6-02 `dfda220`, S6-03 `af88101`, S6-35. Adoption writes only reconciled metadata (`user_version`/missing migration rows), never rewrites user data or existing migration rows; full legacy-v7 fixture replay pins zero new migrations and identical rows. |
| Manifest diff/sync over one endpoint, adaptive poll/backoff/jitter, lftp compatibility if gate requires | G-MIRKO, M-network | `manifest.rs` (22 tests incl. `diff_classifies_new_changed_unchanged_missing_in_sorted_order`, `mdtm_seconds_do_not_churn_minute_precision_listing`, `pending_entries_stay_unchanged_only_when_identity_matches`, `apply_listing_transaction_rolls_back_all_writes_on_error`, `sync_state_helpers_upsert_attempts_and_next_due`); `sync.rs` (16 tests incl. lazy/eager paths, changed content, blob reuse, failed fetch retry, missing/returned, policy layout override, dry-run); `scheduler.rs` (19 tests incl. meeting-window inclusive hours, fixed offsets/UTC, `Etc/GMT` signs, intervals/backoff/jitter/next-due, auto_sync off, persistence); `transport.rs` (10 tests incl. endpoint/protocol mapping, implicit FTPS rejection, local tree confinement, native HTTP fake server, no lftp); `runtime.rs::sync_cycle_ingests_persists_state_and_is_idempotent`, `failure_paths_record_failed_operations_preserve_data_and_degrade_health`; benchmark `mirko_bench` sync/idempotent cycle. | S6-06 `eeed921`, S6-07 `bf9626c`, S6-08 `6bae26e`, S6-09 `57f1e70`, S6-10 `6e475f1`, S6-27 `66ff034`, S6-35. Native FTP/FTPS/HTTPS is default; no lftp process is invoked. **M-network live 3GPP archive/lftp gate not run** (see manual section). **tzdb limitation:** IANA names other than UTC/fixed-offset/`Etc/GMT±N` are validated but unresolved without a caller clock/offset; runtime treats unresolved meeting windows as inactive. |
| Single-download blob cache, lazy drafts/on-demand lineage fetch, batched mtime, mirror | G-MIRKO | `blobs.rs` (13 tests incl. SHA-256 validation/dedupe, streaming writes, concurrency, symlink rejection, containment, relative symlink); `sync.rs` lazy/eager/reuse tests; `sync_fetch.rs` (13 tests: lazy draft fetch, TDoc/lineage fetch dedupe/order, failures/retry/backoff, precise mtime refresh, skipped cached artifacts); `export.rs` mirror tests (`materialize_mirror_creates_relative_links_replaces_and_skips_unsafe`, `materialize_mirror_skips_symlinked_mirror_root`); `runtime.rs::typed_fetch_upload_export_finalize_mirror_and_mail_operations`; `mirko_bench` fetch/finalize/mirror operations. | S6-04 `e0747df`, S6-08 `6bae26e`, S6-09 `57f1e70`, S6-25 `c3abec0`, S6-27 `66ff034`, S6-28 `248cfb0`, S6-35. Missing blobs are skipped and counted rather than creating dangling mirror symlinks (intentional safety change). |
| Agenda HTML ingest: lineage/state/drafts/decisions/LS edges/conflict assertions | G-MIRKO | `agenda_html.rs` (14 tests incl. `fixture_replay_sa3_exact_header_and_counts`, `fixture_replay_sa3_exact_rows`, `fixture_raw_maps_preserve_cell_text_and_exclude_treated`, `bytes_decode_utf8_bom_meta_charset_cp1252_and_overrides`, `malformed_markup_and_legacy_tag_soup_are_tolerated`, `custom_policy_aliases_drive_headers_and_vocabularies`); `agenda_lineage.rs` (11 tests incl. `fixture_replay_sa3_exact_edges_and_issues`, ambiguous baseline/standalone/missing target/duplicate, LS threshold/margin/tie); `agenda_ingest.rs` (15 tests incl. HTML fixture persistence, content-hash idempotence/force, HTML/Excel precedence, changed HTML supersession, conflict open/merge/close, latest-agenda selection, transaction rollback); `runtime.rs` cycle/upload/ingest tests; `mirko_bench` cycle/finalize. | S6-11 `23b35cc`, S6-12 `d109ec3`, S6-13 `87dc5a7`, S6-27 `66ff034`, S6-35. Tolerant tag-soup scanner subset/encoding fallback documented below; no browser/DOM engine. |
| Pre-meeting Excel ingest: fill gaps only, header aliases, forced import/upload | G-MIRKO | `excel.rs` (15 tests incl. `fixture_replay_sa3_exact_rows_header_counts_and_sheet_choice`, `fixture_entry_points_agree_and_enrich_with_lineage`, sheet marker/first-sheet, header aliases/reorder/duplicates, blank run/max rows, Withdrawn/wdrn, formula/date/cell conversion, SA2/custom policy, limits/corrupt errors); `agenda_ingest.rs` (`excel_ingest_fixture_records_rows_assertions_conflict_and_idempotence`, `excel_then_html_prefers_html_and_retires_excel_assertions`, `html_then_excel_fills_gaps_and_never_overwrites_html_assertions`, `excel_fills_only_missing_fields_and_preserves_html_and_user_state`); `runtime.rs::typed_fetch_upload_export_finalize_mirror_and_mail_operations` upload/ingest; `mirko_bench` cycle/finalize. | S6-14 `f0ee6ff`, S6-13 `87dc5a7`, S6-27 `66ff034`, S6-28 `248cfb0`, S6-35. Excel asserts unverified confidence ≤0.5; HTML is authoritative; forced reingest creates a new run without duplicate active assertions. |
| Filename hints/drafts/provisional/ghost hints; context-restricted short forms | P, G-MIRKO | `policy.rs` (19 tests incl. SA3/SA2 widths/contexts/templates/tags/first-tag/overrides/serde); `filename.rs` (8 tests incl. `corpus_replay_matches_expected`, tier0 normalization, draft prefix, revisions/versions, hint phrases, bare expansion, malformed/shortcuts); `filename_ingest.rs` (11 tests: draft attach/ghost assertions/provisional, corpus issues/unfiled/shortcuts/fallback, custom S3 policy, idempotence, `discover_new_numbers`, artifact kinds, SA2/custom, folder endpoint, rollback); `fixtures.rs::policy_cases_replay_against_sa3_and_sa2_policies`; `phase6_goldens::policy_equivalence_golden`; `mirko_bench` lazy drafts. | S6-01 `da61cb5`, S6-05 `dd9a545`, S6-15 `c47e739`, S6-16 `7426ed9`, S6-35. Bare numbers are accepted only in `filename_hint` and `manual_link`, never generic agenda/workbook/mail text; full forms accept prior years. |
| Mail ingest from mbox/EML/Thunderbird incl `.sbd`, subject/thread/mentions, meeting-tag filter, skip foreign/untagged | G-MIRKO, G-MAIL | `mail_subject.rs` (10 tests incl. `corpus_mbox_subject_headers_replay`, tag normalization/all-tag indexing/first-tag compatibility, agenda/TDoc/revision/hints, SA2 widths, thread key normalization); `mail_source.rs` (11 tests incl. corpus inventory/hashes/offline `.msf` skip, EML tree/incremental, Thunderbird `.sbd`, mbox append/truncate/rotate/partial, RFC2047/Q/B/QP/base64/charset/multipart/attachment/limits, malformed recovery); `mail_ingest.rs` (9 tests incl. corpus scopes/tags/blobs/threads/mentions/FTS/inference, EML+Thunderbird incremental state, first-tag/AnyDetected comparison, threading/duplicate/missing-ID recovery, mention policy widths, incremental appends, prune foreign, typed errors); `phase6_goldens::mail_ingest_local_subset_golden` → `mail_ingest.golden.json`; benchmark mail ingest (200 messages). | S6-17 `57cbb1f`, S6-18 `35c64d9`, S6-19 `c5d30d2`, S6-35. Local consumer stores portable body/raw blob copies; skip duplicate Message-ID/untagged/foreign; prune foreign on policy change. **Central shared mail sources/store/backfill is Phase 7 not claimed.** |
| Append-only observations/assertions, conflict branches/resolve/mute, lineage/merge/based-on projections | G-MIRKO | `repository_assertions.rs` (15 tests: manual decision add/reconcile/conflict, validation/HTML reconciliation/idempotence, list filters/order, assertion state/supersession, conflict resolve accept-html/keep-mine/repair, reprojections, discovery promotion, audit rollback); `repository_lineage.rs` (9 tests: active projection/flags/merge sources, include-inactive, tracked-only, drafts/hidden/notes/status, edge-email scoring/priority/dedupe/date-id order, read-only); `agenda_ingest.rs` assertions/conflicts/supersession; `phase6_goldens::export_and_lineage_golden` rich active/inactive/muted lineage and layout goldens; `migration_legacy.golden.json` seeded assertions/conflict. | S6-03 `af88101`, S6-13 `87dc5a7`, S6-21 `dba013b`, S6-24 `da4c7b6`, S6-35. Assertions are append-only; conflict resolution mutes/deactivates losers and projects decisions; observations/assertions never overwritten by reingest except deterministic supersession. |
| Tracked set, notes, Support/Object/Clarify, node status/hidden, seen notifications, discovery, log | I-MIRKO, G-MIRKO | `repository_mutations.rs` (8 tests: tracked active-component expansion/selective untrack, notes add/update/delete/validation/audit, status upsert/clear/validation, hidden upsert/delete, notification-seen trimmed/idempotent/no audit, savepoint rollback/nesting); `repository_collab.rs` (8 tests: discovery items/order/evidence/filters, notifications refs/seen/filters, user_actions/log filter/order/limit, sync status legacy+extensions/counts/state rows, read-only); `repository_tdocs.rs` (8 tests: list filters/order/summary shapes, detail/artifacts/notes/emails/assertions/merged, draft detail, timeline sequencing, mail filters/FTS/LIKE fallback/blob reads, typed errors); `repository_assertions.rs` promotion; `session_routes.rs::mutations_write_routes_and_error_statuses`; `session_api.rs::mutations_operations_csrf_and_errors`, `typed_reads_validation_and_redaction`; `session_ui.rs` tabs/forms; `phase6_goldens` rich goldens include notes/status/hidden/conflict/notification/action metadata. | S6-20 `777d2f7`, S6-22 `183e524`, S6-23 `eeaa9bc`, S6-24 `da4c7b6`, S6-30 `bde7ce6`, S6-33 `a579884`, S6-35. Blank notes are rejected; `agenda_mail` discovery is read-only and promotion returns a typed unsupported error; notification API marks up to 500 refs. |
| Manual links, artifact fetch/open allow-list, sync now, export Markdown options, finalize, markdown mirror | G-MIRKO | `repository_assertions.rs` manual-link/validation/duplicate/HTML-reconcile tests; `artifacts.rs` (6 tests: metadata/list/availability, verified bounded stream/range/errors, materialize copy/symlink/containment/errors, allow-listed open/headless/no shell, safe upload/import names/limits/atomic mode); `export.rs` (12 tests: options defaults/serde, legacy golden matrix, freshness/timestamps, atomic deterministic export/containment, reingest latest agenda, finalize ordering/idempotence/failure, mirror links/skip unsafe); `runtime.rs::typed_fetch_upload_export_finalize_mirror_and_mail_operations`, `failure_paths_*`; `phase6_goldens::export_and_lineage_golden` → `export_default.golden.md`, `export_all_mail.golden.md`, layout/lineage JSON; `mirko_bench` export/finalize/mirror. | S6-24 `da4c7b6`, S6-25 `c3abec0`, S6-27 `66ff034`, S6-28 `248cfb0`, S6-35. Export is deterministic/injected-clock; finalize reingests latest agenda, exports all TDocs, mirrors, then atomically persists metadata; mirror skips missing/invalid blobs; headless open never launches a process. |
| Read/write API shape under session prefix, typed JSON + OpenAPI, SSE | I-MIRKO, I-OPENAPI | `session_routes.rs` (6 tests: auth fail-closed/route separation, login/logout/CSRF/session, legacy read routes/redaction, mutation routes/errors, artifact streaming/range/open, SSE live resume/disconnect); `session_api.rs` (7 normal + 1 ignored: auth/route separation, typed reads/validation/redaction, lineage filtered/layout/views, typed mutations/operations/CSRF/errors, artifacts metadata/content/range/open, SSE typed envelope/resume, deterministic OpenAPI golden); `session_ui.rs` (5 tests); `session_cli.rs` (3 tests); `crates/glue-web/tests/session_api.rs::openapi_document_is_deterministic_and_complete` and `phase6_goldens::session_openapi_golden_fixture_reference` → `goldens/session_openapi.json`. | S6-29 `15b69b6`, S6-30 `bde7ce6`, S6-33 `a579884`, S6-35. Legacy `/api/...` routes remain compatible; typed `/api/v1` + `/internal/v1` status/health; SSE event envelope/Last-Event-ID/keepalive; OpenAPI pins 36 paths/methods/operationIds/security/schemas with no absolute URLs. Session auth currently reuses role `[auth]` and root cookie path (Phase 7 scoping pending). |
| Lineage tabs/filters/mail envelopes/drafts/alerts/notifications/detail/conflicts UI | I-MIRKO, M | `lineage_filter.rs` (17 tests: filter defaults/normalization/serde, source/agenda helpers, options/order, OR-within/AND-across filters, hidden controls/html/tracked connectivity, state/tracked/source/multi-select combinations, draft visibility/chain/deterministic ordering/mail distribution); `lineage_layout.rs` (13 tests: legacy geometry, agenda bands numeric/lanes, disconnected/cycles/self-loop, merged lane inheritance, drafts chain/mail markers, styles/flags, custom options, label width/scale, determinism/serde); `phase6_goldens::export_and_lineage_golden` exact filtered/laid-out JSON; `session_api.rs::lineage_filtered_layout_and_views`; `session_ui.rs` (`auth_shell_security_accessibility_and_graph_hooks`, `lineage_filters_detail_draft_and_artifact_links`, `conflicts_notifications_log_mail_and_discovery_tabs`, `hostile_content_escaping_and_legacy_api_still_work`); `web/tests/mirko.test.ts` (19 TS tests: layout/tabs JSON parse, camera/viewBox/zoom/pan, SVG models/geometry, mail markers, selection/hover/URL helpers, DOM guards); frontend 43 total tests. | S6-31 `2e02e91`, S6-32 `0007462`, S6-33 `a579884`, S6-34 `251c17e`, S6-35. Rust computes topology/filter/layout; thin TS renders SVG using safe `createElementNS`/`textContent` and SSR fallback. **M-web browser/visual walkthrough not run.** |
| Multi-session Hub admin: create/edit/delete/purge, credentials reset, share link; no session in Nix config | I-SUPERVISOR, M | **Not implemented in Phase 6 (Phase 7 S7-08..S7-13 pending).** Nix has only the supervisor skeleton/options and internal-only role process check (`processes.rs::supervisor_without_public_listener_runs_internal_only`, `nix/module.nix` `meetingsSupervisor` state/tmpfiles/hardening). | Phase 7 pending; do not claim this row in the Phase 6 gate. |
| Per-session process lifecycle, crash restart, supervisor-only restart adoption/reconcile, logs | I-SUPERVISOR | **Not implemented in Phase 6 (Phase 7 pending).** Portable sidecar/locks and orphan reconciliation inside one session process are tested (`runtime.rs::startup_reconciliation_marks_orphaned_operations_interrupted_with_events`, `session_lock_contention_returns_locked_without_creating_rows`). | Phase 7 pending. |
| Public dynamic path gateway, SSE streaming, unknown slug 404, path-scoped auth cookie | I-GATEWAY, I-AUTH | **Phase 7 pending for gateway/prefix/slug/cookie path scoping.** Root session router auth/CSRF/SSE is covered by S6-29 tests above; structured cookie-path helper exists. Phase 6 runner uses `Path=/`. | Phase 7 pending; no public gateway claimed. |
| Shared named mail sources, reload, all-parsable central retention, per-source cursors, tag index, session backfill/first-tag matching | G-MAIL, I-MAIL | **Local G-MAIL subset only in Phase 6** (`mail_source.rs`, `mail_ingest.rs`, `phase6_goldens::mail_ingest_local_subset_golden` → `mail_ingest.golden.json`). Central parse-once store, named sources/reload/all-parsable retention and backfill are **Phase 7 pending** (S7-14..S7-22). | Local cursors/first-tag compatibility/all-tag inference tested; central shared mail not claimed. |
| Generic group/tag/TDoc policy templates SA3 (certified), SA2 lexical fixture, SA1 when fixture exists | P, G-MIRKO | `policy.rs` (19 tests); `fixtures.rs::policy_cases_replay_against_sa3_and_sa2_policies`; `phase6_goldens::policy_equivalence_golden` → `policy_equivalence.golden.json`; `config.rs` policy synthesis/override/serialization tests; `filename_ingest.rs` SA2/custom policy; `mail_subject.rs` SA2 subject width; `agenda_html.rs`/`excel.rs` custom/SA2 policy aliases. | S6-01 `da61cb5`, S6-05 `dd9a545`, S6-35. **SA3** is certified. **SA2** is lexical-only (2+5=7 digits, generic uncertified agenda/workbook dialect pending real fixtures). **SA1** is a named generic template with assumed 2+4 width and uncertified agenda dialect; no SA1 fixture replay is claimed. |
| New Hub CLI `glue meeting create/...` backed by supervisor API | I-SUPERVISOR | **Phase 7 pending.** Phase 6 ships the session process entry `glue meeting --session <id> --config <session-config>` (`crates/glue-cli/tests/session_cli.rs`: `meeting_runner_serves_auth_reads_writes_artifacts_and_live_sse`, `serve_role_session_entrypoint_uses_same_state_and_routes`, `meeting_cli_rejects_bad_arguments_and_wrong_role_without_binding`). | S6-29 `15b69b6`; admin create/edit CLI backed by supervisor API remains Phase 7. |

## Related Hub, SA3/MCP, CLI and Nix rows

| PARITY.md / related row | Acceptance | Automated coverage / fixtures | Task commits / notes |
| --- | --- | --- | --- |
| Hub operator credential/session, CSRF on mutations, constant-time compare, secure-cookie option, login/logout | I-AUTH | Shared web auth tests plus Mirko session reuse: `session_routes.rs::{wiring_auth_fail_closed_and_route_separation, login_logout_csrf_and_session_endpoint, mutations_write_routes_and_error_statuses}`; `session_api.rs::auth_route_separation_and_legacy_compatibility`; `session_ui.rs::{auth_shell_security_accessibility_and_graph_hooks, hostile_content_escaping_and_legacy_api_still_works}`; `session_cli.rs` auth/CSRF/redaction; `openapi` security schemes. | S6-29 `15b69b6`, S6-30 `bde7ce6`, S6-33 `a579884`. Session `/api/...` and `/api/v1` are fail-closed without `[auth]` config/credentials, authenticate via session cookie, require CSRF on mutations, and redact secrets. Phase 6 reuses the role `[auth]` credential and `Path=/` cookie; per-session credential hashes/share links/path-scoped cookies are Phase 7 (`I-SUPERVISOR`, `I-GATEWAY`). |
| Status manifest (`/healthz`, `/api/status`) with version/health/counts/capabilities/links; each role | I-MANIFEST | Mirko `SESSION_CAPABILITIES`/read-only status/health tested in `runtime.rs::{status_and_health_are_read_only_and_degrade_safely, portable_sidecar_and_files_contain_no_absolute_folder_paths}`; session router internal `api_status`/`api_health` and legacy shape separation in `session_routes.rs::wiring_auth_fail_closed_and_route_separation`, `session_api.rs::auth_route_separation_and_legacy_compatibility`; generic role process checks `crates/glue-cli/tests/processes.rs::{all_roles_start_and_report_health_and_manifests, supervisor_without_public_listener_runs_internal_only}`. | S6-27 `66ff034`, S6-29 `15b69b6`, S6-30 `bde7ce6`. Status is read-only, no network, never leaks absolute paths/secrets; sidecar `operations.db` and `logs/locks` live inside the folder. |
| SA3 MCP tools `meetings`, `table`, `search`, `fetch` and `glue mcp` | I-MCP | Covered by Phase 5 in `docs/parity/SA3.md` (`crates/glue-sa3/tests/{mcp_protocol,mcp_tools}.rs`, `crates/glue-cli/tests/{mcp_cli,mcp_tools_cli}.rs`, `fixtures/sa3/mcp.golden.json`); no Mirko MCP tool is added or claimed in Phase 6. | Phase 5 commits (S5-14 `874e3c1`, S5-15 `23b6dd2`, S5-16 `f02003c`). Mirko's public contract is the authenticated `/api/v1` + OpenAPI document (`session_openapi.json`), not `glue mcp`. |
| `glue meeting --session <id> --config <session-config>` session process | I-MIRKO, I-AUTH | `crates/glue-cli/tests/session_cli.rs` (3 tests: live auth/reads/writes/artifacts/SSE; role session entry; bad args/wrong role no binding); `crates/glue-web/tests/session_routes.rs`; `crates/glue-cli/tests/processes.rs::supervisor_without_public_listener_runs_internal_only`. | S6-29 `15b69b6`. Direct runner hosts one session folder over the internal Unix socket; admin `glue meeting create/...` and supervisor spawning are Phase 7. |
| Hub-managed Mirko sessions, dynamic gateway and shared central mail | I-SUPERVISOR, I-GATEWAY, I-MAIL | **Phase 7 pending** (S7-01..S7-29 in `ROADMAP.md`). | Not claimed in Phase 6; Nix currently exposes only the supervisor skeleton state/tmpfiles/hardening and must be extended in Phase 7 (S7-26). |
| NixOS module/package, state dir, daily timer, config generation, secrets outside store | M-nix, B | `nix/module.nix` `meetingsSupervisor` options (sessionsDir/mailStoreDir/registryPath/listener/auth), `flake.nix` flake checks; `nix build .#checks.x86_64-linux.module-eval --offline`, `nix flake check --offline --no-build --print-build-logs`, full offline flake check (results below); process role test `supervisor_without_public_listener_runs_internal_only`. | Existing Nix skeleton; Phase 7 S7-26 adds session supervisor/hub config generation. No NixOS staging deployment/systemd run was performed (manual/unrun). Secrets remain environment/file references outside the store; no session definitions live in Nix config. |

## Benchmark baseline (B, optional single-session evidence)

Command (release, offline, deterministic synthetic dataset in a temp dir):

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s6-35
cargo run --release -p glue-meetings --example mirko_bench
```

Environment measured on 2026-12-22: Linux `7.3.8` x86_64, 12 logical CPUs,
`rustc 1.99.1`, `cargo 1.99.0`, release profile, peak RSS from
`/proc/self/status` `VmHWM`. (`/tmp/opencode/target-s6-35` was redirected via a
local build-cache symlink to a larger target filesystem because the root
filesystem was nearly full; no repository file changed.)

Synthetic dataset: fictional agenda HTML fixture (6,335 bytes, 22 TDoc rows),
allocation `.xlsx` fixture (16,843 bytes, 5 rows), 200 in-code synthetic mbox
messages with unique Message-IDs/tags/mentions, 2 lazy draft files,
`configs/minimal.json`. Representative measured output:

```text
dataset=synthetic_mirko_bench agenda_bytes=6335 excel_bytes=16843 mbox_messages=200 drafts=2 lazy_drafts=true
operation=baseline elapsed_ms=0.00 peak_rss_mib=8.25 rss_current_mib=8.25 session_target_mib=75
operation=sync_cycle elapsed_ms=1442.66 peak_rss_mib=10.40 rss_current_mib=10.40 fetched=2 deferred=2 excel=ingested agenda=ingested drafts_attached=2 mail_new=200 tdocs=21 emails=200 artifacts=4 blobs=402
operation=sync_now_idempotent elapsed_ms=57.51 peak_rss_mib=10.40 rss_current_mib=10.40 fetched=0 deferred=0 excel=unchanged agenda=unchanged mail_new=0
operation=fetch_tdoc_draft elapsed_ms=39.59 peak_rss_mib=10.71 rss_current_mib=10.71 fetched=1
operation=export_markdown_all_mail elapsed_ms=30.85 peak_rss_mib=10.95 rss_current_mib=10.95 bytes=109422 relative_path=exports/mirko-SA3-900-20261016T120000Z.md
operation=finalize_with_mirror elapsed_ms=43.79 peak_rss_mib=11.05 rss_current_mib=11.05 export_path=exports/mirko-SA3-900-20261016T120000Z.md mirror_links=3
operation=lineage_filter_layout elapsed_ms=58.73 peak_rss_mib=11.80 rss_current_mib=11.80 iterations=20 avg_ms=2.936 layout_nodes=23 layout_edges=12
operation=repository_reads elapsed_ms=191.05 peak_rss_mib=11.80 rss_current_mib=11.80 iterations=100 avg_ms=1.910 rows_aggregate=34900
operation=runtime_status elapsed_ms=64.28 peak_rss_mib=11.80 rss_current_mib=11.80 iterations=50 avg_ms=1.286 health=ok/ok=true
rss_target_session_mib=75 rss_target_heavy_mib=300 baseline_peak_rss_mib=8.25 final_rss_mib=11.80 final_peak_rss_mib=11.80 session_within_target=true heavy_within_target=true operations=5 benchmark_ok=true
```

Peak RSS is ~11.8 MiB, within the SPEC §10 ≤75 MiB single-session idle
target and ≤300 MiB heavy-operation target. This is a synthetic single-session
dataset (small synthetic fixtures + 200 messages), not a production reference
meeting folder, multi-session supervisor/gateway or real central mail store;
Phase 7 `B` should measure supervisor + concurrent sessions + shared mail on
representative data. Timing is informational, not a CI threshold.

## Phase 7 multi-session memory benchmark (`B`)

Command (release, offline, deterministic synthetic dataset in a temp dir):

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s7-30
cargo run --release -p glue-cli --example meetings_memory_bench
```

Environment measured on 2026-12-22: Linux `7.3.8` x86_64, 12 logical CPUs,
`rustc 1.99.1`, `cargo 1.99.0`, release profile, RSS from
`/proc/self/status` `VmRSS`/`VmHWM`.

Synthetic dataset: 12 supervisor-registered sessions created through
`SupervisorRuntime::create_session` with desired state stopped, an injected
fixed clock/sleeper, fake process table, no-op spawner (process spawning
disabled) and PBKDF2 at 1 iteration; 3 central mail sources (240 synthetic
mbox messages, 40 nested EML-tree messages, 40 Thunderbird messages split
across `Inbox` and `Inbox.sbd/SA3`, with ignored `.msf`/notes files) totaling
320 examined/messages/occurrences, 288 tagged rows across four tags
(`SA3#900`..`SA3#903`) and 32 untagged messages, 43 source files; the
`GatewayProxy` engine forwarding 8 JSON and 4 chunked SSE requests to a fake
Unix-socket upstream with `/bench` prefix stripping; and 6 session runtimes
opened from supervisor-created portable folders using `LocalMeetingTransport`
over an empty synthetic source and a store-backed fake `CentralMailClient`.
First central mail consume backfills 432 emails (72 per runtime), second
consume is idempotent (0 new/examined), and session status/operations are
read back. Representative measured output:

```text
dataset=synthetic_meetings_memory_bench sessions=12 session_runtimes=6 mail_sources=3 mail_examined=320 mail_tagged=288 mail_untagged=32 gateway_requests=12
operation=baseline elapsed_ms=0.00 peak_rss_mib=4.33 rss_current_mib=4.33 supervisor_gateway_mail_target_mib=75 session_target_mib=75 heavy_target_mib=300
operation=supervisor_create_sessions elapsed_ms=2067.06 peak_rss_mib=8.74 rss_current_mib=8.74 sessions=12 desired_state=stopped
operation=supervisor_list_status elapsed_ms=14.03 peak_rss_mib=8.74 rss_current_mib=8.74 sessions=12 active=12 stopped=12 healthy=true initial_emails=0
operation=central_mail_scan_cycle elapsed_ms=2472.52 peak_rss_mib=9.33 rss_current_mib=9.33 sources=3 examined=320 new_messages=320 occurrences_added=320 tags_indexed=288 deduplicated=0 recovered=0
operation=central_mail_rescan_idempotent elapsed_ms=22.21 peak_rss_mib=9.33 rss_current_mib=9.33 sources=3 examined=0 new_messages=0 occurrences_added=0 tags_indexed=0
operation=mail_service_health elapsed_ms=9.28 peak_rss_mib=9.33 rss_current_mib=9.33 healthy=true sources=3 messages=320 tags=288 occurrences=320 source_files=43 raw_bytes=113488 body_bytes=23120
operation=gateway_proxy_requests elapsed_ms=0.62 peak_rss_mib=9.42 rss_current_mib=9.42 requests=12 json_ok=8 sse_chunked_ok=4 strip_prefix=/bench
phase=supervisor_gateway_mail peak_rss_mib=9.42 rss_current_mib=9.42 supervisor_gateway_mail_target_mib=75
operation=session_runtime_open_status elapsed_ms=105.69 peak_rss_mib=9.42 rss_current_mib=9.42 sessions=6 status_ok=6 central_mail_client=store_backed
operation=session_central_mail_backfill elapsed_ms=3780.62 peak_rss_mib=9.63 rss_current_mib=9.63 sessions=6 examined=432 new_messages=432 mentions=0 backfills=6
operation=session_central_mail_idempotent elapsed_ms=163.13 peak_rss_mib=9.63 rss_current_mib=9.63 sessions=6 examined=0 new_messages=0
operation=session_runtime_status_after_ingest elapsed_ms=4.69 peak_rss_mib=9.63 rss_current_mib=9.63 sessions=6 healthy=6 emails=432 operations=12
rss_target_supervisor_gateway_mail_mib=75 rss_target_session_mib=75 rss_target_heavy_mib=300 baseline_rss_mib=4.33 baseline_peak_rss_mib=4.33 supervisor_gateway_mail_peak_rss_mib=9.42 final_rss_mib=9.63 final_peak_rss_mib=9.63 supervisor_gateway_mail_within_target=true session_within_target=true heavy_within_target=true session_operations=12 benchmark_ok=true
```

Target comparisons (SPEC §10): supervisor + gateway + mail phase peak
`9.42 MiB` ≤ `75 MiB`; conservative session peak `9.63 MiB` ≤ `75 MiB`; heavy
in-process peak `9.63 MiB` ≤ `300 MiB`; all within target, `benchmark_ok=true`.

Caveats:

- **In-process measurement:** all components, the benchmark harness and
  allocator share one process; RSS is process-wide `/proc/self/status`
  `VmHWM`/`VmRSS`, not per-role, per-session, multi-process or systemd cgroup
  RSS. `supervisor_gateway_mail_peak_rss_mib` is sampled after the supervisor,
  central mail and gateway phases complete and before session runtimes open.
  The final peak includes the shared supervisor/mail/gateway/harness plus the
  session runtimes, so `session_within_target` is a conservative upper-bound
  check, not isolated per-session RSS. Real per-session process and systemd
  limit measurements remain deployment/process-level work (S7-27/S7-28 and
  manual staging checks).
- **Synthetic small dataset:** 320 mail messages, 12 registered sessions and 6
  session runtimes are a repeatable offline fixture, not production mailbox,
  meeting folder or reference-load evidence. No network, real data, real
  process spawns or external services are used; the fake upstream uses a
  temporary Unix socket and the temp directory is removed on exit.
- Timing is informational and not a CI threshold; counts and idempotence are
  asserted deterministically. The offline integration test
  (`crates/glue-cli/tests/meetings_memory_bench.rs`) runs a smaller version
  (6 sessions, 3 session runtimes, 42 messages, 5 gateway requests), checks
  counts, RSS parsing (`VmRSS`/`VmHWM` plus missing-field errors), idempotent
  central consume and a generous `≤300 MiB` runaway guard, and prints the same
  machine-readable summary lines.

Verification commands run in this worktree/task session on 2026-12-22:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s7-30
cargo fmt --check
cargo test -p glue-cli --test meetings_memory_bench
cargo test -p glue-cli
cargo clippy -p glue-cli --all-targets -- -D warnings
cargo run --release -p glue-cli --example meetings_memory_bench
```

`meetings_memory_bench`: 2 passed; `cargo test -p glue-cli`, clippy
`-D warnings` and `cargo fmt --check` passed.

## Phase 6 verification gate

Commands run in this worktree/task session on 2026-12-22:

- `source /tmp/opencode/rust-env.sh && export CARGO_TARGET_DIR=/tmp/opencode/target-s6-35 && cargo fmt --check` — **passed**.
- `cargo test --workspace` — **passed** (all workspace unit/integration/doc tests;
  `phase6_goldens`: 5 passed, 1 ignored; `session_api`: 7 passed, 1 ignored;
  `fixtures` including README/golden validation passed; `session_routes` 6,
  `session_ui` 5, `session_cli` 3 passed).
- `cargo clippy --workspace --all-targets -- -D warnings` — **passed**.
- `cd web && npm run typecheck && npm test && npm run build` (temporary
  `node_modules` symlink to the existing workspace dependencies, removed
  afterwards; no lockfile/dependency change) — **passed**: typecheck clean,
  43 frontend tests passed (14 suites, 0 failures, including 19 Mirko tests),
  build emitted `web/dist/app.js` (106130 bytes) and `web/dist/app.css`
  (21287 bytes) with no unintended asset diff.
- `cargo test -p glue-meetings --test phase6_goldens` — **passed**: 5 passed,
  0 failed, 1 ignored (`regenerate_phase6_goldens`). The ignored helper was
  run once to author the committed goldens; normal replay passes and a rerun
  after final formatting produces no golden diff (checked with `git diff --
  fixtures/mirko/goldens/`).
- `cargo test -p glue-web --test session_api openapi_document_is_deterministic_and_complete`
  — **passed**; committed `fixtures/mirko/goldens/session_openapi.json` matches
  the generated doc after `info.version` normalization.
- `cargo run --release -p glue-meetings --example mirko_bench` — **passed**;
  output recorded above (peak 11.80 MiB ≤75/300 MiB targets).
- `nix build .#checks.x86_64-linux.module-eval --offline --print-out-paths --no-link`
  — **passed** (output `/nix/store/2d5dw79ys7g1a0fpcwfsxx5x6aln40bz-glue-module-eval`;
  new fixture files staged before the run so the flake Git source includes
  them).
- `nix flake check --offline --no-build --print-build-logs` — **passed**
  (`all checks passed!`; incompatible `aarch64-linux` omitted as expected).
- `nix flake check --offline --print-build-logs` — **passed** (`all checks
  passed!`; new fixture files staged before the run so they were included in
  the flake Git source). It built `glue-0.1.0` offline and ran the full release
  workspace test suite, including `phase6_goldens` (5 passed, 1 ignored),
  `session_api` (7 passed, 1 ignored) and all role/module checks; only the
  expected incompatible `aarch64-linux` omission warning was printed.

### Fixture/golden verification notes

- Normal tests never regenerate goldens or require network/Python/LibreOffice.
  New files under `fixtures/mirko/goldens/phase6/` are committed and staged
  so Nix flake source includes them.
- Every golden diff was reviewed for private markers, absolute/temporary
  paths, credentials and volatile timestamps; the repository's existing
  `fixtures.rs::text_fixtures_are_utf8_lf_and_contain_no_private_markers`
  also scans the new JSON/Markdown fixtures.
- A disk-space incident during the first `cargo test --workspace` attempt was
  environmental only (root filesystem nearly full from existing build target
  directories); `CARGO_TARGET_DIR` was redirected through a local symlink to a
  separate filesystem with free space and the full test/clippy/benchmark runs
  then passed without repository changes.

## Manual / unrun verification (not automated)

- **M on a real Mirko folder copy: NOT RUN.** No real legacy meeting folder,
  `meeting.json`, `mirko.sqlite`, blob cache, mailbox or workbook was copied or
  opened. All migration/read-model/export/mail/lineage checks use the
  synthetic fixtures and deterministic test-local databases committed here.
  The ROADMAP Phase 6 exit gate still requires this manual copy/migration
  rehearsal (and Phase 8 cutover rehearsal); single-session cutover should
  wait for that accepted M check if the deployment gate requires it.
- **M-network — live FTP/FTPS/HTTPS archive sync and lftp fallback decision:
  NOT RUN.** Native transport code is exercised only against local fake
  servers/transports and local directory sources; no `ftp.3gpp.org` listing,
  download, MDTM check or credential use occurred. Whether an lftp fixed-argv
  adapter is required remains an explicit M-network gate; none is implemented
  or claimed.
- **M-web/browser/visual check: NOT RUN.** SSR/auth/CSRF/accessibility hooks/
  escaping, TS helper tests, SVG model tests and build pass, but no actual
  browser interaction (lineage graph zoom/pan/selection/tooltips, tabs/forms,
  no-JS fallback) or Caddy/TLS deployment was run. Documented in
  `web/README.md`/S6-34 notes.
- **NixOS staging deployment: NOT RUN.** Offline flake/module evaluation and
  role process tests passed; no NixOS host, systemd units, Caddy vhosts,
  generated supervisor config, real socket permissions or multi-process live
  session deployment was exercised.
- **Phase 7 collaboration/shared mail/supervisor: NOT IMPLEMENTED/NOT RUN**
  (multi-session Hub admin, dynamic prefix gateway, per-session password
  hashes/reset, path-scoped cookies, process spawn/restart/adoption, central
  parse-once mail store/named sources/backfill). Only the local session mail
  consumer subset and the existing Nix supervisor skeleton/role are present.
- **Phase 8 migration/cutover rehearsal: NOT RUN** (stop old writers, copy/
  migrate real state, validate counts, cut over independently or roll back).

## Intentional changes, deviations and assumptions

- **UI replacement (Tkinter/React → unified SSR + thin TS SVG island):** the
  legacy desktop/React Mirko UI is intentionally retired per SPEC §8.2/§12 and
  `PARITY.md`. Phase 6 provides Askama SSR pages/tabs/forms with a no-JS
  fallback plus `web/src/mirko.ts` for the interactive lineage graph. Parity is
  data/semantic behavior, not pixel-identical markup or styling. The API/JSON/
  direct export links remain usable without the SVG island; interactive lineage
  interaction requires JavaScript as specified.
- **Policy templates and lexical scanner:** Mirko does not accept arbitrary
  regex policies. S6-01 uses an explicit Rust TDoc scanner: SA3 is certified
  (2 year + 4 serial digits); SA2 is lexical-only (2+5 digits) with generic
  uncertified agenda/workbook dialect; SA1 is a named generic template with
  assumed 2+4 width and uncertified agenda dialect pending real fixtures.
  Full TDoc forms are accepted in all contexts and prior years; bare numbers
  only in `filename_hint`/`manual_link`. Python look-around/backreference
  regex quirks are not part of the Mirko policy; where the shared SA3 filter
  language has legacy regex paths, unsupported Python regex falls back as
  documented in `docs/parity/SA3.md`. LS title prefix matching uses a fixed
  Rust regex plus a port of Python `SequenceMatcher` (including autojunk).
- **Mail parser/reader subset:** pure-Rust bounded parser supports mbox
  (`From ` envelope and blank separator excluded from raw bytes, matching
  legacy raw hashes), EML tree, Thunderbird `.sbd` recursion and `.msf` skip.
  It decodes RFC 2047 B/Q encoded words, UTF-8/Latin-1/Windows-1252/CP1252
  charsets, quoted-printable/base64, text/plain preference with HTML fallback
  (tag strip, common/numeric entities), References/In-Reply-To plus normalized
  subject threading, malformed recovery, common header dates/zones, and
  attachment metadata only (no attachment extraction or arbitrary charset
  decoding). Limits bound message bytes/headers/body/MIME depth/parts/
  attachments/files/messages; oversize/truncated parts are reported, never
  silently infinite. Local source is read-only and never modified; portable
  session blob copies are content-addressed. Duplicate Message-IDs are skipped
  before parse; missing Message-ID uses deterministic
  `mirko-{sha256}@local`. No IMAP/POP; central shared mail is Phase 7.
- **HTML/Excel parser subsets and precedence:** agenda HTML uses a tolerant
  dependency-free tag-soup scanner/encoding fallback (UTF-8/BOM, meta charset,
  Windows-1252/Latin-1, explicit override) rather than a browser DOM, with
  legacy quirks (entities, NBSP/U+2011, mis-closed cells, tooltips, anchors,
  inherited agenda/topic) preserved. Excel uses the shared tolerant
  `glue-3gpp` workbook reader (cached formula values/display strings; no
  macro/evaluator); sheet preference is marker-containing first sheet else
  first sheet (the raw reader does not expose active sheet). HTML is
  authoritative and Excel only fills gaps; Excel assertions are unverified
  and confidence-capped at 0.5; HTML-covered assertions are muted; reingest
  with the same content hash is idempotent unless `force`.
- **No tzdb dependency:** meeting timezone names are validated as safe
  IANA-style identifiers, but only UTC, fixed offsets and `Etc/GMT±N` resolve
  without a caller clock/offset. IANA names such as `Europe/Prague` require an
  injected `MeetingClock`/`OffsetClock`; unresolved names are not silently
  treated as UTC. The session runtime's automatic next-due state treats an
  unresolved meeting window as inactive (idle interval) until a caller clock
  resolves it. This is a documented limitation pending an explicit tzdb
  dependency or deployment clock seam.
- **Portable sidecar and locks inside the session folder:** operations/events
  live in `<folder>/operations.db` using core `CORE_MIGRATIONS` (no v8 change
  to `mirko.sqlite`) and locks under `<folder>/logs/locks`; both are portable
  and delete-safe for domain data (deleting the sidecar loses only operation/
  event history). `meeting.json` and ordinary domain rows keep no absolute
  folder paths; short-lived runtime metadata (PIDs/operation state) is in the
  sidecar and is not migrated data. Startup reconciles orphaned operations and
  interrupted old runs are marked interrupted for explicit rerun, not
  auto-resumed.
- **Session credentials/cookies are interim until Phase 7:** the Phase 6
  session process reuses the role `[auth]` credential from its config (fail
  closed if absent) and sets cookies with `Path=/` because the direct runner
  mounts routes at root and the gateway strip/prefix contract is Phase 7.
  Per-session random credentials, supervisor-stored hashes/reset, share links
  and path-scoped cookies (`/<slug>`) are Phase 7 (`I-SUPERVISOR`,
  `I-GATEWAY`), not Phase 6 parity claims.
- **Artifact mirror/open/upload safety changes:** mirror materialization skips
  missing/corrupt blobs, unsafe logical paths and symlink escapes and reports
  them in `skipped` instead of creating dangling symlinks. Artifact streaming
  verifies SHA-256 and enforces bounded chunk/range/read sizes; open is an
  allow-listed service that defaults to headless `Unavailable { reason:
  "headless" }` in server mode and never spawns a shell/OS opener; uploads
  sanitize plain filenames, reject traversal/overlong/control names, enforce
  size limits, write atomically `0600` and do not modify source files.
- **`agenda_mail` discovery promotion unsupported:** discovery reports
  agenda-only mail evidence read-only; S6-24 promotion supports provisional
  TDocs and filename ghost hints only and returns a typed
  `UnsupportedDiscoveryKind { kind: "agenda_mail" }` for agenda-mail items.
  This is intentional legacy parity (legacy had no promotion action for it).
- **Stricter validation choices:** config rejects unsafe/absolute/`..` paths,
  control characters in hosts/paths, invalid timezones/hours/ports and
  mutually exclusive password/password_env; unknown keys warn and are
  preserved verbatim on load/update, with deterministic merged serialization.
  `meeting_tags` synthesize `[meeting.id]` when absent/empty; duplicate
  tracked seeds warn and dedupe/canonicalize; lineage view ids/labels are
  length/format bounded (80-char labels, duplicate view ids rejected).
  Blank notes are rejected, node status accepts only `Support`/`Object`/
  `Clarify`, targets must exist, manual assertions validate predicate/refs/
  confidence, and notification-seen refs are trimmed/deduped/bounded (500).
- **Export/mirror/finalize ordering and idempotence:** export Markdown uses
  deterministic caller-injected UTC timestamps (`%Y-%m-%dT%H:%M:%SZ`;
  filename `%Y%m%dT%H%M%SZ`), atomic `0600` writes under `exports/`, escaped
  table cells/Mermaid labels, active+muted branches and detail sections.
  Finalize ordering is reingest latest cached agenda → export all TDocs →
  optional mirror → single-transaction metadata flags; repeated finalize at
  the same timestamp is idempotent, and failure before metadata commit leaves
  previous flags intact (export file may already exist as documented by S6-25
  tests). Mirror uses relative symlinks resolving to content-addressed blobs.
- **Content dedup/FTS fallback:** blob store is SHA-256 content-addressed;
  identical artifact/mail content across paths shares one blob. Mail duplicate
  Message-ID/raw content dedup is handled before storing/FTS indexing.
  `search_mail` uses sanitized FTS5 over subject+body and falls back to literal
  `LIKE` on malformed FTS syntax/whitespace behavior; empty input returns no
  rows. `tdoc_fts`/`email_fts` are indexed alongside session tables; FTS
  fallback and LIKE ordering are covered by repository tests.
- **Session OpenAPI/API compatibility:** legacy `/api/...` JSON/DTO shapes are
  preserved on the internal session router for known callers; new typed
  `/api/v1` routes and deterministic OpenAPI 3.0.3 document are additive.
  `x-legacy-api`/`x-gateway-prefix` metadata documents the unchanged legacy
  base and future Phase 7 prefix handling; OpenAPI servers stay relative
  (`url: "/"`), contain no absolute URLs and are authenticated like other
  `/api/v1` routes. `session_openapi.json` is normalized only for
  `info.version` before comparison.
- **Nix skeleton scope:** the NixOS module currently has only the meetings
  supervisor role skeleton/config/state paths; it does not yet generate
  dynamic per-session configs or Hub session admin (Phase 7 S7-26).
- **Offline-only fixtures/tests:** every fixture/golden is synthetic/fictional;
  no real legacy state, login-gated content, external host, Python, LibreOffice
  or network is used in steady-state CI. M items above remain unrun and are
  not implied by passing automated tests.

## Phase 7 implementation commits (S7-01..S7-30, S7-GATE)

Task commits and integration commits recorded in `IMPLEMENTATION_LOG.md`:

| Task | Scope | Task commit | Integrated |
| --- | --- | --- | --- |
| S7-01 | Supervisor/session config extensions, canonical meetings paths, Hub `mirko_public_url`/supervisor socket helper | `ff9635b` | `ce787cf` |
| S7-02 | Synthetic Phase 7 fixtures (`fixtures/mail`, `fixtures/mirko/phase7`) and validation tests | `7ce41d5` | `e7caac1` |
| S7-03 | Supervisor registry schema/migrations, session models/validation, credential/trash store | `9544318` | `c04ec1a` |
| S7-04 | PBKDF2-HMAC-SHA256 credential hashing, one-time password generation, verify/rehash helpers | `1376bbe` | `0d0b1f5` |
| S7-05 | Streaming Unix-socket gateway proxy engine (prefix strip, bounded bodies/concurrency, SSE) | `a382407` | `0160ef6` |
| S7-06 | Supervisor process lifecycle: spawn/stop/restart/adopt/reconcile, backoff, logs, failed state | `b8b95e1` | `77a8973` |
| S7-07 | Timestamped trash store, purge exact-slug confirmation, containment and rollback | `19515d4` | `6424767` |
| S7-08 | Supervisor runtime/service facade and typed session admin operations | `f76df4e` | `a6a138b` |
| S7-09 | Supervisor internal `/internal/v1/meetings` session-admin HTTP API and state wiring | `85e09ac` | `75858c4` |
| S7-10 | Hub operator session admin UI/API (`hub_mirko`) | `de6661f` | `6d5a34b` |
| S7-11 | Session entry preflight and generated session runtime TOML provider (mode 0600) | `a6821a7` | `62a74d5` |
| S7-12 | Per-session credential-hash auth, path-scoped cookies, prefix-aware links/UI, reset invalidation | `251e78b` | `4140a68` |
| S7-13 | Public dynamic gateway router `/{slug}` with generic 404/error mapping and SSE pass-through | `7553070` | `ca33f2a` |
| S7-14 | Central mail store schema/migrations, content-addressed blobs, accounting/audit | `0449281` | `b5e40fe` |
| S7-15 | Named mail source store, selection resolution, legacy per-session mail migration | `677cb81` | `ed67314` |
| S7-16 | Durable per-file mailbox cursors for mbox/EML/Thunderbird | `96c05b7` | `30ed22d` |
| S7-17 | Central parse-once ingestion: all-parsable retention, all tags, occurrences, atomic cursors | `eb217d2` | `7d85c0d` |
| S7-18 | Central mail service: reload cache, serialized scan/worker, health/storage, explicit prune | `19d9db9` | `4b04d2f` |
| S7-19 | Supervisor internal mail API, blob streaming, state wiring | `9d47c0d` | `572bae3` |
| S7-20 | Hub mail-source operator UI/API (`hub_mail`) | `54186c7` | `c2188ca` |
| S7-21 | Session central mail consumer: backfill, first-tag/any-tag queries, cursors, portable ingestion | `13aea55` | `2e3a9e4` |
| S7-22 | Session shared-mail settings/UI: read-only global sources, selection, backfill status/trigger | `140ba4b` | `a8d3e54` |
| S7-23 | `glue meeting` admin CLI over supervisor internal API | `cc0dadf` | `c1d9c48` |
| S7-24 | `glue meeting mail` CLI (sources/reload/scan/files/messages/show/occurrences/verify/prune/worker) | `6dba6da` | `92edef8` |
| S7-25 | Shared prefix-aware OpenAPI, session mail schemas, SA3/MCP contract verification, regenerated goldens | `c89b853` | `0df2f98` |
| S7-26 | NixOS supervisor/Hub config generation, hardening, `KillMode=process`, mail scan timer, flake checks | `7a8c20e` | `a525851` |
| S7-27 | Process tests: supervisor lifecycle/gateway/auth; real supervisor serve loop; SSE gateway fix `cf3db85` | `01358a1` | `6116bf1` |
| S7-28 | Process tests: shared mail sources/reload/backfill/migration/purge retention | `6ecdd65` | `0e5c00f` |
| S7-29 | Phase 7 goldens (`fixtures/mirko/goldens/phase7/`), parity coverage, manual-verification and gate evidence docs | this task commit (`b3363cf`); integrated `3f62a54` | integrated |
| S7-30 | Multi-session memory benchmark example, offline test and benchmark evidence | `b2ee26c` | `0063749` |
| S7-GATE | Phase 7 exit gate (final orchestrator rerun) | final integrated tree | **done** (final rerun evidence below; manual/unrun gates remain explicit) |

Integration fix `7b4e570` wired `UnixSessionAdminClient` to the session internal
`/internal/v1/supervisor/{sync,finalize,fetch,export}` routes and made the
gateway/proxy engine reject proxied `/internal` paths (with a process trigger
test and updated OpenAPI path counts).

## Phase 7 golden fixtures and replay coverage

`crates/glue-meetings/tests/phase7_goldens.rs` has two normal replay tests
(`mail_central_golden`, `mail_migration_golden`) and one ignored regeneration
helper (`regenerate_phase7_goldens`). Normal tests only read committed fixtures
and goldens; no Python, network, LibreOffice, legacy state or temp-path leaks
are involved. Commands and normalization/regeneration notes are documented in
`fixtures/mirko/goldens/README.md`, `fixtures/mirko/README.md` and
`fixtures/mirko/phase7/README.md`.

| Fixture/golden | Inputs and provenance | Pinned contents / test |
| --- | --- | --- |
| `fixtures/mirko/goldens/phase7/mail_central.golden.json` | Replay of `fixtures/mail/sources.json` named corpus (`shared-eml`, `shared-mbox`, `shared-thunderbird`) through S7-15 sources, S7-16 durable cursors, S7-17 central ingestion, S7-18 service, S7-21 session consumer with a deterministic store-backed fake client; `fixtures/mirko/phase7/metadata/mail_selection_cases.json` | Initial cycle (21 examined, 20 new, 1 raw-dedup, 21 occurrences, 24 tags, 1 recovered; source-name order), all-parsable retained central messages with raw/body SHA-256 blobs, tags and occurrences, source-file cursor rows (host inode/mtime omitted), unchanged idempotent rescan, health/storage/blob verification, all six first-tag vs any-tag occurrence query cases, source-selection metadata cases, and five consumer scenarios (default all first-detected backfill + idempotent rerun, explicit selection, selection-change reset/backfill, any-detected backfill, mode-switch reset/backfill) with persisted cursor state and session email rows. Replayed by `phase7_goldens::mail_central_golden`. |
| `fixtures/mirko/goldens/phase7/mail_migration.golden.json` | Replay of `fixtures/mirko/phase7/configs/*.json` and `metadata/{migration_cases,sessions,mail_selection_cases}.json` through S7-15 legacy migration helpers at fixed `2026-10-12T10:00:00Z` | Deterministic legacy source names (`legacy-<key>-<8hex>`), kinds/paths, loaded/raw helper parity, stored source rows, exact warnings (missing host path, ignored counterpart field, config unknown-key warnings), `mail_sources` after apply, repeat idempotence, reuse across session keys, verbatim unknown-key pointer preservation, session metadata replay and all source-selection cases. Replayed by `phase7_goldens::mail_migration_golden`. |

Normalization: fixed injected clocks (`2026-10-12T08:00:00Z`,
`09:00:00Z`, `10:00:00Z`, consumer `2026-10-16T12:00:00.000000Z`, migration
metadata clock), checkout-absolute mailbox paths normalized to
`fixtures/mail/...`, temporary store dir normalized to `<mail_store>`, S7-15
configuration fingerprint recomputed over normalized paths, source-file
`inode`/`mtime_ns` omitted, deterministic message/occurrence/tag sequence
ordering retained, fake `/srv/glue-fixtures` paths kept verbatim as fixture
constants. Existing `phase7_fixtures.rs` (4 tests), `fixtures.rs` and
`phase6_goldens.rs` continue to pass without altering the committed mail
corpus.

## Phase 7 PARITY row coverage

| PARITY.md feature | Acceptance | Automated tests / fixtures / process tests / benchmark / docs | Task commits / notes |
| --- | --- | --- | --- |
| Multi-session Hub admin: create/edit/delete/purge, credentials reset, share link; no session in Nix config | I-SUPERVISOR, I-AUTH, M | `crates/glue-meetings/tests/supervisor_registry.rs` (16 tests), `supervisor_runtime.rs` (14), `supervisor_trash.rs` (13), `supervisor_config_gen.rs` (7), `supervisor_credentials.rs` (9); `crates/glue-web/tests/meetings_api.rs` (10: create OTP once/no-store/no-secret leaks, edit immutable fields, reset restarts, lifecycle/retry, delete/purge exact slug, triggers, bounded errors), `hub_mirko.rs` (8: operator auth/status/list/detail, OTP once, edit/lifecycle/reset/delete/purge flow, CSRF, JSON proxy, escaping, unavailable peer), `session_auth.rs` (5); `crates/glue-cli/tests/meeting_cli.rs` (5 admin CLI route/OTP/error/usage/config tests); `crates/glue-cli/tests/supervisor_process.rs` (3 real process tests: create/gateway/login/path-cookie/reset/lifecycle/delete/purge, crash backoff, supervisor restart adoption); `nix/module.nix` has no per-session config, only supervisor/Hub options; `phase7_goldens::mail_migration_golden` pins session metadata. | S7-01 `ff9635b`, S7-03 `9544318`, S7-07 `19515d4`, S7-08 `f76df4e`, S7-09 `85e09ac`, S7-10 `de6661f`, S7-11 `a6821a7`, S7-23 `cc0dadf`, S7-27 `01358a1`, S7-29. **M browser/manual share workflow not run** (see manual section). |
| Per-session process lifecycle, crash restart, supervisor-only restart adoption/reconcile, logs | I-SUPERVISOR | `crates/glue-meetings/tests/supervisor_lifecycle.rs` (25 tests: spawn/fixed argv/logs, health/identity, bounded exponential backoff/max attempts, config-error failed state without loop, PID starttime/boot identity adoption, stale sockets, TERM→KILL stop, restart, per-session locks, bounded UTF-8 log tails, reconcile mixed sessions); `supervisor_runtime.rs` (`startup_reconcile_supervises_crash_backoff_and_adopts_live_process`, lifecycle/trigger tests); `crates/glue-cli/tests/supervisor_process.rs::supervisor_process_crash_restart_is_bounded_and_secret_free`, `supervisor_restart_adopts_running_session_and_gateway_keeps_working`; `supervisor_triggers_process.rs::supervisor_triggers_session_operations_and_gateway_blocks_internal_paths`; `processes.rs::supervisor_without_public_listener_runs_internal_only`. | S7-01 `ff9635b`, S7-03 `9544318`, S7-06 `b8b95e1`, S7-08 `f76df4e`, S7-11 `a6821a7`, S7-27 `01358a1`, integration fix `7b4e570`. Real NixOS/systemd `KillMode=process` staging and adoption remain manual/unrun. |
| Public dynamic path gateway, SSE streaming, unknown slug 404, path-scoped auth cookie | I-GATEWAY, I-AUTH | `crates/glue-web/tests/gateway.rs` (11 proxy engine tests incl. SSE immediate flush/connection-close/real axum-hyper half-close regression, prefix traversal rejection, limits/concurrency, client-disconnect abort); `supervisor_gateway.rs` (7 router tests: slug routing/prefix strip/headers/body, SSE no-buffer, generic 404 for reserved/invalid/inactive/unknown slugs with no leaks, generic upstream errors/body limit, login cookie end-to-end, role separation); `session_auth.rs` (5: generated hash auth, legacy fallback/precedence, path-scoped cookies isolating two sessions, prefix links/redirect/export, reset invalidation); `session_openapi_prefix.rs` (1); `supervisor_process.rs` (path cookie/gateway/login/CSRF, adoption, crash), `supervisor_triggers_process.rs` (gateway blocks proxied `/internal`). | S7-01 `ff9635b`, S7-04 `1376bbe`, S7-05 `a382407`, S7-09 `85e09ac`, S7-11 `a6821a7`, S7-12 `251e78b`, S7-13 `7553070`, S7-25 `c89b853`, S7-27 `01358a1`, SSE fix `cf3db85`, integration fix `7b4e570`. |
| Shared named mail sources, reload, all-parsable central retention, per-source cursors, tag index, session backfill/first-tag matching | G-MAIL, I-MAIL | `crates/glue-meetings/tests/mail_store.rs` (11), `mail_sources.rs` (10: CRUD/validation, reload revision, selection, legacy migration/idempotence/reuse/unknown keys/folder persistence), `mail_durable_cursors.rs` (7: mbox/EML/Thunderbird append/truncate/rotate/prefix/delete/oversize atomic cursors), `mail_central_ingest.rs` (9: all-parsable retention, tags/threads/blobs/occurrences, cross-source raw dedup, idempotent replay, incremental/rotation/missing health, oversize diagnostics, rollback/orphan audit), `mail_service.rs` (13: reload cache/cycle/disabled/named scan/health/verify/worker/explicit prune), `mail_consumer.rs` (7: first-tag vs any-tag, all tags indexed/untagged excluded, backfill/occurrence dedup/portable blobs, selection errors/enabled changes, cursor reopen/malformed/fetch failure, runtime wiring, Unix client), `mail_session_settings.rs` (3); `crates/glue-web/tests/meetings_mail_api.rs` (6: role wiring, worker not auto-start, source CRUD, reload/scan/files/append, verify/blob streaming, prune confirmation), `central_mail_occurrences_api.rs` (4: first_only vs any pagination/no raw bytes/validation/role/session client), `hub_mail.rs` (7), `session_mail_settings.rs` (6: read-only global sources/selection/cursor/backfill UI/API/prefix); `crates/glue-cli/tests/meeting_mail_cli.rs` (6); `crates/glue-cli/tests/supervisor_mail_process.rs` (3 real process tests: fixture sources reload/scan/append/disable/edit/delete/retention/CLI, session backfill/first-tag/selection/cursor/portable blobs/idempotence/purge central retention, legacy mbox/eml/unknown-key migration then scan/backfill/purge retention); `phase7_fixtures.rs` (4); `phase7_goldens::mail_central_golden` and `mail_migration_golden`; `fixtures/mail/*` and `fixtures/mirko/phase7/*`. | S7-02 `7ce41d5`, S7-14 `0449281`, S7-15 `677cb81`, S7-16 `96c05b7`, S7-17 `eb217d2`, S7-18 `19d9db9`, S7-19 `9d47c0d`, S7-20 `54186c7`, S7-21 `13aea55`, S7-22 `140ba4b`, S7-24 `6dba6da`, S7-28 `6ecdd65`, S7-29. |
| Generic group/tag/TDoc policy templates SA3 (certified), SA2 lexical fixture, SA1 when fixture exists | P, G-MIRKO | Phase 6 `policy.rs` (19), `fixtures.rs::policy_cases_replay_against_sa3_and_sa2_policies`, `phase6_goldens::policy_equivalence_golden`; Phase 7 `mail_subject.rs` tag extraction/all-tag indexing/first-tag compatibility, `phase7_fixtures.rs` session metadata/selection/tag matching, `phase7_goldens` first-tag/any-tag and selection replay. | S6-01 `da61cb5`, S6-05 `dd9a545`, S6-35; Phase 7 S7-02 `7ce41d5`, S7-17 `eb217d2`, S7-21 `13aea55`, S7-29. SA3 certified; SA2 lexical-only; SA1 named uncertified template pending real fixtures (unchanged from Phase 6). |
| New Hub CLI `glue meeting create/...` backed by supervisor API | I-SUPERVISOR | `crates/glue-cli/tests/meeting_cli.rs` (5 tests: exact routes/output, create/edit/reset/lifecycle/delete/purge/triggers, bounded errors/no body dumps, config/socket resolution and session entry dispatch, local usage errors never contact supervisor); `crates/glue-cli/tests/meeting_mail_cli.rs` (6 mail CLI tests); unit `meeting_cli::tests` in `glue-cli` (body shapes, argument validation, bounded errors/timeouts); `session_cli.rs` (3 preserved session process entry tests); `session_entry.rs` (4 preflight tests). | S7-11 `a6821a7`, S7-23 `cc0dadf`, S7-24 `6dba6da`, S7-27 `01358a1`. |
| Prefix-aware OpenAPI for Mirko sessions, SA3/MCP contract consistency, typed API/SSE | I-OPENAPI, I-MIRKO | `crates/glue-web/tests/openapi_verification.rs` (3: SA3 OpenAPI/x-mcp-tools consistency, session OpenAPI prefix-aware/valid/routes, strict gateway metadata normalization), `session_openapi_prefix.rs` (1: public URL resolution/auth/prefix), `session_api.rs` (7 passed + 1 ignored: deterministic OpenAPI golden + mail settings/backfill paths/schemas, typed reads/mutations/SSE), `crates/glue-web/tests/sa3_api.rs` (11 passed + 1 ignored SA3 golden), `fixtures/mirko/goldens/session_openapi.json`, `fixtures/sa3/openapi.golden.json`; `glue-web::openapi` unit tests. | S6-30 `bde7ce6`, S7-12 `251e78b`, S7-13 `7553070`, S7-22 `140ba4b`, S7-25 `c89b853`, S7-29 (phase7 goldens unaffected). OpenAPI servers resolve under session prefix, carry `x-gateway-prefix`/`x-session-auth`/cookie metadata, cache keyed by prefix+cookie, no absolute URLs. |
| Shared-mail Hub operator UI/API and session mail settings/UI | I-MAIL, I-AUTH, M | `hub_mail.rs` (7), `hub_mirko.rs` (8), `session_mail_settings.rs` (6), `meetings_mail_api.rs` (6), `session_auth.rs` (5), `meeting_mail_cli.rs` (6); process tests `supervisor_mail_process.rs` (3) and `supervisor_process.rs` (3). | S7-10 `de6661f`, S7-12 `251e78b`, S7-19 `9d47c0d`, S7-20 `54186c7`, S7-22 `140ba4b`, S7-24 `6dba6da`, S7-28 `6ecdd65`. **M browser/visual/accessibility checks not run.** |
| NixOS supervisor/Hub config generation, hardening, session survival, mail scan timer, flake checks | M-nix, I-SUPERVISOR | `nix/module.nix` supervisor/Hub options + generated `[meetings]` TOML, dirs/tmpfiles/ReadWritePaths, Hub auto peer supervisor + `mirkoPublicUrl`, `KillMode = "process"`, mail scan oneshot service/timer (`curl` internal `/internal/v1/meetings/mail/scan`), module assertions; `flake.nix` `module-eval` fixture assertions; offline checks recorded in gate evidence below; `crates/glue-cli/tests/processes.rs` role process checks. | S7-01 `ff9635b`, S7-11 `a6821a7`, S7-19 `9d47c0d`, S7-26 `7a8c20e`, S7-29 docs. No per-session Nix config; no NixOS staging/systemd run performed. |
| Multi-session memory benchmark (supervisor + gateway + mail + sessions) | B | `crates/glue-cli/examples/meetings_memory_bench.rs`; offline test `crates/glue-cli/tests/meetings_memory_bench.rs` (2 tests: RSS parser, reduced offline benchmark with counts/idempotence/runaway guard); benchmark section above with S7-30 release output (peak 9.63 MiB; supervisor/gateway/mail 9.42 MiB) and this task rerun (peak 9.43 MiB; supervisor/gateway/mail 9.27 MiB), `benchmark_ok=true` and in-process caveats. | S7-30 `b2ee26c` / `0063749`, S7-29 rerun. In-process RSS only, not multi-process/systemd cgroup measurement. |
| Phase 7 golden replay coverage (new acceptance evidence) | G-MAIL, G-MIRKO, I-MAIL | `crates/glue-meetings/tests/phase7_goldens.rs` (2 normal + 1 ignored), `fixtures/mirko/goldens/phase7/mail_central.golden.json`, `mail_migration.golden.json`; `phase7_fixtures.rs` (4); existing `phase6_goldens.rs` (5 + 1 ignored) retained. | S7-02 `7ce41d5`, S7-15 `677cb81`, S7-17 `eb217d2`, S7-21 `13aea55`, S7-28 `6ecdd65`, S7-29. |

Acceptance-id index for Phase 7 rows: **I-SUPERVISOR** — supervisor registry/
runtime/lifecycle/trash/config-gen tests, internal API, Hub admin, CLI, Nix
module-eval and process tests above; **I-GATEWAY** — `gateway.rs`,
`supervisor_gateway.rs`, `supervisor_process.rs`, `supervisor_triggers_process.rs`;
**I-MAIL** — all `mail_*` tests, `meetings_mail_api.rs`,
`central_mail_occurrences_api.rs`, `hub_mail.rs`, `session_mail_settings.rs`,
`meeting_mail_cli.rs`, `supervisor_mail_process.rs`, `phase7_goldens.rs`;
**I-AUTH** — `supervisor_credentials.rs`, `session_auth.rs`,
`session_routes.rs`, `session_api.rs`, `hub_mirko.rs`, `hub_mail.rs`,
`meetings_api.rs`; **I-OPENAPI** — `openapi_verification.rs`,
`session_openapi_prefix.rs`, `session_api.rs::openapi_document_is_deterministic_and_complete`,
`sa3_api.rs` golden; **G-MAIL** — `phase7_goldens::mail_central_golden`,
`mail_migration_golden`, `phase7_fixtures.rs`, retained
`phase6_goldens::mail_ingest_local_subset_golden`; **G-MIRKO** —
`phase7_goldens::mail_migration_golden`, retained `phase6_goldens.rs` and
policy fixtures; **M** — manual browser/visual/accessibility/live/share/
staging gates listed below are **not run** (automated UI/SSR tests only);
**B** — `meetings_memory_bench` release/offline tests and benchmark section.

## Phase 7 behavior, assumptions, deviations and limitations

- **Supervisor registry/lifecycle/adoption/backoff/logs:** the supervisor
  registry DB stores session identity/slug/folder/socket/state/desired state/
  PID/process start ID/timestamps/restart count/next-restart/display/tags/
  bounded log tail and events; credential hashes live in a separate registry
  table and never appear in session records, summaries, API payloads, events,
  logs or the portable folder. Process identity is verified with `/proc` PID +
  starttime + boot ID before signalling/adoption; supervisor restart reconciles
  and adopts healthy matching processes, restarts missing/crashed sessions with
  bounded exponential backoff/max attempts, cleans stale sockets and marks
  configuration/preflight errors as visible failed state without a restart
  loop. Session logs/tails are bounded and UTF-8-safe. The supervisor process
  uses fixed argv (`glue meeting --session <id> --config <path>`), never a
  shell, and spawns one process per registered session under the supervisor OS
  user (isolation is per process/SQLite DB/folder/credential, not per Unix
  account). The supervisor serve loop reconciles at startup and supervises on
  the configured interval; no background thread is hidden inside the runtime
  facade itself.
- **Generated runtime configs and credentials:** generated session runtime TOML
  files live under `<state_dir>/run/sessions/<slug>.toml` (parallel to session
  sockets), are written atomically with mode `0600`, are validated through
  `Config::from_toml_str`, and embed the registry credential hash only in the
  supervisor-owned runtime file (never in portable `meeting.json`, logs, errors
  or `Debug`). Passwords use PBKDF2-HMAC-SHA256 with versioned format
  `pbkdf2-sha256$iterations$salt$digest`, default 210,000 iterations, 16-byte
  OS salt and a redacted 24-character one-time password (~140 bits from a
  57-symbol unambiguous alphabet). There is **no zeroization** of in-memory
  password buffers and **no login rate limiting/lockout**; these remain
  documented limitations. Credential reset rotates the hash and restarts a
  running session; the old password and cookies are invalidated (tests cover
  this). Legacy `[auth]` fallback remains available for direct/session runner
  compatibility, with precedence/malformed/missing fail-closed tests.
- **Session admin triggers and internal route boundary:** supervisor triggers
  call the session's internal Unix socket
  `/internal/v1/supervisor/{sync,finalize,fetch,export}` via
  `UnixSessionAdminClient` (bounded fixed paths, no plaintext session password
  needed; `fetch` maps to the session `sync_now`/sync-fetch cycle, `sync` also
  runs the sync cycle, `finalize` finalizes and `export` writes Markdown).
  Public gateway/proxy requests to `/internal` paths are blocked/rejected
  (integration fix `7b4e570`) so internal endpoints stay socket-bound. The
  public gateway router routes `/{slug}` / `/{slug}/` / `/{slug}/*rest`, strips
  the slug prefix, validates encoded/traversal paths and reserved slugs, returns
  a generic 404 for unknown/inactive/invalid/reserved slugs without revealing
  other sessions, maps upstream failures to generic bounded errors, strips
  hop-by-hop headers, preserves multiple `Set-Cookie` headers and streams
  responses/SSE without buffering. Gateway SSE pass-through was fixed in
  `cf3db85` (keep the upstream write half open for streaming responses; added a
  real axum/hyper regression test).
- **Hub admin, session mail settings and prefix-aware web/OpenAPI:** the Hub
  operator UI/API requires operator auth/CSRF, lists session status/logs,
  creates sessions showing the one-time password once with `no-store` and no
  URL/log leakage, edits mutable fields (display/colors/FTP/HTTPS/poll/lazy
  draft/settings) while rejecting immutable id/slug/tags/folder, resets
  credentials, triggers sync/finalize/fetch/export, stops/starts/restarts/
  retries, deletes to trash and purges only with exact-slug confirmation
  (local precheck + supervisor forwarding), and degrades to friendly
  unavailable errors when the supervisor peer is missing/unreachable/stopped.
  Session shared-mail settings expose read-only global source metadata
  (enabled/healthy/scan state), the session's `mail_sources` selection
  checkboxes (empty = default all enabled), durable cursor/backfill status and
  a backfill trigger; colleagues/session owners cannot edit global sources.
  Session auth sets HttpOnly session cookies scoped to `/<slug>` (or `/` for
  root runner), SSR links/forms/assets/redirects/export links and OpenAPI
  servers/metadata/path resolution are prefix-aware, login next-path/open-redirect
  validation is hardened, and credential reset invalidates old cookies. The
  session OpenAPI document is generated with relative servers resolved under
  the prefix and cache keyed by prefix+cookie; SA3 `x-mcp-tools` derives from
  real MCP tool definitions. `fixtures/mirko/goldens/session_openapi.json` and
  `fixtures/sa3/openapi.golden.json` pin the contracts (normalized only for
  documented version/prefix fields).
- **Trash/purge and central mail retention:** deletion stops the session and
  atomically renames the folder to a timestamped trash path under the trash
  root, records trash state and emits an event; purge requires trashed state
  plus exact-slug confirmation, rejects symlink/outside/special paths, unlinks
  internal symlinks without following them, cascades registry credential rows,
  warns on a missing trash folder and keeps central/sibling directories
  untouched. **No cross-device copy** is implemented: a trash rename crossing
  filesystems returns a typed error and rolls back (deployment must keep
  sessions/trash on the same filesystem). Deleting/purging a session never
  deletes central mail messages, tags, occurrences, blobs or source configs;
  removing a source config also retains central mail and cursor rows (changing
  kind/path clears that source's cursor rows). The Nix module/config keeps
  sessions and trash under the same supervisor state layout.
- **Central shared mail sources, cursors, tags and selection:** named sources
  (`mbox`, `eml`, `thunderbird`) are operator-managed read-only local mailbox
  paths validated lexically (absolute, no control chars, normalized, bounded,
  duplicate names/paths rejected, paths not required to exist at add time;
  scan health reports missing/unreadable paths). Source reload computes a
  deterministic configuration fingerprint; edits/enable/disable/add/remove are
  picked up on reload/cycle; removing retains central data/cursors, changing
  kind/path clears that source's cursors. Ingestion parses each source once,
  retains **all parsable messages** (including untagged, foreign-tag and
  recovered malformed messages; reader oversize/unparsable diagnostics are
  bounded and recorded rather than silently infinite), indexes every detected
  subject tag in ordinal order with first flag, deduplicates raw MIME/body
  blobs content-addressed while preserving per-source occurrences, and commits
  messages/tags/occurrences plus per-file cursors atomically (blobs before DB).
  Durable per-file cursors handle mbox append/partial trailing messages/
  truncation/rotation/prefix changes, EML tree adds/changes/deletes and
  Thunderbird `.sbd` recursion while ignoring `.msf`. Default retention is
  **indefinite**; pruning is only an explicit confirmed operator action
  (dry-run or real, by `ingested_at` cutoff, cascading tags/occurrences/blobs
  and safe orphan blob GC, retaining sources/cursors; invalid timestamps
  retained). Health/storage reports counts/bytes and metadata blob audit;
  `verify-storage` performs an explicit full digest audit. Sessions default to
  all enabled sources, explicit selections must name enabled existing sources
  with no duplicates and preserve configured order; changing selection or tag
  match mode resets durable cursors and backfills from occurrence 0 without
  rescanning central mailboxes. Initial matching is **first-detected subject
  tag compatibility** while every tag is indexed; explicit `AnyDetected` mode
  matches any accepted tag and backfills without rescanning. Untagged mail never
  enters a session; duplicate Message-IDs are skipped in the session while
  central occurrences remain. Session portable blobs hold raw/body copies.
  **Cursor source-filter caveat:** the central store tag query has no source
  filter, so the internal occurrences API with `source=<name>` scans bounded
  tag pages (1000-row pages) and filters client-side to keep `next_after`/
  `has_more` exact; this is correct but can read more rows for sparse source
  filters on very large central stores. Session consumers currently query
  without the optional source filter and filter selected sources per
  occurrence in the consumer loop.
- **Legacy mail migration:** legacy per-session `mail` blocks (`mbox.path` or
  `eml.eml_dir`) migrate deterministically to
  `legacy-<sanitized-session-key>-<first 8 hex sha256(kind NUL path)>`, reusing
  an existing same-kind/same-path source (even under another name, warning if
  disabled), preserving unknown keys and the legacy block verbatim, updating
  `mail_sources` atomically with rollback on failure, warning on missing host
  paths and ignored counterpart fields, and staying idempotent on repeat. Raw
  JSON and loaded-config entry points agree; folder migration persists through
  `MeetingFolder::update_config` mode `0600`. No central mail is deleted by
  migration or removal.
- **NixOS module scope:** the module generates supervisor/Hub role configs and
  `[meetings]` paths/limits/backoff/mail interval/gateway request limit,
  creates state/session/mail/registry/trash/logs/locks/run directories via
  tmpfiles/ReadWritePaths, auto-wires the Hub peer to the supervisor internal
  listener when both roles are enabled (explicit peer override preserved),
  validates `mirkoPublicUrl`, and sets `KillMode = "process"` on the supervisor
  service so session child processes survive supervisor stop/restart for
  adoption. The mail scan oneshot service calls the supervisor internal
  `/internal/v1/meetings/mail/scan` endpoint via `curl` over the Unix socket;
  the timer defaults to every five minutes (`*:0/5`, persistent, 30s
  randomized delay), aligned with `mailScanIntervalSecs = 300`. There are **no
  per-session Nix units/configs** and no per-session cgroup delegation:
  supervisor global limits/max-sessions are options, while systemd
  MemoryMax/cgroup limits remain deployment settings not delegated per session.
- **Memory benchmark (`B`) results/caveats:** S7-30 measured release peak
  `9.63 MiB` overall (`supervisor/gateway/mail` phase `9.42 MiB`, baseline
  `4.33 MiB`) on the synthetic 12-session/320-message/6-session-runtime
  workload, all target booleans true; this task's rerun measured peak `9.43
  MiB` (`supervisor/gateway/mail` `9.27 MiB`, baseline `4.17 MiB`) with
  `benchmark_ok=true` and identical deterministic counts. **Caveat:** all
  components and the harness share one in-process measurement
  (`/proc/self/status` `VmRSS`/`VmHWM`), not per-role/per-session multi-process
  RSS or systemd cgroup limits; the dataset is synthetic and small, not
  production mailbox/folder/reference-load evidence; timings are informational
  and not CI thresholds.
- **OpenAPI/API compatibility retained:** Phase 6 legacy `/api/...` routes and
  `/api/v1` typed routes remain; Phase 7 adds `/api/v1/mail/settings` GET/PUT,
  `/api/v1/mail/backfill` POST, internal supervisor mail/session-admin APIs and
  prefix-aware OpenAPI metadata without absolute URLs. Session auth remains
  fail-closed when no credential is configured.

## Phase 7 verification gate evidence

Commands run in `/tmp/opencode/wt-s7-29` on 2026-12-23 with
`source /tmp/opencode/rust-env.sh` and
`CARGO_TARGET_DIR=/tmp/opencode/target-s7-29` (S7-GATE final rerun by the
orchestrator is still pending):

- `cargo fmt --check` — **passed** (after `cargo fmt`).
- `cargo test -p glue-meetings --test phase7_goldens` — **passed**: 2 passed,
  0 failed, 1 ignored (`regenerate_phase7_goldens`); the ignored helper authored
  the two committed Phase 7 goldens and normal replay matches exactly.
- `cargo test -p glue-meetings` — **passed**: 578 passed, 0 failed, 3 ignored
  (includes `phase7_goldens` 2/1, `phase7_fixtures` 4, `fixtures` 9/1,
  `phase6_goldens` 5/1, all supervisor/mail unit/integration tests).
- `cargo test -p glue-cli` — **passed**: 87 passed, 0 failed, 0 ignored
  (includes process tests `supervisor_process` 3, `supervisor_mail_process` 3,
  `supervisor_triggers_process` 1, `processes` 7, `meeting_cli` 5,
  `meeting_mail_cli` 6, `meetings_memory_bench` 2, `session_cli` 3,
  `session_entry` 4).
- `cargo test -p glue-web` — **passed**: 195 passed, 0 failed, 2 ignored
  (`session_api` 7 passed/1 ignored, `sa3_api` 11 passed/1 ignored; Phase 7
  suites `supervisor_gateway` 7, `gateway` 11, `session_auth` 5,
  `session_mail_settings` 6, `hub_mirko` 8, `hub_mail` 7, `meetings_api` 10,
  `meetings_mail_api` 6, `central_mail_occurrences_api` 4,
  `openapi_verification` 3, `session_openapi_prefix` 1).
- `cargo test --workspace` — **passed**: 1861 passed, 0 failed, 13 ignored
  (183 test/doc-test binaries; includes all workspace crates and goldens).
- `cargo clippy -p glue-meetings -p glue-web -p glue-cli --all-targets -- -D warnings`
  — **passed**; `cargo clippy --workspace --all-targets -- -D warnings` also
  **passed**.
- `cd web && npm run typecheck && npm test && npm run build` (temporary
  `node_modules` symlink to existing workspace dependencies, removed
  afterwards; no lockfile/dependency change) — **passed**: typecheck clean,
  43 frontend tests passed (14 suites, 0 failures, including 20 Mirko tests),
  build emitted `web/dist/app.js` (106130 bytes) and `web/dist/app.css`
  (21287 bytes) with no unintended asset diff.
- `nix flake check --offline --no-build --print-build-logs` — **passed** (`all
  checks passed!`; incompatible `aarch64-linux` omitted as expected).
- `nix build .#checks.x86_64-linux.module-eval --offline --print-out-paths --no-link`
  — **passed** (output
  `/nix/store/dy91jl1rf0ysdhgrisr1545d6vliax56-glue-module-eval`).
- `nixfmt --check nix/module.nix flake.nix` (via nix store `nixfmt-1.5.0`;
  `nixfmt` is not on `PATH`) — **passed**. Full offline `nix flake check` build
  (building `glue` and running the release workspace suite) was recorded
  passing by S7-26 (`7a8c20e`); this task ran the offline no-build flake check
  and module-eval build above.
- `cargo run --release -p glue-cli --example meetings_memory_bench` —
  **passed**: `benchmark_ok=true`, release peak `9.43 MiB` overall
  (`supervisor/gateway/mail` `9.27 MiB`, baseline `4.17 MiB`), all target
  booleans true (see benchmark caveats above; S7-30 recorded `9.63`/`9.42`).
- Golden regression set: `phase7_goldens` 2 passed/1 ignored, `phase6_goldens`
  5 passed/1 ignored, `session_api` OpenAPI 7 passed/1 ignored, `sa3_api`
  OpenAPI 11 passed/1 ignored, `phase7_fixtures` 4 passed, `fixtures` 9
  passed/1 ignored; committed goldens match and no fixture was rewritten by
  normal tests.

S7-GATE final rerun (orchestrator, 2026-12-23) on the integrated tree:
`cargo fmt --check` passed; `cargo test --workspace` passed (1861 passed,
0 failed, 13 ignored); `cargo clippy --workspace --all-targets -- -D warnings`
passed; `cargo test -p glue-meetings --test phase7_goldens` passed (2 passed,
1 ignored); web `npm run typecheck`, `npm test` (43 passed), `npm run build`
passed; offline `nix flake check --offline --no-build`,
`nix build .#checks.x86_64-linux.module-eval --offline --no-link` and
`nix fmt -- --check nix/module.nix flake.nix` passed; release benchmark
evidence remains `benchmark_ok=true` (peak 9.43–9.63 MiB; in-process caveat).
The full offline Nix package build was not rerun in S7-GATE (offline no-build
flake check, module-eval build and nixfmt passed; the earlier S6-35 full flake
check passed before Phase 7). The manual/unrun gates listed below remain
explicit and were not performed in this offline environment.

## Phase 7 manual / unrun verification (not automated)

These checks were **not run** in this offline environment; no legacy
repository/state was modified and no external service or secret was accessed.
They remain required before production cutover/acceptance:

- **Live 3GPP/ETSI/BSI/portal/FTP/SMTP/mailbox sources: NOT RUN.** No network
  access to `ftp.3gpp.org`, ETSI/BSI/portal sources, real local mailbox folders,
  real migrated state copies or SMTP delivery occurred. All Phase 7 tests use
  synthetic fixtures/temporary stores/fake Unix sockets/process-local
  supervisor-session pairs. Real mailbox shapes/permissions/large mailboxes,
  live archive transport and SMTP digest delivery remain manual gates.
- **Real migrated state copies: NOT RUN.** No legacy Mirko meeting folder,
  `meeting.json`, `mirko.sqlite`, legacy mailbox path, real supervisor
  registry/trash directory or production state directory was copied, migrated,
  opened or purged. Phase 6 `M` on a real folder copy and Phase 8 migration/
  cutover/rollback rehearsal are still not run.
- **Browser/visual/accessibility/share workflow: NOT RUN.** SSR/HTML/escaping/
  auth/CSRF/prefix/TS helper tests and the web build pass, but no real browser
  session was driven for the Hub session admin UI, one-time password/share-link
  display, session mail settings/backfill UI, interactive lineage graph, visual
  layout or screen-reader/accessibility walkthrough. The manual "operator
  creates two isolated sessions, shares a link/credential, routes a shared
  mailbox" workflow is covered only by automated local process tests
  (`supervisor_process.rs`, `supervisor_mail_process.rs`).
- **Caddy/TLS/vhosts/path routing: NOT RUN.** No Caddy config, TLS certificate,
  `mirko.b3lo.de` vhost, outer basic auth or real proxy path was exercised.
  Prefix stripping/gateway routing/auth cookies are tested against local
  listeners/Unix sockets only.
- **NixOS/systemd staging: NOT RUN.** Offline flake/module-eval/nixfmt and
  local process tests pass, but no NixOS host, systemd unit activation,
  `KillMode=process` supervisor restart/adoption, mail-scan timer execution,
  socket permissions/ownership, multi-process session isolation or resource
  limit was observed on a real system. Real systemd cgroup/memory limits and
  deployment host layout remain staging checks.
- **Production load/RSS and multi-process memory: NOT RUN.** Only synthetic
  in-process release/offline benchmarks exist (see caveats); no production
  mailbox volume, many-session load, multi-process RSS or cgroup memory
  measurement was performed.
- **Phase 8 migration/cutover/rollback: NOT RUN.** No old service was stopped,
  no real role state was migrated/cut over, and no rollback rehearsal was
  executed. Old state directories remain untouched.
- **Phase 6 manual gates remain unrun:** real Mirko folder copy `M`, live
  network archive/lftp decision `M-network`, browser visual check `M-web`.

## Notes for S7-GATE

- Stage the new `fixtures/mirko/goldens/phase7/` files and
  `crates/glue-meetings/tests/phase7_goldens.rs` before any full offline Nix
  flake build so the flake Git source includes them.
- Re-run the full exit gate commands (fmt, workspace tests/clippy, web
  typecheck/test/build, full offline Nix flake/module-eval/nixfmt, process
  tests, release benchmark, phase7 goldens) on the integrated tree and update
  `IMPLEMENTATION_LOG.md` S7-29/S7-GATE status/commit IDs; this task's
  verification summary above is the pre-gate evidence from `task/S7-29`.
- Keep all manual/unrun gates above explicit; passing automated tests does not
  claim live network, real migrated state, browser/accessibility, Caddy/TLS,
  NixOS staging, SMTP or production load evidence.
- Normal golden tests never regenerate files; any intentional behavior/fixture
  change requires the ignored `regenerate_phase7_goldens` helper and review of
  `git diff -- fixtures/mirko/goldens/phase7/` (see golden README).
