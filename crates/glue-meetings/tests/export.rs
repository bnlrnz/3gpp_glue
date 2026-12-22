//! Offline tests for Mirko deterministic Markdown export, finalize and
//! mirror materialization (S6-25).
//!
//! All data is synthetic, created through the real embedded v7 migrations in
//! temporary folders; no real meeting data, mail or network is used.

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use glue_meetings::blobs::BlobStore;
use glue_meetings::export::{
    export_markdown, finalize, materialize_mirror, materialize_mirror_with_store,
    reingest_latest_agenda, render_markdown, ExportError, ExportOptions, FinalizeOptions,
    MirrorReport,
};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::ingest::agenda::{IngestStatus, INGEST_KIND};
use rusqlite::params;
use serde_json::{json, Value};
use support::{read_fixture_bytes, read_fixture_json, sha256_hex};
use tempfile::{tempdir, TempDir};

const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T15:00:00Z")
        .expect("valid test timestamp")
        .with_timezone(&Utc)
}

fn minimal_config() -> Value {
    read_fixture_json("configs/minimal.json")
}

struct Fixture {
    _temp: TempDir,
    folder: MeetingFolder,
}

impl Fixture {
    fn folder(&self) -> &MeetingFolder {
        &self.folder
    }
}

fn create_fixture(config: Value) -> Fixture {
    let temp = tempdir().expect("create temp dir");
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), config)
        .expect("create portable meeting folder");
    Fixture {
        _temp: temp,
        folder,
    }
}

fn seed_sql(folder: &MeetingFolder, sql: &str) {
    let db = folder.open_db().expect("open mirko db");
    let conn = db.connect().expect("connect writable");
    conn.execute_batch(sql).expect("seed synthetic rows");
}

const RICH_SQL: &str = r#"
INSERT INTO meeting_meta(key, value) VALUES
    ('meeting_id', 'SA3#900'),
    ('title', 'SA3#900 Synthetic Fictional Meeting');

INSERT INTO sync_state(
    source_kind, endpoint_id, last_attempt_at, last_success_at, last_error,
    next_due_at, health
) VALUES (
    'ftp', 'ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3',
    '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:05.000Z', NULL,
    '2026-10-16T12:10:00.000Z', 'ok'
);

INSERT INTO blob(hash, size) VALUES
    ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 5),
    ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 4);

INSERT INTO tdoc(
    tdoc_number, agenda_item, topic, title, source, type, for_action, release,
    wi_code, avail, treated, treated_note, decision, state_source,
    first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta
) VALUES
    ('S3-269001', '5.1', 'Synthetic security topics',
     'Baseline CR on fictional interface', 'Firma Alpha', 'CR', 'Approval',
     'Rel-20', 'WI-1', 1, 1, 'Discussed in session.', 'revised', 'agenda',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 1, 0, NULL),
    ('S3-269002', '5.1', 'Synthetic security topics',
     'Revision CR on fictional interface', 'Firma Beta', 'CR', 'Decision',
     'Rel-19', 'WI-2', 1, 1, NULL, 'agreed', 'agenda',
     '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL),
    ('S3-269003', '5.2', 'Synthetic security topics',
     'Withdrawn CR', 'Firma | Gamma
Dept', 'CR', 'Decision', 'Rel-19', 'WI-3', 0, 0, NULL, 'withdrawn',
     'agenda', '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0,
     NULL),
    ('S3-269004', '6.1', 'Synthetic security topics',
     'Muted "quoted" | CR
second line', 'Firma Delta', 'CR', 'Decision', 'Rel-20', 'WI-4', 1, 0,
     NULL, 'noted', 'email', '2026-10-16T12:00:00.000Z',
     '2026-10-16T12:00:00.000Z', 0, 0, NULL);

INSERT INTO note(
    id, target_kind, target_ref, body, author, source, created_at, updated_at
) VALUES
    (1, 'tdoc', 'S3-269001', 'First note with `code`', 'ben', 'user',
     '2026-10-16T12:02:00.000Z', '2026-10-16T12:02:00.000Z'),
    (2, 'tdoc', 'S3-269001', 'Support this CR.', 'ben', 'user',
     '2026-10-16T12:03:00.000Z', '2026-10-16T12:03:00.000Z');

INSERT INTO node_status(target_kind, target_ref, status, updated_at) VALUES
    ('tdoc', 'S3-269001', 'Support', '2026-10-16T12:04:30.000Z');

INSERT INTO assertion(
    id, subject_kind, subject_ref, predicate, object_kind, object_ref, value,
    source, source_ref, confidence, verified, active, muted, observed_at,
    detail
) VALUES
    (1, 'tdoc', 'S3-269002', 'revision_of', 'tdoc', 'S3-269001', NULL,
     'agenda', 'agenda_synthetic.htm', 1.0, 1, 1, 0,
     '2026-10-16T12:04:00.000Z', NULL),
    (2, 'tdoc', 'S3-269003', 'merged_into', 'tdoc', 'S3-269002', NULL,
     'filename', NULL, 0.4, 0, 0, 0, '2026-10-16T12:05:00.000Z', NULL),
    (3, 'tdoc', 'S3-269004', 'based_on', 'tdoc', 'S3-269001', NULL,
     'user', NULL, 0.3, 0, 1, 1, '2026-10-16T12:06:00.000Z', NULL),
    (4, 'tdoc', 'S3-269001', 'decision', NULL, NULL, 'revised', 'agenda',
     NULL, 1.0, 1, 1, 0, '2026-10-16T12:00:30.000Z', NULL);

INSERT INTO artifact(
    id, kind, logical_path, filename, tdoc_number, blob_hash, remote_size,
    remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id,
    is_ephemeral, status, raw_meta
) VALUES
    (1, 'inbox_document', 'Inbox/a.docx', 'a.docx', 'S3-269001',
     'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 5,
     '2026-10-16T08:00:00.000Z', '2026-10-16T12:01:00.000Z',
     '2026-10-16T12:01:00.000Z', 'ftp', NULL, 0, 'present', NULL),
    (2, 'working_draft', 'Inbox/Drafts/draft S3-269001-r1.docx',
     'draft S3-269001-r1.docx', 'S3-269001',
     'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 4,
     '2026-10-16T08:00:00.000Z', '2026-10-16T12:01:30.000Z',
     '2026-10-16T12:01:30.000Z', 'ftp', NULL, 1, 'present', NULL);

INSERT INTO email(
    id, message_id, thread_id, subject, from_addr, to_addrs, cc_addrs,
    date_utc, agenda_item, meeting_id, body_blob_hash, raw_blob_hash,
    ingested_at, inference
) VALUES
    (1, 'e1@example.test', NULL,
     '[SA3#900][S3-269001] CR on fictional API',
     'Alice Example <alice@test.invalid>', 'Bob <bob@example.test>', NULL,
     '2026-10-16T14:00:00.000Z', NULL, 'SA3#900', NULL, NULL,
     '2026-10-16T15:00:00.000Z', NULL),
    (2, 'e2@example.test', NULL, NULL, NULL, NULL, NULL, NULL, NULL,
     'SA3#900', NULL, NULL, '2026-10-16T15:05:00.000Z', NULL);

INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES
    (1, 'S3-269001', 'subject', 0.9),
    (2, 'S3-269003', 'subject', 1.0);
"#;

fn rich_fixture() -> Fixture {
    let fixture = create_fixture(minimal_config());
    seed_sql(&fixture.folder, RICH_SQL);
    fixture
}

const EXPECTED_TRACKED_ONLY: &str = r#"# SA3#900 Synthetic Fictional Meeting

- Meeting: `SA3#900`
- Generated: 2026-10-16T15:00:00Z
- Endpoint: `ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3`
- Last sync: 2026-10-16T12:00:05.000Z
- Counts: 1 TDocs (tracked only), 1 tracked, 2 lineage edges

## Summary

| TDoc | Agenda | Type | State | Source | Notes | Tracked |
|---|---|---|---|---|---|---|
| S3-269001 | 5.1 | CR | revised | Firma Alpha | 2 | yes |

## Lineage

```mermaid
graph LR
  T_S3_269001["S3-269001<br/>Baseline CR on fictional interface"]
  T_S3_269002["S3-269002<br/>Revision CR on fictional interface"]
  T_S3_269004["S3-269004<br/>Muted 'quoted' / CR<br/>second line"]
  T_S3_269002 -->|revision_of| T_S3_269001
  T_S3_269004 -.->|based_on| T_S3_269001
  classDef muted stroke-dasharray: 4 4,stroke:#999,color:#777
  class T_S3_269001,T_S3_269004 muted
```

Muted / inactive branches:

- S3-269004 → S3-269001 (based_on, inactive hint)

## S3-269001

**Baseline CR on fictional interface**

- Agenda: 5.1
- Type: CR
- State: revised
- Status: Support
- Source: Firma Alpha
- For: Approval
- Release / WI: Rel-20 / WI-1
- Meeting note: Discussed in session.

### Timeline

- 2026-10-16T12:00:00.000Z · discovered: S3-269001 first seen
- 2026-10-16T12:00:30.000Z · state: revised — source=agenda verified=True active=True
- 2026-10-16T12:01:00.000Z · artifact: a.docx — present
- 2026-10-16T12:01:30.000Z · artifact: draft S3-269001-r1.docx — present _(ephemeral)_
- 2026-10-16T12:02:00.000Z · note: Note — First note with `code`
- 2026-10-16T12:03:00.000Z · note: Note — Support this CR.
- 2026-10-16T14:00:00.000Z · email: [SA3#900][S3-269001] CR on fictional API — Alice Example <alice@test.invalid> (scope=subject, confidence=0.9)

### Artifacts

- `Inbox/Drafts/draft S3-269001-r1.docx` (working_draft, present) _(ephemeral)_
- `Inbox/a.docx` (inbox_document, present)

### Notes

- First note with `code`
- Support this CR.
"#;

const EXPECTED_ALL_WITH_MAIL: &str = r#"# SA3#900 Synthetic Fictional Meeting

- Meeting: `SA3#900`
- Generated: 2026-10-16T15:00:00Z
- Endpoint: `ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3`
- Last sync: 2026-10-16T12:00:05.000Z
- Counts: 4 TDocs (all TDocs), 1 tracked, 3 lineage edges

## Summary

| TDoc | Agenda | Type | State | Source | Notes | Tracked |
|---|---|---|---|---|---|---|
| S3-269001 | 5.1 | CR | revised | Firma Alpha | 2 | yes |
| S3-269002 | 5.1 | CR | agreed | Firma Beta | 0 | no |
| S3-269003 | 5.2 | CR | withdrawn | Firma \| Gamma Dept | 0 | no |
| S3-269004 | 6.1 | CR | noted | Firma Delta | 0 | no |

## Lineage

```mermaid
graph LR
  T_S3_269001["S3-269001<br/>Baseline CR on fictional interface"]
  T_S3_269002["S3-269002<br/>Revision CR on fictional interface"]
  T_S3_269003["S3-269003<br/>Withdrawn CR"]
  T_S3_269004["S3-269004<br/>Muted 'quoted' / CR<br/>second line"]
  T_S3_269002 -->|revision_of| T_S3_269001
  T_S3_269004 -.->|based_on| T_S3_269001
  T_S3_269003 -.->|merged_into| T_S3_269002
  classDef muted stroke-dasharray: 4 4,stroke:#999,color:#777
  class T_S3_269001,T_S3_269002,T_S3_269003,T_S3_269004 muted
```

Muted / inactive branches:

- S3-269004 → S3-269001 (based_on, inactive hint)
- S3-269003 → S3-269002 (merged_into, inactive hint)

## S3-269001

**Baseline CR on fictional interface**

- Agenda: 5.1
- Type: CR
- State: revised
- Status: Support
- Source: Firma Alpha
- For: Approval
- Release / WI: Rel-20 / WI-1
- Meeting note: Discussed in session.

### Timeline

- 2026-10-16T12:00:00.000Z · discovered: S3-269001 first seen
- 2026-10-16T12:00:30.000Z · state: revised — source=agenda verified=True active=True
- 2026-10-16T12:01:00.000Z · artifact: a.docx — present
- 2026-10-16T12:01:30.000Z · artifact: draft S3-269001-r1.docx — present _(ephemeral)_
- 2026-10-16T12:02:00.000Z · note: Note — First note with `code`
- 2026-10-16T12:03:00.000Z · note: Note — Support this CR.
- 2026-10-16T14:00:00.000Z · email: [SA3#900][S3-269001] CR on fictional API — Alice Example <alice@test.invalid> (scope=subject, confidence=0.9)

### Artifacts

- `Inbox/Drafts/draft S3-269001-r1.docx` (working_draft, present) _(ephemeral)_
- `Inbox/a.docx` (inbox_document, present)

### Notes

- First note with `code`
- Support this CR.

### Mail

- 2026-10-16T14:00:00.000Z · Alice Example <alice@test.invalid> · [SA3#900][S3-269001] CR on fictional API

## S3-269003

**Withdrawn CR**

- Agenda: 5.2
- Type: CR
- State: withdrawn
- Source: Firma \| Gamma Dept
- For: Decision
- Release / WI: Rel-19 / WI-3

### Timeline

- 2026-10-16T12:00:00.000Z · discovered: S3-269003 first seen
- 2026-10-16T12:05:00.000Z · lineage: merged_into S3-269002 — source=filename verified=False active=False
- 2026-10-16T15:05:00.000Z · email:  — None (scope=subject, confidence=1.0)

### Artifacts

_No cached artifacts._

### Notes

_No notes._

### Mail

- 2026-10-16T15:05:00.000Z · unknown · (no subject)
"#;

const EXPECTED_BARE: &str = r#"# SA3#900 Synthetic Fictional Meeting

- Meeting: `SA3#900`
- Generated: 2026-10-16T15:00:00Z
- Endpoint: `ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3`
- Last sync: 2026-10-16T12:00:05.000Z
- Counts: 4 TDocs (all TDocs), 1 tracked, 3 lineage edges

## Summary

| TDoc | Agenda | Type | Source | Tracked |
|---|---|---|---|---|
| S3-269001 | 5.1 | CR | Firma Alpha | yes |
| S3-269002 | 5.1 | CR | Firma Beta | no |
| S3-269003 | 5.2 | CR | Firma \| Gamma Dept | no |
| S3-269004 | 6.1 | CR | Firma Delta | no |

## S3-269001

**Baseline CR on fictional interface**

- Agenda: 5.1
- Type: CR
- Source: Firma Alpha
- For: Approval
- Release / WI: Rel-20 / WI-1

### Mail

- 2026-10-16T14:00:00.000Z · Alice Example <alice@test.invalid> · [SA3#900][S3-269001] CR on fictional API

## S3-269003

**Withdrawn CR**

- Agenda: 5.2
- Type: CR
- Source: Firma \| Gamma Dept
- For: Decision
- Release / WI: Rel-19 / WI-3

### Mail

- 2026-10-16T15:05:00.000Z · unknown · (no subject)
"#;

const EXPECTED_AGENDA_FILTER: &str = r#"# SA3#900 Synthetic Fictional Meeting

- Meeting: `SA3#900`
- Generated: 2026-10-16T15:00:00Z
- Endpoint: `ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3`
- Last sync: 2026-10-16T12:00:05.000Z
- Counts: 2 TDocs (all TDocs, agenda 5.1), 1 tracked, 1 lineage edges

## Summary

| TDoc | Agenda | Type | State | Source | Notes | Tracked |
|---|---|---|---|---|---|---|
| S3-269001 | 5.1 | CR | revised | Firma Alpha | 2 | yes |
| S3-269002 | 5.1 | CR | agreed | Firma Beta | 0 | no |

## Lineage

```mermaid
graph LR
  T_S3_269001["S3-269001<br/>Baseline CR on fictional interface"]
  T_S3_269002["S3-269002<br/>Revision CR on fictional interface"]
  T_S3_269002 -->|revision_of| T_S3_269001
```

## S3-269001

**Baseline CR on fictional interface**

- Agenda: 5.1
- Type: CR
- State: revised
- Status: Support
- Source: Firma Alpha
- For: Approval
- Release / WI: Rel-20 / WI-1
- Meeting note: Discussed in session.

### Timeline

- 2026-10-16T12:00:00.000Z · discovered: S3-269001 first seen
- 2026-10-16T12:00:30.000Z · state: revised — source=agenda verified=True active=True
- 2026-10-16T12:01:00.000Z · artifact: a.docx — present
- 2026-10-16T12:01:30.000Z · artifact: draft S3-269001-r1.docx — present _(ephemeral)_
- 2026-10-16T12:02:00.000Z · note: Note — First note with `code`
- 2026-10-16T12:03:00.000Z · note: Note — Support this CR.
- 2026-10-16T14:00:00.000Z · email: [SA3#900][S3-269001] CR on fictional API — Alice Example <alice@test.invalid> (scope=subject, confidence=0.9)

### Artifacts

- `Inbox/Drafts/draft S3-269001-r1.docx` (working_draft, present) _(ephemeral)_
- `Inbox/a.docx` (inbox_document, present)

### Notes

- First note with `code`
- Support this CR.
"#;

fn options() -> ExportOptions {
    ExportOptions::default()
}

#[test]
fn export_options_defaults_and_serde_match_legacy() {
    let defaults = ExportOptions::default();
    assert!(defaults.tracked_only);
    assert_eq!(defaults.agenda_item, None);
    assert!(defaults.include_lineage);
    assert!(defaults.include_timeline);
    assert!(defaults.include_artifacts);
    assert!(defaults.include_notes);
    assert!(defaults.include_meeting_notes);
    assert!(defaults.include_state);
    assert!(!defaults.include_mail);

    let parsed: ExportOptions = serde_json::from_str("{}").expect("parse defaults");
    assert_eq!(parsed, defaults);

    let parsed: ExportOptions =
        serde_json::from_str(r#"{"tracked_only":false,"agenda_item":"5.1","include_mail":true}"#)
            .expect("parse overrides");
    assert!(!parsed.tracked_only);
    assert_eq!(parsed.agenda_item.as_deref(), Some("5.1"));
    assert!(parsed.include_mail);
    assert!(parsed.include_lineage);

    let serialized = serde_json::to_value(&defaults).expect("serialize options");
    assert_eq!(
        serialized,
        json!({
            "tracked_only": true,
            "agenda_item": null,
            "include_lineage": true,
            "include_timeline": true,
            "include_artifacts": true,
            "include_notes": true,
            "include_meeting_notes": true,
            "include_state": true,
            "include_mail": false
        })
    );

    let finalize_defaults = FinalizeOptions::default();
    assert!(!finalize_defaults.include_mail);
    assert!(finalize_defaults.mirror);
    let parsed: FinalizeOptions = serde_json::from_str("{}").expect("parse finalize defaults");
    assert_eq!(parsed, finalize_defaults);
    let parsed: FinalizeOptions = serde_json::from_str(r#"{"include_mail":true,"mirror":false}"#)
        .expect("parse finalize overrides");
    assert!(parsed.include_mail);
    assert!(!parsed.mirror);
}

#[test]
fn render_markdown_matches_legacy_golden_matrix() {
    let fixture = rich_fixture();
    let folder = fixture.folder();

    let tracked = render_markdown(folder, &options(), now()).expect("render tracked");
    assert_eq!(tracked, EXPECTED_TRACKED_ONLY);
    assert_eq!(
        tracked,
        render_markdown(folder, &options(), now()).expect("render tracked again")
    );
    assert!(!tracked.contains("### Mail"));
    assert!(!tracked.contains("## S3-269002"));
    assert!(!tracked.contains("## S3-269003"));
    assert!(!tracked.contains("## S3-269004"));

    let all_with_mail = render_markdown(
        folder,
        &ExportOptions {
            tracked_only: false,
            include_mail: true,
            ..ExportOptions::default()
        },
        now(),
    )
    .expect("render all with mail");
    assert_eq!(all_with_mail, EXPECTED_ALL_WITH_MAIL);

    let bare = render_markdown(
        folder,
        &ExportOptions {
            tracked_only: false,
            include_lineage: false,
            include_timeline: false,
            include_artifacts: false,
            include_notes: false,
            include_meeting_notes: false,
            include_state: false,
            include_mail: true,
            agenda_item: None,
        },
        now(),
    )
    .expect("render bare");
    assert_eq!(bare, EXPECTED_BARE);
    assert!(!bare.contains("## Lineage"));
    assert!(!bare.contains("```mermaid"));
    assert!(!bare.contains("### Timeline"));
    assert!(!bare.contains("### Artifacts"));
    assert!(!bare.contains("### Notes"));
    assert!(!bare.contains("- State:"));
    assert!(!bare.contains("- Status:"));
    assert!(!bare.contains("- Meeting note:"));
    assert!(!bare.contains("## S3-269002"));
    assert!(!bare.contains("## S3-269004"));

    let filtered = render_markdown(
        folder,
        &ExportOptions {
            tracked_only: false,
            agenda_item: Some("5.1".to_owned()),
            ..ExportOptions::default()
        },
        now(),
    )
    .expect("render agenda filter");
    assert_eq!(filtered, EXPECTED_AGENDA_FILTER);

    let empty = render_markdown(
        folder,
        &ExportOptions {
            tracked_only: false,
            agenda_item: Some("9.9.9".to_owned()),
            ..ExportOptions::default()
        },
        now(),
    )
    .expect("render empty filter");
    assert!(
        empty.contains("- Counts: 0 TDocs (all TDocs, agenda 9.9.9), 0 tracked, 0 lineage edges")
    );
    assert!(!empty.contains("## S3-269001"));
    assert!(!empty.contains("Muted / inactive branches:"));
}

#[test]
fn render_markdown_freshness_variants_and_injected_timestamps() {
    let fixture = rich_fixture();
    let folder = fixture.folder();
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("writable conn");

    conn.execute(
        "UPDATE sync_state SET last_success_at = NULL, last_error = 'network down' \
         WHERE endpoint_id = 'ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3'",
        [],
    )
    .expect("update sync state");
    let rendered = render_markdown(folder, &options(), now()).expect("render with error");
    assert!(rendered.contains("- Last sync: never\n- Last sync error: network down\n"));
    assert!(rendered.contains("- Generated: 2026-10-16T15:00:00Z\n"));

    conn.execute(
        "UPDATE sync_state SET last_error = '' WHERE endpoint_id = \
         'ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3'",
        [],
    )
    .expect("clear error");
    let rendered = render_markdown(folder, &options(), now()).expect("render empty error");
    assert!(!rendered.contains("Last sync error"));

    conn.execute("DELETE FROM sync_state", [])
        .expect("delete sync state");
    let rendered = render_markdown(folder, &options(), now()).expect("render never synced");
    assert!(rendered.contains("- Freshness: never synced\n"));
    assert!(!rendered.contains("- Last sync:"));

    let later = DateTime::parse_from_rfc3339("2026-10-17T01:02:03Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);
    let rendered = render_markdown(folder, &options(), later).expect("render later");
    assert!(rendered.contains("- Generated: 2026-10-17T01:02:03Z\n"));
}

#[test]
fn export_markdown_writes_deterministic_contained_file() {
    let fixture = rich_fixture();
    let folder = fixture.folder();
    let exported = export_markdown(folder, &options(), now()).expect("export markdown");
    assert_eq!(
        exported.relative_path,
        "exports/mirko-SA3-900-20261016T150000Z.md"
    );
    assert_eq!(
        exported.path,
        folder
            .root()
            .join("exports/mirko-SA3-900-20261016T150000Z.md")
    );
    assert_eq!(exported.markdown, EXPECTED_TRACKED_ONLY);
    let bytes = fs::read(&exported.path).expect("read export");
    assert_eq!(bytes, EXPECTED_TRACKED_ONLY.as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&exported.path)
                .expect("export metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(!fs::read_dir(folder.exports_dir())
        .expect("read exports dir")
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with('.')));

    let repeated = export_markdown(folder, &options(), now()).expect("repeat export");
    assert_eq!(repeated, exported);
    assert_eq!(fs::read(&exported.path).expect("read repeated"), bytes);

    let custom_config = {
        let mut config = minimal_config();
        config["meeting"]["id"] = json!("SA3 // 130::Test");
        config["meeting"]["title"] = json!("Slug Test");
        config
    };
    let custom = create_fixture(custom_config);
    let custom_export = export_markdown(custom.folder(), &options(), now()).expect("custom export");
    assert_eq!(
        custom_export.relative_path,
        "exports/mirko-SA3-130-Test-20261016T150000Z.md"
    );
    assert!(custom_export.markdown.starts_with("# Slug Test\n\n"));
    assert!(custom_export
        .markdown
        .contains("- Freshness: never synced\n"));
}

#[cfg(unix)]
#[test]
fn export_markdown_rejects_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let fixture = rich_fixture();
    let folder = fixture.folder();
    let outside = fixture._temp.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside dir");
    let outside_target = outside.join("mirko-SA3-900-20261016T150000Z.md");
    fs::write(&outside_target, b"secret").expect("write outside target");

    let exports = folder.exports_dir();
    fs::remove_dir(&exports).expect("remove exports dir");
    symlink(&outside, &exports).expect("symlink exports dir");
    let error = export_markdown(folder, &options(), now()).expect_err("reject exports symlink");
    assert!(matches!(error, ExportError::Containment(_)));
    assert_eq!(
        fs::read(&outside_target).expect("outside intact"),
        b"secret"
    );
    assert_eq!(fs::read_dir(&outside).expect("read outside").count(), 1);
}

#[cfg(unix)]
#[test]
fn export_markdown_rejects_target_symlink_without_touching_outside() {
    use std::os::unix::fs::symlink;

    let fixture = rich_fixture();
    let folder = fixture.folder();
    let outside = fixture._temp.path().join("outside.md");
    fs::write(&outside, b"secret").expect("write outside file");
    let target = folder
        .exports_dir()
        .join("mirko-SA3-900-20261016T150000Z.md");
    symlink(&outside, &target).expect("symlink export target");

    let error = export_markdown(folder, &options(), now()).expect_err("reject target symlink");
    assert!(matches!(
        error,
        ExportError::Containment(glue_meetings::blobs::ContainmentError::SymlinkComponent(_))
    ));
    assert_eq!(fs::read(&outside).expect("outside intact"), b"secret");
}

struct FinalizeFixture {
    _temp: TempDir,
    folder: MeetingFolder,
    new_html_hash: String,
    old_html_hash: String,
    extra_hash: String,
}

fn finalize_fixture() -> FinalizeFixture {
    let temp = tempdir().expect("temp dir");
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), minimal_config())
        .expect("create folder");
    let store = BlobStore::new(folder.blobs_dir());
    let new_html = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let new_html_hash = store.add_bytes(&new_html).expect("store new agenda").hash;
    let old_html_hash = store
        .add_bytes(b"<html><body>old agenda</body></html>")
        .expect("store old agenda")
        .hash;
    let extra_hash = store.add_bytes(b"extra data").expect("store extra").hash;

    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("writable conn");
    conn.execute_batch(
        "INSERT INTO meeting_meta(key, value) VALUES
            ('meeting_id', 'SA3#900'),
            ('custom_meta', 'preserve-me');",
    )
    .expect("seed meta");
    for (hash, size) in [
        (&new_html_hash, new_html.len()),
        (&old_html_hash, 35),
        (&extra_hash, 10),
    ] {
        conn.execute(
            "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
            params![hash, size as i64],
        )
        .expect("insert blob row");
    }
    let insert_artifact = |id: i64, kind: &str, logical_path: &str, filename: &str, hash: &str| {
        conn.execute(
            "INSERT INTO artifact(
                id, kind, logical_path, filename, tdoc_number, blob_hash,
                remote_size, remote_mtime, first_seen_at, last_seen_at,
                source_kind, endpoint_id, is_ephemeral, status, raw_meta
             ) VALUES (
                ?1, ?2, ?3, ?4, NULL, ?5, 1, '2026-10-16T08:00:00.000Z',
                '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z',
                'ftp', NULL, 0, 'present', NULL
             )",
            params![id, kind, logical_path, filename, hash],
        )
        .expect("insert artifact");
    };
    // Newest agenda timestamp has the lower artifact id so selection must use
    // the filename timestamp rather than insertion/id order.
    insert_artifact(
        1,
        INGEST_KIND,
        "Inbox/AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        &new_html_hash,
    );
    insert_artifact(
        2,
        INGEST_KIND,
        "Inbox/Archive/AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        "AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        &old_html_hash,
    );
    insert_artifact(
        3,
        "inbox_document",
        "Inbox/extra.txt",
        "extra.txt",
        &extra_hash,
    );
    FinalizeFixture {
        _temp: temp,
        folder,
        new_html_hash,
        old_html_hash,
        extra_hash,
    }
}

#[test]
fn reingest_latest_agenda_selects_filename_timestamp_and_updates_projections() {
    let fixture = finalize_fixture();
    let folder = &fixture.folder;
    let result = reingest_latest_agenda(folder, now())
        .expect("reingest latest agenda")
        .expect("agenda ingested");
    assert_eq!(result.status, IngestStatus::Ingested);
    assert_eq!(
        result.content_hash,
        sha256_hex(&read_fixture_bytes("agenda/agenda_synthetic.htm"))
    );
    assert!(result.row_count > 0);
    assert!(result.edge_count > 0);

    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("conn");
    let ingest_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM ingest_run", [], |row| row.get(0))
        .expect("count ingest runs");
    assert_eq!(ingest_count, 1);
    let path: String = conn
        .query_row("SELECT path FROM ingest_run", [], |row| row.get(0))
        .expect("ingest path");
    assert_eq!(path, "Inbox/AgendaWithTdocAllocation_2026-10-16_14h37.htm");
    let tdoc_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM tdoc", [], |row| row.get(0))
        .expect("count tdocs");
    assert_eq!(tdoc_count, 21);
    let assertion_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM assertion WHERE subject_kind = 'tdoc'",
            [],
            |row| row.get(0),
        )
        .expect("count assertions");
    assert!(assertion_count > 0);
    let present: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tdoc WHERE tdoc_number = 'S3-269001'",
            [],
            |row| row.get(0),
        )
        .expect("tdoc exists");
    assert_eq!(present, 1);

    let repeat = reingest_latest_agenda(folder, now())
        .expect("reingest repeat")
        .expect("agenda unchanged");
    assert_eq!(repeat.status, IngestStatus::Unchanged);
    let ingest_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM ingest_run", [], |row| row.get(0))
        .expect("count ingest runs");
    assert_eq!(ingest_count, 1);
}

#[cfg(unix)]
#[test]
fn finalize_reingests_exports_mirrors_meta_and_is_idempotent() {
    let fixture = finalize_fixture();
    let folder = &fixture.folder;
    let result = finalize(folder, &FinalizeOptions::default(), now()).expect("finalize");
    assert_eq!(result.status, "finalized");
    assert_eq!(
        result.export_path,
        "exports/mirko-SA3-900-20261016T150000Z.md"
    );
    assert_eq!(result.finalized_at, "2026-10-16T15:00:00Z");
    assert_eq!(result.mirror_links, 3);
    let export_file = folder.root().join(&result.export_path);
    let exported_text = fs::read_to_string(&export_file).expect("read final export");
    assert!(exported_text.starts_with("# SA3#900 Synthetic Fictional Meeting\n"));
    assert!(exported_text.contains("- Generated: 2026-10-16T15:00:00Z\n"));
    assert!(exported_text.contains("S3-269001"));
    assert!(exported_text.contains("## Lineage"));
    assert!(exported_text.contains("```mermaid"));
    assert!(exported_text.contains("- Counts: 21 TDocs (all TDocs), 0 tracked"));
    let expected_render = render_markdown(
        folder,
        &ExportOptions {
            tracked_only: false,
            ..ExportOptions::default()
        },
        now(),
    )
    .expect("render after finalize");
    assert_eq!(exported_text, expected_render);

    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("conn");
    let meta: std::collections::BTreeMap<String, String> = conn
        .prepare("SELECT key, value FROM meeting_meta")
        .expect("prepare meta")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query meta")
        .collect::<rusqlite::Result<_>>()
        .expect("collect meta");
    assert_eq!(meta.get("finalized").map(String::as_str), Some("1"));
    assert_eq!(
        meta.get("finalized_at").map(String::as_str),
        Some("2026-10-16T15:00:00Z")
    );
    assert_eq!(
        meta.get("export_path").map(String::as_str),
        Some(result.export_path.as_str())
    );
    assert_eq!(meta.get("meeting_id").map(String::as_str), Some("SA3#900"));
    assert_eq!(
        meta.get("custom_meta").map(String::as_str),
        Some("preserve-me")
    );

    let mirror_link = |relative: &str, expected_target: &str| {
        let path = folder.mirror_dir().join(relative);
        assert!(path.is_symlink(), "{relative} must be a symlink");
        let target = fs::read_link(&path).expect("read link target");
        assert!(!target.is_absolute());
        assert_eq!(target.to_string_lossy(), expected_target);
    };
    mirror_link(
        "Inbox/AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        &format!("../../blobs/{}", fixture.new_html_hash),
    );
    mirror_link(
        "Inbox/Archive/AgendaWithTdocAllocation_2026-10-16_09h00.htm",
        &format!("../../../blobs/{}", fixture.old_html_hash),
    );
    mirror_link(
        "Inbox/extra.txt",
        &format!("../../blobs/{}", fixture.extra_hash),
    );
    assert_eq!(
        fs::read(folder.mirror_dir().join("Inbox/extra.txt")).expect("read mirror"),
        b"extra data"
    );

    let ingest_runs: i64 = conn
        .query_row("SELECT COUNT(*) FROM ingest_run", [], |row| row.get(0))
        .expect("ingest runs");
    assert_eq!(ingest_runs, 1);
    let repeat = finalize(folder, &FinalizeOptions::default(), now()).expect("repeat finalize");
    assert_eq!(repeat, result);
    assert_eq!(
        fs::read(&export_file).expect("read repeat"),
        exported_text.as_bytes()
    );
    let ingest_runs_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM ingest_run", [], |row| row.get(0))
        .expect("ingest runs after repeat");
    assert_eq!(ingest_runs_after, 1);
    assert!(!folder
        .mirror_dir()
        .join("Inbox")
        .read_dir()
        .expect("mirror dir")
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with('.')));
}

#[test]
fn finalize_without_agenda_skips_reingest_and_honors_options() {
    let fixture = rich_fixture();
    let folder = fixture.folder();
    assert!(reingest_latest_agenda(folder, now())
        .expect("reingest skip")
        .is_none());

    let result = finalize(
        folder,
        &FinalizeOptions {
            include_mail: true,
            mirror: false,
        },
        now(),
    )
    .expect("finalize without mirror");
    assert_eq!(result.mirror_links, 0);
    assert_eq!(
        result.export_path,
        "exports/mirko-SA3-900-20261016T150000Z.md"
    );
    let text = fs::read_to_string(folder.root().join(&result.export_path)).expect("export");
    assert!(text.contains("### Mail"));
    assert!(text.contains("[SA3#900][S3-269001] CR on fictional API"));
    assert!(text.contains("### Timeline"));

    let mirror_entries: Vec<PathBuf> = walk_files(&folder.mirror_dir());
    assert!(mirror_entries.is_empty());
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("conn");
    let finalized: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = 'finalized'",
            [],
            |row| row.get(0),
        )
        .expect("finalized meta");
    assert_eq!(finalized, "1");
}

#[test]
fn finalize_missing_agenda_blob_fails_without_export_or_meta() {
    let fixture = create_fixture(minimal_config());
    let folder = fixture.folder();
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("conn");
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, 5)",
        params![HASH_C],
    )
    .expect("blob row");
    conn.execute(
        "INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, first_seen_at, last_seen_at,
            source_kind, endpoint_id, is_ephemeral, status, raw_meta
         ) VALUES (
            1, ?1, 'Inbox/AgendaWithTdocAllocation_2026-10-16_14h37.htm',
            'AgendaWithTdocAllocation_2026-10-16_14h37.htm', NULL, ?2,
            5, '2026-10-16T08:00:00.000Z', '2026-10-16T12:00:00.000Z',
            '2026-10-16T12:00:00.000Z', 'ftp', NULL, 0, 'present', NULL
         )",
        params![INGEST_KIND, HASH_C],
    )
    .expect("artifact row");

    let error = reingest_latest_agenda(folder, now()).expect_err("missing blob error");
    assert!(matches!(error, ExportError::Blob(_)));
    let error = finalize(folder, &FinalizeOptions::default(), now()).expect_err("finalize error");
    assert!(matches!(error, ExportError::Blob(_)));
    assert!(walk_files(&folder.exports_dir()).is_empty());
    let meta_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM meeting_meta WHERE key IN \
             ('finalized', 'finalized_at', 'export_path')",
            [],
            |row| row.get(0),
        )
        .expect("meta count");
    assert_eq!(meta_count, 0);
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    fn visit(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if let Ok(file_type) = entry.file_type() {
                if file_type.is_dir() {
                    visit(&path, found);
                } else {
                    found.push(path);
                }
            }
        }
    }
    let mut found = Vec::new();
    visit(root, &mut found);
    found.sort();
    found
}

fn mirror_fixture() -> (Fixture, String, String, String, String) {
    let fixture = create_fixture(minimal_config());
    let folder = fixture.folder();
    let store = BlobStore::new(folder.blobs_dir());
    let hash_a = store.add_bytes(b"alpha").expect("blob a").hash;
    let hash_b = store.add_bytes(b"beta").expect("blob b").hash;
    let hash_missing = HASH_C.to_owned();
    let invalid_hash = "not-a-digest".to_owned();

    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("conn");
    for (hash, size) in [
        (&hash_a, 5i64),
        (&hash_b, 4i64),
        (&invalid_hash, 0i64),
        (&hash_missing, 0i64),
    ] {
        conn.execute(
            "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
            params![hash, size],
        )
        .expect("insert blob row");
    }
    let insert_artifact =
        |id: i64, logical_path: &str, filename: &str, kind: &str, hash: Option<&str>| {
            conn.execute(
                "INSERT INTO artifact(
                id, kind, logical_path, filename, tdoc_number, blob_hash,
                remote_size, remote_mtime, first_seen_at, last_seen_at,
                source_kind, endpoint_id, is_ephemeral, status, raw_meta
             ) VALUES (
                ?1, ?2, ?3, ?4, NULL, ?5, 1, NULL,
                '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z',
                'ftp', NULL, 0, 'present', NULL
             )",
                params![id, kind, logical_path, filename, hash],
            )
            .expect("insert artifact");
        };
    insert_artifact(1, "Inbox/a.txt", "a.txt", "inbox_document", Some(&hash_a));
    insert_artifact(
        2,
        "Inbox/Drafts/draft.docx",
        "draft.docx",
        "working_draft",
        Some(&hash_b),
    );
    insert_artifact(
        3,
        "Inbox/invalid-hash.txt",
        "invalid-hash.txt",
        "inbox_document",
        Some(&invalid_hash),
    );
    insert_artifact(
        4,
        "../escape.txt",
        "escape.txt",
        "inbox_document",
        Some(&hash_a),
    );
    insert_artifact(
        5,
        "/absolute/escape.txt",
        "escape.txt",
        "inbox_document",
        Some(&hash_a),
    );
    insert_artifact(
        6,
        "Missing/file.txt",
        "file.txt",
        "inbox_document",
        Some(&hash_missing),
    );
    insert_artifact(7, "Inbox/nohash.txt", "nohash.txt", "inbox_document", None);
    insert_artifact(
        8,
        "Inbox/dir.txt",
        "dir.txt",
        "inbox_document",
        Some(&hash_a),
    );
    insert_artifact(
        9,
        "LinkDir/evil.txt",
        "evil.txt",
        "inbox_document",
        Some(&hash_a),
    );
    (fixture, hash_a, hash_b, hash_missing, invalid_hash)
}

#[cfg(unix)]
#[test]
fn materialize_mirror_creates_relative_links_replaces_and_skips_unsafe() {
    use std::os::unix::fs::symlink;

    let (fixture, hash_a, hash_b, _hash_missing, _invalid) = mirror_fixture();
    let folder = fixture.folder();
    let outside = fixture._temp.path().join("outside");
    fs::create_dir_all(&outside).expect("outside dir");
    let outside_file = outside.join("target.bin");
    fs::write(&outside_file, b"outside").expect("outside file");
    let outside_dir = outside.join("dir");
    fs::create_dir_all(&outside_dir).expect("outside dir");

    let mirror = folder.mirror_dir();
    fs::create_dir_all(mirror.join("Inbox/Drafts")).expect("mirror parents");
    fs::write(mirror.join("Inbox/a.txt"), b"stale file").expect("stale file");
    symlink(&outside_file, mirror.join("Inbox/Drafts/draft.docx")).expect("stale symlink");
    fs::create_dir_all(mirror.join("Inbox/dir.txt")).expect("dir target");
    symlink(&outside_dir, mirror.join("LinkDir")).expect("symlink parent");

    let report = materialize_mirror(folder).expect("materialize mirror");
    assert_eq!(
        report,
        MirrorReport {
            linked: 2,
            skipped: 6
        }
    );

    let a = mirror.join("Inbox/a.txt");
    assert!(fs::symlink_metadata(&a)
        .expect("a metadata")
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_link(&a).expect("a target").to_string_lossy(),
        format!("../../blobs/{hash_a}")
    );
    assert_eq!(fs::read(&a).expect("read a"), b"alpha");

    let draft = mirror.join("Inbox/Drafts/draft.docx");
    assert!(fs::symlink_metadata(&draft)
        .expect("draft metadata")
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_link(&draft)
            .expect("draft target")
            .to_string_lossy(),
        format!("../../../blobs/{hash_b}")
    );
    assert_eq!(fs::read(&draft).expect("read draft"), b"beta");
    assert_eq!(fs::read(&outside_file).expect("outside intact"), b"outside");

    assert!(mirror.join("Inbox/dir.txt").is_dir());
    assert!(mirror.join("LinkDir").is_symlink());
    assert!(!outside_dir.join("evil.txt").exists());
    assert!(!outside.join("evil.txt").exists());
    assert!(!mirror.join("Inbox/invalid-hash.txt").exists());
    assert!(!mirror.join("Inbox/nohash.txt").exists());
    assert!(!mirror.join("Missing").exists());
    assert!(!fixture._temp.path().join("escape.txt").exists());
    assert!(!Path::new("/absolute/escape.txt").exists());

    let temps: Vec<PathBuf> = walk_files(&mirror)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with('.'))
                .unwrap_or(false)
        })
        .collect();
    assert!(temps.is_empty());

    let repeated = materialize_mirror(folder).expect("repeat mirror");
    assert_eq!(repeated, report);
    assert_eq!(fs::read(&a).expect("read repeated a"), b"alpha");
    assert_eq!(fs::read(&draft).expect("read repeated draft"), b"beta");

    // Explicit blob store entry point behaves identically.
    let store = BlobStore::new(folder.blobs_dir());
    let with_store = materialize_mirror_with_store(folder, &store).expect("mirror with store");
    assert_eq!(with_store, report);
}

#[cfg(unix)]
#[test]
fn materialize_mirror_skips_symlinked_mirror_root() {
    use std::os::unix::fs::symlink;

    let (fixture, _hash_a, _hash_b, _hash_missing, _invalid) = mirror_fixture();
    let folder = fixture.folder();
    let outside = fixture._temp.path().join("outside");
    fs::create_dir_all(&outside).expect("outside dir");
    let mirror = folder.mirror_dir();
    fs::remove_dir_all(&mirror).expect("remove mirror");
    symlink(&outside, &mirror).expect("symlink mirror root");

    let report = materialize_mirror(folder).expect("mirror symlink root skip");
    assert_eq!(
        report,
        MirrorReport {
            linked: 0,
            skipped: 8
        }
    );
    assert!(walk_files(&outside).is_empty());
}
