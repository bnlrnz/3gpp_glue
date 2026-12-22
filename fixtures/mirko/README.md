# Mirko synthetic fixture corpus (S6-05)

Everything under `fixtures/mirko/` is **synthetic, fictional data authored for
3GPP Glue**. It contains no real meeting folders, saved agenda snapshots, real
mailboxes, real allocation workbooks, real company/delegate/password data,
private paths or login-gated content. Meetings use fictional tags `SA3#900` /
`SA3#901`, TDocs use fictional `S3-269xxx` / `S2-269xxxx` serials, companies
are `Firma Alpha`/`Beta`/`Gamma`/`Delta`, hosts are `*.example.invalid`, and
mail addresses use `example.invalid` / `test.invalid`.

Legacy Mirko code was consulted read-only for shapes and quirk coverage only.
No files were copied from a legacy meeting state or legacy fixture directory.

## Files and intended consumers

| Path | Purpose | Primary consumers |
| --- | --- | --- |
| `policy_cases.json` | 23 SA3/SA2 lexical and context replay cases + 4 tag-detection cases + 4 first-tag/any-tag identity cases. Every expected match pins `raw`, `canonical` and UTF-8 byte `start`/`end`; covers separators, lowercase, prior years, wrong width, malformed, cross-group, bare-number contexts, hint phrases, self-reference and multibyte offsets. | `crates/glue-meetings/tests/fixtures.rs`; S6-01, S6-11, S6-15, S6-17 |
| `configs/minimal.json` | Minimal legacy v1 `meeting.json` (`SA3#900`, fake FTP host, relative remote base path). | S6-02, S6-26, S6-35 |
| `configs/full.json` | Full legacy v1 shape (`SA3#901`) with hours, remote source using `password_env` (no literal secret), fake mail path, relative `paths`, `poll`, `sync`, `tracked_seed`, `ui`. | S6-02, S6-26, S6-35 |
| `configs/legacy_lineage.json` | Legacy single-string `ui.lineage_views[].filters` values (`agenda`, `type`, `state`, `source`, booleans) that migrate to list-valued filters, plus `active_lineage_view`. | S6-02, S6-26, S6-31 |
| `configs/unknown_keys.json` | Unknown keys at root/meeting/source/paths that must be preserved verbatim on load/save. | S6-02, S6-26 |
| `configs/meeting_tags_override.json` | New `meeting.meeting_tags` list (`SA3#901`, `SA3#902`) and a `meeting.policy_override` matching `PolicyOverride` serde (`template: "sa3"` + custom remote layout), with https fake host and `password_env`. | S6-02, S6-26, S6-31, S6-35 |
| `agenda/agenda_synthetic.htm` | Synthetic legacy agenda table (13 aliased header columns, 23 raw rows -> 1 heading row + 22 TDoc rows). Exercises inferred open, revised baseline, merge with baseline + merged_into, ambiguous baseline, missing target, standalone Replaces, missing Replaced-by, LS-in/out unique match and tie, duplicate TDoc, cross-agenda edge, Treated tooltip note, numeric `&#x2011;` U+2011/NBSP cells, `&amp;`, mis-closed `</TH>`, anchors with `docs/S3-269xxx.zip` paths and a `2026-10-16 14h37` timestamp. | S6-11, S6-12, S6-13, S6-35 |
| `agenda/allocation_rows.json` | Synthetic allocation worksheet rows for `allocation_synthetic.xlsx`: preamble row, aliased header row (different order), blank rows, withdrawn `wdrn` flag, literal `Withdrawn` status, blank decision (inferred open), blank tail, two extra non-marker sheets and expected sheet-preference metadata. | S6-14, S6-11, S6-13 |
| `agenda/allocation_synthetic.xlsx` | Deterministic stored-ZIP workbook generated from `allocation_rows.json` by the test support builder (inline strings, fixed 1980 ZIP timestamps). | S6-14, S6-35 |
| `filenames/corpus.json` | 25 fictional filename-hint cases covering stages tier 0-4: Unicode dash/NBSP/whitespace normalization, draft/drafft/bare primary TDocs, `-rN`/`_rN`/`rN`/trailing revision, `-vN` document version, revision conflicts, hint-only rows, hint phrases, separators, bare 4/6-digit expansion, self-reference removal, malformed/wrong-width recovery, shortcut `.lnk`, other-group and freeform unfiled files, custom `S3-25` prefix, and a directory-prefixed input. Expected fields mirror legacy `FilenameInfo`; `focus` labels the stage 0-4 while expected `tier` is legacy output (1/3/4). | S6-15, S6-16, S6-35 |
| `mail/corpus.mbox` | 13 synthetic mbox messages (11 distinct explicit Message-IDs, 12 Message-ID headers including one duplicate, plus one Message-ID-less malformed header message) covering first/multiple meeting tags, a message whose first tag is foreign and a later tag is accepted (first-tag compatibility negative), foreign and untagged mail, bracket TDoc/revision, body mentions with cross-group decoy, agenda-only, RFC 2047 UTF-8 subject, References/In-Reply-To threading, HTML-only body and malformed Date/encoded-word recovery. | S6-17, S6-18, S6-19, S6-35 |
| `mail/eml_tree/` | Nested `.eml` tree (`root.eml`, `nested/one.eml`, `nested/deeper/two.eml`) plus ignored `notes.txt`; 3 `.eml` candidates. | S6-18, S6-19 |
| `mail/thunderbird/` | Turbo-folder shape: mbox `Inbox` plus sibling `Inbox.sbd/SA3` and nested `Inbox.sbd/SA3.sbd/Archive`, ignored `.msf` index placeholders and `notes.txt`; 3 mbox candidates. | S6-18, S6-19 |
| `mail/inventory.json` | Structural inventory counts/files/Message-IDs and feature-message pointers (not parser expectations). | S6-18, S6-19, fixture validation |
| `phase7/` | Phase 7 synthetic configs (`legacy_mail_*`, `session_mail_selection`), migration/session/selection metadata (`metadata/*.json`) and README documenting shared central mail migration, session selection and first-tag/any-tag expectations. Validated by `crates/glue-meetings/tests/phase7_fixtures.rs`. | S7-02, S7-15, S7-16, S7-17, S7-18, S7-21, S7-27, S7-28, S7-29, S7-30 |
| `../mail/` | Phase 7 shared named mail corpus (`sources.json`, `mbox/shared.mbox`, `eml_tree/`, `thunderbird/`, `README.md`) with synthetic messages for parse-once central retention, cross-source raw dedup, tags, cursors and backfill. | S7-02, S7-16, S7-17, S7-18, S7-21, S7-28, S7-29, S7-30 |
| `goldens/README.md` | Golden index, normalization rules and review/regeneration commands. Committed S6-29 `goldens/session_openapi.json`, S6-35 `goldens/phase6/` JSON/Markdown replay snapshots (policy equivalence, legacy migration/config, export/lineage and local G-MAIL subset) and S7-29 `goldens/phase7/` JSON replay snapshots (central shared mail and legacy mail migration). | S6-25, S6-29, S6-35, S7-29 |

## Field and context assumptions

- **Text offsets** in `policy_cases.json` are UTF-8 **byte** offsets into the
  exact `text` string, matching `glue_meetings::policy::TdocMatch` /
  `MeetingTagMatch`. Expected matches are sorted by start and non-overlapping.
- **Policy cases** replay through the existing S6-01 API:
  `SessionPolicy::sa3()` / `SessionPolicy::sa2()`, then
  `tdoc.find_full_matches(text)` or
  `tdoc.matches_for_context(text, TextContext::<context>)`. Tag cases replay
  through `find_meeting_tags`; identity cases compare
  `TagMatchMode::FirstDetected` and `TagMatchMode::AnyDetected` behavior
  (`accepts_detected`). First-detected compatibility matches only the first
  detected subject tag; all detected tags are still returned for indexing.
- **Config field spelling:** the legacy v1 shapes follow the legacy
  `meeting.json` sections. New optional fields live at the root, matching
  `glue_meetings::config::MeetingConfig`: `meeting_tags` and `policy`
  (a `PolicyOverride` object). `configs/meeting_tags_override.json` is the
  reviewed synthetic sample and replays through the S6-02 config parser.
  No literal passwords are stored; only `password_env` names.
- **Filename expected shape:** `name` is the basename after path normalization,
  `normalized` is the tier-0 normalized basename, `primary_tdoc`/`working_rev`/
  `document_version`/`source_hints`/`hint_kind`/`confidence`/`tier`/
  `extension`/`is_shortcut`/`issues` mirror the legacy `FilenameInfo` JSON
  shape (`input` carries the original raw path/name).
- **Agenda HTML** is UTF-8 with LF line endings and intentionally keeps legacy
  entities (`&#x2011;`, `&nbsp;`, `&amp;`), tooltip span markup, anchors and
  one mis-closed `</TH>`. The 23 table rows include one heading row without a
  TDoc, so a parser should project 22 rows. The workbook rows are generated
  from `allocation_rows.json` and must stay deterministic byte-for-byte.
- **Mail** is UTF-8 LF text; mbox messages start with `From ` envelope lines
  and are separated by a blank line. `.msf` files intentionally do not start
  with `From ` and must be ignored. All addresses use reserved invalid
  domains; the fake mail path in configs is not a real host path.

## Validation and regeneration

Normal tests only read committed fixtures; they never rewrite them, need
Python, network or LibreOffice:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s6-05
cargo test -p glue-meetings --test fixtures
```

The allocation workbook is generated deterministically by the test support
XLSX builder. If `agenda/allocation_rows.json` or the builder's deterministic
zip format changes intentionally, regenerate the committed binary with the
ignored helper, inspect the diff, then run the normal tests:

```sh
cargo test -p glue-meetings --test fixtures regenerate_allocation_workbook -- --ignored
git diff -- fixtures/mirko/agenda/allocation_synthetic.xlsx
cargo test -p glue-meetings --test fixtures
```

Review every fixture/golden diff for accidental real/private strings,
absolute host paths, credentials, temporary paths, volatile timestamps or
unstable ordering before committing. S6-35 wires the Phase 6 replay goldens;
normal tests only read committed files:

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s6-35
cargo test -p glue-meetings --test phase6_goldens
```

If a reviewed behavior/fixture change requires regenerating the Phase 6
goldens, run the ignored helper, inspect `git diff -- fixtures/mirko/goldens/`
and rerun normal tests:

```sh
cargo test -p glue-meetings --test phase6_goldens regenerate_phase6_goldens -- --ignored
git diff -- fixtures/mirko/goldens/
cargo test -p glue-meetings --test phase6_goldens
```

The committed Phase 6 outputs are `goldens/phase6/policy_equivalence.golden.json`,
`migration_legacy.golden.json`, `lineage_export.golden.json`,
`export_default.golden.md`, `export_all_mail.golden.md` and
`mail_ingest.golden.json`; the session OpenAPI golden is
`goldens/session_openapi.json` (regenerated by the ignored `glue-web`
`session_api::regenerate_openapi_golden` test). The committed Phase 7 outputs
are `goldens/phase7/mail_central.golden.json` and
`goldens/phase7/mail_migration.golden.json`, replayed by
`crates/glue-meetings/tests/phase7_goldens.rs` and regenerated only by its
ignored `regenerate_phase7_goldens` helper:

```sh
cargo test -p glue-meetings --test phase7_goldens
cargo test -p glue-meetings --test phase7_goldens regenerate_phase7_goldens -- --ignored
git diff -- fixtures/mirko/goldens/phase7/
```

No Python, network or LibreOffice is required by any steady-state test.
