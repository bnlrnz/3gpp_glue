# Synthetic shared mail fixture corpus (S7-02)

Everything under `fixtures/mail/` is **synthetic, fictional data authored for
3GPP Glue Phase 7 (shared central mail)**. It contains no real mailboxes, real
messages, real meetings, private paths, credentials or login-gated content.
Meetings use fictional tags `SA3#900`, `SA3#901`, `SA3#902` and `SA2#269`;
TDocs use fictional `S3-269xxx` serials; hosts/domains are `example.invalid`
and `test.invalid`; the `/srv/glue-fixtures/mail/...` paths in
`fixtures/mirko/phase7/configs/` are intentionally fake and do not need to
exist on the host.

Legacy Mirko mail-reader code and the existing `fixtures/mirko/mail/` corpus
were consulted read-only for shapes and quirk coverage only. No files were
copied from a real mailbox or legacy state directory.

## Layout

| Path | Purpose | Primary consumers |
| --- | --- | --- |
| `sources.json` | Machine-readable manifest for the three named sources (`shared-mbox`, `shared-eml`, `shared-thunderbird`): kind, path relative to `fixtures/mail`, candidate/ignored files, expected message counts, distinct/duplicate Message-IDs, per-message raw SHA-256 and byte sizes, subject tag rows (`raw`/`canonical`/`ordinal`/`first`), untagged/foreign/recovered/attachment counts, feature-message pointers, cross-source duplicate pointers and expected central-ingest totals. | `crates/glue-meetings/tests/phase7_fixtures.rs`; S7-16, S7-17, S7-18, S7-21, S7-28, S7-29, S7-30 |
| `mbox/shared.mbox` | 13 synthetic mbox messages (LF, `From ` envelopes, blank separators): multi-tag subject (`SA3#900` + `SA3#901`), cross-group tag indexing (`SA3#900` + `SA2#269`), foreign-first/later-accepted (`SA3#902` then `SA3#900`) first-tag compatibility negative, foreign-only, untagged, bracket TDoc/revision, `References`/`In-Reply-To` threading, RFC 2047 UTF-8 subject, HTML-only body, simple text attachment, duplicate Message-ID with different raw bytes, malformed/recovered missing-Message-ID message (`Date: not-a-date` and malformed header), and a raw-identical cross-source duplicate (`msg-s7-mbox-013@mail.example.invalid`). | S7-16, S7-17, S7-18, S7-21, S7-28, S7-29, S7-30 |
| `eml_tree/` | Nested `.eml` tree (`root.eml`, `nested/one.eml`, `nested/deeper/two.eml`, `nested/duplicate.eml`) plus ignored `index.msf` and `notes.txt`. `nested/duplicate.eml` is byte-for-byte the raw MIME of the last message in `mbox/shared.mbox`; the other three messages are unique (including one foreign-only message). | S7-16, S7-17, S7-18, S7-21, S7-28, S7-29 |
| `thunderbird/` | Thunderbird folder shape: root `Inbox` plus sibling `Inbox.sbd/SA3` and nested `Inbox.sbd/SA3.sbd/Archive`, with 4 append-friendly synthetic mbox messages, ignored `.msf` index placeholders and `notes.txt`. | S7-16, S7-17, S7-18, S7-21, S7-28 |
| `README.md` | This file: fictional-data rules, invariants and validation commands. | S7-02, reviewers |

## Corpus invariants

- **Read-only fixture data:** normal tests only read these files. They never
  write, append, truncate or re-save a fixture mailbox; incremental append and
  cursor behavior is tested on temporary copies in unit tests.
- **Parse-once central retention:** the expected S7-17 batch order is source
  name ascending: `shared-eml`, `shared-mbox`, `shared-thunderbird`. All
  parsable messages are retained centrally, including untagged and foreign-only
  messages and the recovered malformed message (20 unique raw messages from 21
  examined occurrences; 24 stored tag rows from 25 detected tag occurrences).
- **Cross-source raw dedup:** `shared-eml`'s `nested/duplicate.eml` and
  `shared-mbox`'s final message have identical raw bytes and the same raw
  SHA-256. When ingested in source-name order, the EML occurrence creates the
  central message and the mbox occurrence adds only a second occurrence
  (`deduplicated_messages = 1`); both occurrences are preserved.
- **Duplicate Message-ID without raw identity:** mbox messages 1 and 11 share
  `msg-s7-mbox-001@mail.example.invalid` but have different raw bytes/dates, so
  both are separate central messages with distinct raw hashes.
- **Missing Message-ID fallback:** mbox message 12 has no `Message-ID`; its
  effective ID is `mirko-<raw_sha256>@local` and its parse status is
  `recovered`.
- **Tag ordering:** every detected subject tag is indexed in ordinal order;
  `first` is `true` only for ordinal 0. `SA3#902` is intentionally a foreign
  meeting tag relative to `SA3#900`/`SA3#901` sessions. The message with
  `[SA3#902][SA3#900]` is excluded by first-tag compatibility and included by
  any-detected matching.
- **UTF-8/LF:** every text fixture is UTF-8 with LF line endings only; JSON is
  valid and deterministic. No real names, addresses, hosts, credentials or
  paths appear.

## Validation

Tests are offline and independent of the current working directory (paths are
resolved from `CARGO_MANIFEST_DIR`):

```sh
source /tmp/opencode/rust-env.sh
export CARGO_TARGET_DIR=/tmp/opencode/target-s7-02
cargo test -p glue-meetings --test phase7_fixtures
```

The validation test replays the manifest through the S6-18 readers
(`scan_mbox`, `scan_eml_tree`, `scan_thunderbird`), the S7-15 source CRUD and
selection APIs, and S7-17 central ingestion into a temporary central store
(including durable per-source cursors). No network, Python or real data is
required by steady-state tests. If fixture contents change intentionally,
update `sources.json` in the same review and rerun the commands above.
