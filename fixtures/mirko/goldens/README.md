# Mirko golden output skeleton (S6-05)

No parser/export/migration goldens are committed here yet. S6-05 provides the
synthetic input corpus under `fixtures/mirko/`, the shared test support and
the replay harness skeleton for `G-MIRKO`, `P` and `G-MAIL`; later tasks
generate and review the goldens once their implementations exist. Do not
fabricate large unreviewed outputs.

## Planned goldens

| Planned file | Produced by | Inputs | Contents |
| --- | --- | --- | --- |
| `policy_cases.golden.json` | S6-01/S6-35 | `policy_cases.json`, `configs/*.json` | Optional full `SessionPolicy` serialization snapshots and legacy-config synthesis equivalence. Current fixture tests already replay `policy_cases.json` against `SessionPolicy::sa3()`/`sa2()`. |
| `config_v1.golden.json` | S6-02/S6-26 | `configs/*.json` | Normalized v1 config load/serialize, defaults, legacy single-string lineage filter migration to arrays, unknown-key preservation, `meeting_tags` default `[meeting.id]`, policy override, 0600 save behavior and secret redaction. |
| `agenda_synthetic.golden.json` | S6-11/S6-12/S6-13 | `agenda/agenda_synthetic.htm`, `agenda/allocation_rows.json`, `agenda/allocation_synthetic.xlsx` | Normalized header aliases, projected rows, decision/type/for vocabularies, lineage edges (`revision_of`/`merged_into`/`based_on`), LS links and issues (`inferred_open`, `ambiguous_baseline`, `duplicate_tdoc`, `missing_replaced_by`, `target_missing`, `baseline_not_linked`), plus HTML/Excel precedence and gap-fill outcomes on a synthetic v7 database. |
| `filename_corpus.golden.json` | S6-15/S6-16 | `filenames/corpus.json` | Policy-driven `FilenameInfo` parses, revision/version/hint/self-reference behavior, shortcut flags, malformed/failed-recovery issues, and resulting ghost `based_on` assertions/provisional TDocs on the v7 DB. |
| `mail_ingest.golden.json` | S6-17/S6-18/S6-19 | `mail/corpus.mbox`, `mail/eml_tree/`, `mail/thunderbird/`, `mail/inventory.json` | Local mailbox candidate discovery (`Inbox` + `.sbd` recursion, `.msf` ignored), all-parsable retention, RFC2047/HTML-to-text extraction, Message-ID dedup, thread resolution from References/In-Reply-To, tag index/all-tag indexing and first-tag session filtering, mentions scopes/confidence, malformed-message recovery and incremental cursor state. |
| `migration_legacy.golden.json` | S6-35 (with S6-03) | Synthetic v7 DB builder from test support | Legacy `schema_migration` + `PRAGMA user_version` adoption with no data loss, synthetic v1 config load, and compare counts/projections against the synthetic seeded fixture rows. |
| `lineage_export.golden.json` | S6-25/S6-29/S6-31/S6-32/S6-35 | Synthetic v7 DB built by support + agenda/mail fixtures | Lineage topology/filters/layout counts, conflicts/assertions/notes/status/notifications state, deterministic Markdown export/finalize snapshots and legacy API/OpenAPI route shapes. |

## Normalization rules for future goldens

- Inject a fixed clock/timezone (or normalize generated timestamps) before
  serializing; never include wall-clock `now`, temp directory names, host
  paths, process IDs or random values.
- Keep hashes (SHA-256) exact once the content is committed and deterministic;
  do not normalize content digests. If a synthetic DB stores hashes, derive
  them from deterministic fixture bytes and pin them.
- Normalize only documented volatile fields (for example current-run
  timestamp lines in exported Markdown); all semantic rows, ordering, offsets,
  confidence values, issue kinds, edge kinds and counts are exact.
- Sort maps/collections deterministically before comparison; JSON is UTF-8
  with stable key order and LF line endings. Prefer compact stable expected
  structs over raw pretty-printed SQL dumps.
- Every golden's regeneration must be an explicit ignored test or documented
  command, reviewed for accidental private data before commit.
- Normal CI reads committed goldens only and must not require Python, network,
  LibreOffice or a pre-existing legacy state directory.
