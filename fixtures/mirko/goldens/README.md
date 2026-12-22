# Mirko golden outputs (S6-29, S6-35, S7-29)

Committed golden outputs for the Phase 6 and Phase 7 Mirko parity gates
(`G-MIRKO`, `P`, `G-MAIL`, `I-OPENAPI`, `I-MAIL`), generated from the synthetic
`fixtures/mirko/`, `fixtures/mail/` and `fixtures/mirko/phase7/` corpora and
deterministic test-local seeds. All data is fictional; no legacy `mirko.sqlite`,
real `meeting.json`, real mailbox, private path or login-gated content is
committed. Steady-state tests only read these files; no Python, network or
LibreOffice is used.

## Committed goldens

| File | Produced by | Inputs | Contents |
| --- | --- | --- | --- |
| `session_openapi.json` | S6-30 | Deterministic session OpenAPI builder | Compact OpenAPI 3.0.3 document for the Mirko `/api/v1` session API (paths, methods, operationIds, security, schemas, SSE envelope) with `info.version` normalized for comparison in `crates/glue-web/tests/session_api.rs::openapi_document_is_deterministic_and_complete`; regenerated only by ignored `regenerate_openapi_golden`. |
| `phase6/policy_equivalence.golden.json` | `crates/glue-meetings/tests/phase6_goldens.rs::policy_equivalence_golden` | `fixtures/mirko/policy_cases.json` | Serialized SA3 (certified), SA2 (lexical only, uncertified agenda dialect) and SA1 (named uncertified assumption) templates; replay results for all 23 SA3/SA2 lexical/context cases (cross-group, wrong width, prior years, bare contexts, multibyte offsets), 4 tag-detection cases and 4 first-tag/any-tag identity cases. Pins `policy_cases.golden.json` intent as `policy_equivalence.golden.json`. |
| `phase6/migration_legacy.golden.json` | `phase6_goldens::legacy_migration_and_config_golden` | `configs/*.json`, `support::seed_synthetic_meeting` synthetic v7 DB | Normalized/persisted and public (redacted) JSON plus warnings and effective policy for all five legacy v1 configs; full legacy-v7 DB snapshot before/after adoption (fixed legacy `schema_migration` rows, `user_version` 0→7, zero new migrations, identical rows/counts/integrity), read models (TDocs/detail/timeline/mail/lineage/sync status) and deterministic legacy export Markdown. |
| `phase6/lineage_export.golden.json` | `phase6_goldens::export_and_lineage_golden` | Test-local deterministic rich v7 seed + `configs/minimal.json` | Active/inactive/tracked/draft lineage query projections; legacy config filter normalization; three filter cases including default, legacy 5.1/tracked view and show-hidden/inactive branch with exact visible graphs and two layout geometries; export options, relative filename and SHA-256 of both Markdown goldens. |
| `phase6/export_default.golden.md` | `phase6_goldens::regenerate_phase6_goldens` (read by `export_and_lineage_golden`) | Rich synthetic folder/DB, fixed `2026-10-16T15:00:00Z` | Exact default deterministic Markdown export (tracked only, no mail) from S6-25. |
| `phase6/export_all_mail.golden.md` | same | Rich synthetic folder/DB, fixed timestamp | Exact all-TDocs + mail Markdown export including notes, artifacts, timelines, muted/inactive lineage branch and mail links. |
| `phase6/mail_ingest.golden.json` | `phase6_goldens::mail_ingest_local_subset_golden` | `mail/corpus.mbox`, `mail/eml_tree/`, `mail/thunderbird/`, `mail/inventory.json` | Local G-MAIL subset through S6-18 source scan + S6-19 session consumer: result counts/provisional TDocs, stored email rows/tags/threads/mentions/inference, blob digest list and verified portable blob copies, normalized durable cursor state (volatile mtime/dev/inode omitted), FTS hits. Includes corpus under accepted tags `SA3#900`+`SA3#901`, first-tag-only `SA3#900` (later accepted tag skipped) and AnyDetected future-mode comparison, plus EML tree and Thunderbird `.sbd`/`.msf` cases. Central shared mail store is Phase 7 and not claimed. |
| `phase7/mail_central.golden.json` | `phase7_goldens::mail_central_golden` | `fixtures/mail/sources.json` named corpus (`mbox/shared.mbox`, `eml_tree/`, `thunderbird/`), `fixtures/mirko/phase7/metadata/mail_selection_cases.json` | Phase 7 central shared mail replay through S7-15 named sources, S7-17 parse-once ingestion, S7-16 durable per-file cursors, S7-18 central service and S7-21 session consumer with a deterministic store-backed fake client. Pins the initial cycle (21 examined / 20 new / 1 raw-dedup / 21 occurrences / 24 tag rows / 1 recovered), all-parsable retained central messages with raw/body SHA-256 blobs, tags and occurrences, source-file cursors (host inode/mtime omitted), idempotent rescan, health/storage/blob verification, first-tag vs any-tag occurrence queries for all six metadata cases, source-selection metadata cases, and consumer backfill/cursor/selection-change/mode-switch scenarios. |
| `phase7/mail_migration.golden.json` | `phase7_goldens::mail_migration_golden` | `fixtures/mirko/phase7/configs/*.json`, `metadata/{migration_cases,sessions,mail_selection_cases}.json` | Phase 7 S7-15 legacy per-session `mail` migration replay at fixed `2026-10-12T10:00:00Z`: deterministic source names/kinds/paths, missing-host-path and ignored-counterpart warnings, raw/loaded helper parity, stored source rows, `mail_sources` selection update, repeat idempotence/reuse, verbatim unknown-key preservation, plus session metadata and source-selection case replay. |

## Earlier planned names

The S6-05 skeleton planned names `policy_cases.golden.json`,
`config_v1.golden.json`, `agenda_synthetic.golden.json`,
`filename_corpus.golden.json`, `mail_ingest.golden.json`,
`migration_legacy.golden.json` and `lineage_export.golden.json`. S6-35
committed the policy/config/migration/export/lineage/mail outputs under the
names above; agenda HTML, Excel, agenda lineage and filename corpus are pinned
directly by their exact fixture-replay tests (`agenda_html`, `excel`,
`agenda_lineage`, `agenda_ingest`, `filename`, `filename_ingest`) rather than
duplicated into separate JSON snapshots. `agenda_synthetic.golden.json`
content (normalized rows, edges, issues and Excel precedence) is asserted in
those tests and exercised by the benchmark.

## Normalization rules

- Fixed clocks/timestamps only: `2026-10-16T15:00:00Z` for export/lineage
  goldens, `2026-10-16T12:00:00Z` for legacy read models, fixed
  `2026-10-16T12:00:00.000000Z` mail ingest clock, fixed legacy migration
  timestamps. No wall-clock `now`, temp directory names, host paths, process
  IDs or random values. Temporary export paths are normalized to
  folder-relative `exports/...`.
- Synthetic legacy DB preparation fixes SQLite default timestamp columns and
  aligns seeded endpoint identifiers with `configs/minimal.json`; migration
  rows 1..=7 are pinned with fixed `applied_at` and `user_version` reset to 0
  to exercise adoption reconciliation. Only metadata adoption write is
  asserted; all table rows/counts/migration rows remain byte/data identical.
- Legacy single-string lineage filters normalize to one-element arrays;
  unknown config keys are preserved; public JSON removes `source.password`
  and `source.password_env` while persisted/normalized JSON keeps them.
  `meeting_tags` synthesizes `[meeting.id]` when absent.
- Mail cursor state omits host/checkout-dependent `file_id`/`dev`/`inode`/
  `mtime_unix_nanos`; content offsets, sizes, prefix hashes, file hashes,
  message IDs, tags, inference, mentions, provisional TDocs, blob hashes and
  FTS hits stay exact. Portable blob copies are verified by SHA-256 against
  the DB blob table.
- Markdown export files are exact LF UTF-8 bytes; JSON is pretty-printed
  UTF-8 with trailing newline and deterministic key ordering. Review every
  golden diff for private strings, absolute paths, credentials or volatile
  values before committing.
- Phase 7 goldens use fixed injected clocks (`2026-10-12T08:00:00Z` source
  creation, `09:00:00Z` initial central scan, `10:00:00Z` rescan/verification,
  `2026-10-16T12:00:00.000000Z` session consumer, and the migration metadata
  clock `2026-10-12T10:00:00Z`). Checkout-absolute fixture mailbox paths are
  normalized to `fixtures/mail/...`; the temporary central store directory is
  normalized to `<mail_store>`. The S7-15 source configuration fingerprint is
  recomputed over normalized paths with the documented canonical row formula
  (per-source integer `config_revision` values stay exact). Source-file cursor
  rows omit host-dependent `inode`/`mtime_ns` while keeping file key, size,
  prefix hash, complete offset, status, error and timestamps. Central
  message/tag/occurrence sequences and consumer cursor fingerprints remain
  exact because ingestion order is deterministic. Fake `/srv/glue-fixtures`
  paths in migration configs are fixture constants and are kept verbatim.

## Regeneration and review

Normal tests only read committed fixtures/goldens and never rewrite them:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s6-35
cargo test -p glue-meetings --test phase6_goldens
cargo test -p glue-meetings --test phase7_goldens
cargo test -p glue-web --test session_api openapi_document_is_deterministic_and_complete
```

After an intentional reviewed behavior/fixture change, regenerate explicitly
with the ignored helper and inspect the diff:

```sh
cargo test -p glue-meetings --test phase6_goldens regenerate_phase6_goldens -- --ignored
git diff -- fixtures/mirko/goldens/
cargo test -p glue-meetings --test phase6_goldens
```

Phase 7 goldens have their own ignored helper:

```sh
cargo test -p glue-meetings --test phase7_goldens regenerate_phase7_goldens -- --ignored
git diff -- fixtures/mirko/goldens/phase7/
cargo test -p glue-meetings --test phase7_goldens
```

OpenAPI regeneration is separate:
`cargo test -p glue-web --test session_api regenerate_openapi_golden -- --ignored`.
The benchmark `cargo run --release -p glue-meetings --example mirko_bench`
uses its own temporary synthetic dataset and never rewrites goldens.
