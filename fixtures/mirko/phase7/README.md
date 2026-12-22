# Mirko Phase 7 synthetic fixtures (S7-02)

Everything under `fixtures/mirko/phase7/` is **synthetic, fictional data
authored for 3GPP Glue Phase 7 (supervisor, session admin/gateway and shared
mail)**. It contains no real meeting folders, real mailboxes, real credentials,
passwords, secrets, private paths or login-gated content. Meetings use
fictional tags `SA3#900`/`SA3#901`, TDocs use fictional `S3-269xxx` serials,
hosts/domains are `example.invalid`/`test.invalid`, and all
`/srv/glue-fixtures/...` paths are fake host paths that do not need to exist.

The shared mail corpora referenced by these configs and metadata live under
`fixtures/mail/` (see `fixtures/mail/README.md`); the two trees are validated
together by `crates/glue-meetings/tests/phase7_fixtures.rs`.

## Layout

| Path | Purpose | Primary consumers |
| --- | --- | --- |
| `configs/legacy_mail_mbox.json` | Valid legacy v1 `meeting.json` (`SA3#900`) with `mail.kind = "mbox"` and fake path `/srv/glue-fixtures/mail/mbox/shared.mbox`; normal meeting/source/paths/poll/sync/tracked/ui fields and no literal secrets. | S7-15, S7-27, S7-28 |
| `configs/legacy_mail_eml.json` | Legacy v1 config (`SA3#900`) with `mail.kind = "eml"` and fake `eml_dir` `/srv/glue-fixtures/mail/eml_tree`. | S7-15, S7-27, S7-28 |
| `configs/legacy_mail_missing_path.json` | Legacy v1 config (`SA3#900`) whose mbox path points to a synthetic host path that does not exist; migration records the source plus a missing-path warning (scan health reports it later). | S7-15, S7-17, S7-27 |
| `configs/legacy_mail_mixed_fields.json` | Legacy v1 config (`SA3#901`) with mbox `path` plus stray `eml_dir`; parser and migration ignore the counterpart field with deterministic warnings. | S7-15, S7-27 |
| `configs/legacy_no_mail.json` | Valid legacy v1 config with no `mail` block; migration is a no-op with no warnings. | S7-15, S7-27 |
| `configs/legacy_unknown_keys.json` | Legacy v1 config with unknown keys at the root, `meeting` and `mail` levels plus an mbox mail block; unknown keys emit config warnings and must be preserved verbatim on load/migration. | S7-02, S7-15, S7-27 |
| `configs/session_mail_selection.json` | Valid config (`SA3#901`) using the additive root `mail_sources: ["shared-mbox", "shared-eml"]` selection field for session resolution tests. | S7-15, S7-21, S7-27, S7-28 |
| `metadata/migration_cases.json` | Expected legacy migration outcomes for every config above: `legacy_present`, reuse flag, deterministic source names (`legacy-<sanitized-session-key>-<8hex>`), kind/path, exact warnings, config warnings, post-migration `mail_sources` and unknown-key preservation pointers, plus a reuse case. | S7-15, S7-27, S7-28, S7-29 |
| `metadata/sessions.json` | Synthetic session admin/gateway examples (`sa3-900`, `sa3-901`) with `id`/`slug`/`display_name`/`meeting_tags`/`share_path`, linked config fixture and expected selection; no credentials, password hashes or real paths. | S7-03..S7-13, S7-21, S7-27, S7-28, S7-29 |
| `metadata/mail_selection_cases.json` | Source catalog (enabled/disabled), expected S7-15 selection resolution for all-enabled/explicit/disabled/missing/duplicate/invalid cases, config selection expectation, and S7-16/S7-17 tag matching/backfill counts for first-detected compatibility vs any-detected over the shared corpus. | S7-15, S7-16, S7-17, S7-21, S7-28, S7-29, S7-30 |
| `README.md` | This file: fictional-data rules, conventions and validation commands. | S7-02, S7-29, reviewers |

Phase 7 golden snapshots are committed under `fixtures/mirko/goldens/phase7/`
(see `fixtures/mirko/goldens/README.md`): `mail_central.golden.json` and
`mail_migration.golden.json`, replayed by
`crates/glue-meetings/tests/phase7_goldens.rs` (S7-29).

## Conventions and assumptions

- **Legacy config shape:** files are legacy Mirko v1 `meeting.json`
  documents (`schema_version = 1`) parsed by `MeetingConfig::from_json_value`.
  Legacy `mail` blocks only carry `kind` plus `path` (mbox) or `eml_dir` (eml).
  The additive root `mail_sources` field accepts source names matching
  `[A-Za-z0-9_.-]{1,64}` (not reserved); an empty/absent list means all
  currently enabled central sources.
- **Deterministic migration naming:** `derive_legacy_source_name(session_key,
  kind, normalized_path)` yields
  `legacy-<sanitized-lowercase-session-key>-<first 8 hex of sha256(kind NUL path)>`.
  `metadata/migration_cases.json` pins the exact names for the synthetic
  session keys (`sa3-900`, `sa3-901`, `sa3-900`-style slugs, `sa3-unknown`).
  A same-kind/same-path source reused from an earlier migration keeps its
  original name (`reuse_cases`).
- **Missing host paths:** `/srv/glue-fixtures/...` paths are intentionally
  absent; migration validates them lexically, records the source and warns
  that the path does not exist on the host. No fixture test creates files
  there or requires the host to contain `/srv/glue-fixtures`.
- **Warnings:** migration warnings are exact strings documented in
  `migration_cases.json` (ignored counterpart field, missing host path);
  config-parser warnings are matched by substring in
  `expected_config_warnings_contains`.
- **Tag matching:** `mode = "first_detected"` mirrors initial Mirko
  compatibility: a message is accepted only when its first detected subject
  tag is in `accepted_tags`, though every detected tag is indexed.
  `mode = "any_detected"` is the later explicit mode matching any accepted
  tag for backfill without rescanning. Counts are occurrence counts in the
  central store after ingesting all three shared sources in source-name order
  (`shared-eml`, `shared-mbox`, `shared-thunderbird`).
- **Sessions metadata:** `share_path` is the public gateway prefix
  `/<slug>/` (matching `SessionSummary::public_path`). No credential hash,
  password, token or real filesystem path is stored in the fixture.

## Validation

Tests are offline and independent of the current working directory (paths are
resolved from `CARGO_MANIFEST_DIR`); normal tests never rewrite fixtures:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s7-02
cargo test -p glue-meetings --test phase7_fixtures
cargo test -p glue-meetings --test fixtures
cargo test -p glue-meetings --test phase7_goldens
```

The validation test parses every config through `MeetingConfig`, replays
`migrate_legacy_mail_loaded`/`migrate_legacy_mail_raw_json` and
`apply_legacy_migration_to_loaded` against `metadata/migration_cases.json`,
replays session selection and tag matching against a temporary central mail
store, and validates `metadata/sessions.json` with the supervisor models. No
network, Python, LibreOffice or real data is required.

The Phase 7 golden replay test only reads committed fixtures/goldens and
compares normalized JSON exactly; no normal test writes under `fixtures/`.
After an intentional reviewed behavior or fixture change, regenerate the
committed Phase 7 goldens explicitly and inspect the diff:

```sh
cargo test -p glue-meetings --test phase7_goldens regenerate_phase7_goldens -- --ignored
git diff -- fixtures/mirko/goldens/phase7/
cargo test -p glue-meetings --test phase7_goldens
```

Phase 7 golden normalization (fixed clocks, `fixtures/mail/...` path
normalization, recomputed source configuration fingerprint, omitted source-file
`inode`/`mtime_ns`, deterministic row/occurrence ordering) is documented in
`fixtures/mirko/goldens/README.md`.
