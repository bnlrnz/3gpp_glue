#![allow(dead_code)]
//! Shared test support for the synthetic Mirko fixture corpus (S6-05).
//!
//! Helpers locate `fixtures/mirko/` relative to the repository root, load
//! JSON/text fixtures, build deterministic `.xlsx` workbooks, create/seeded
//! synthetic v7 `mirko.sqlite` databases through the real embedded migrations,
//! and inspect synthetic mbox files without network or external tools.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use glue_meetings::db::{open_mirko_db, MirkoDb};
use glue_meetings::migrations::LATEST_SCHEMA_VERSION;
use glue_meetings::policy::SessionPolicy;
use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::{tempdir, TempDir};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

/// Root directory of the synthetic Mirko fixture corpus (`fixtures/mirko`).
pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("fixtures")
        .join("mirko")
}

/// Resolve a fixture path relative to `fixtures/mirko`.
pub fn fixture_path(relative: &str) -> PathBuf {
    fixtures_root().join(relative)
}

/// Read a UTF-8 text fixture relative to `fixtures/mirko`.
pub fn read_fixture_text(relative: &str) -> String {
    let path = fixture_path(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
}

/// Read raw bytes of a fixture relative to `fixtures/mirko`.
pub fn read_fixture_bytes(relative: &str) -> Vec<u8> {
    let path = fixture_path(relative);
    fs::read(&path).unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
}

/// Parse a JSON fixture relative to `fixtures/mirko`.
pub fn read_fixture_json(relative: &str) -> Value {
    let text = read_fixture_text(relative);
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parse fixture {relative} as JSON: {error}"))
}

/// Recursively list files under `root` in deterministic sorted order.
pub fn walk_files(root: &Path) -> Vec<PathBuf> {
    fn visit(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                visit(&path, found);
            } else if path.is_file() {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    visit(root, &mut found);
    found
}

/// List all files in the fixture corpus that are UTF-8 text fixtures
/// (excludes the deterministic binary `.xlsx` workbook).
pub fn text_fixture_files() -> Vec<PathBuf> {
    walk_files(&fixtures_root())
        .into_iter()
        .filter(|path| path.extension().and_then(|value| value.to_str()) != Some("xlsx"))
        .collect()
}

/// Lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Build a template session policy by fixture template name.
pub fn policy_for_template(template: &str) -> SessionPolicy {
    match template {
        "sa3" => SessionPolicy::sa3(),
        "sa2" => SessionPolicy::sa2(),
        "sa1" => SessionPolicy::sa1(),
        other => panic!("unknown policy template {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Deterministic synthetic .xlsx builder
// ---------------------------------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
</styleSheet>
"#;

/// One sheet for [`build_xlsx_stored`]: name plus row-major inline strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XlsxSheet {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

impl XlsxSheet {
    pub fn new(name: impl Into<String>, rows: Vec<Vec<String>>) -> Self {
        Self {
            name: name.into(),
            rows,
        }
    }
}

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn column_name(mut index: usize) -> String {
    let mut name = Vec::new();
    loop {
        name.push(b'A' + (index % 26) as u8);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    name.reverse();
    String::from_utf8(name).expect("column name is ASCII")
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer
            .start_file(name.as_str(), options)
            .expect("start deterministic zip member");
        writer
            .write_all(data)
            .expect("write deterministic zip member");
    }
    writer
        .finish()
        .expect("finish deterministic zip")
        .into_inner()
}

/// Build a deterministic synthetic `.xlsx` archive with inline string cells.
///
/// ZIP entries use `Stored` compression and the fixed 1980-01-01 epoch, so
/// identical sheets always produce identical bytes. Excel row numbers are
/// 1-based; blank cells are emitted as empty inline strings.
pub fn build_xlsx_stored(sheets: &[XlsxSheet]) -> Vec<u8> {
    let mut content_types = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
"#,
    );
    for index in 0..sheets.len() {
        content_types.push_str(&format!(
            "  <Override PartName=\"/xl/worksheets/sheet{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\n",
            index + 1
        ));
    }
    content_types.push_str("</Types>\n");

    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;

    let mut workbook = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
"#,
    );
    let mut workbook_rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
"#,
    );
    for (index, sheet) in sheets.iter().enumerate() {
        let id = index + 1;
        workbook.push_str(&format!(
            "    <sheet name=\"{}\" sheetId=\"{id}\" r:id=\"rId{id}\"/>\n",
            xml_escape(&sheet.name)
        ));
        workbook_rels.push_str(&format!(
            "  <Relationship Id=\"rId{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{id}.xml\"/>\n"
        ));
    }
    workbook.push_str("  </sheets>\n</workbook>\n");
    let styles_id = sheets.len() + 1;
    workbook_rels.push_str(&format!(
        "  <Relationship Id=\"rId{styles_id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\n</Relationships>\n"
    ));

    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("[Content_Types].xml".to_owned(), content_types.into_bytes()),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.into_bytes()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.into_bytes(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
    ];

    for (index, sheet) in sheets.iter().enumerate() {
        let mut data = String::new();
        for (row_index, row) in sheet.rows.iter().enumerate() {
            let row_number = row_index + 1;
            data.push_str(&format!("<row r=\"{row_number}\">"));
            for (column_index, value) in row.iter().enumerate() {
                let reference = format!("{}{}", column_name(column_index), row_number);
                data.push_str(&format!(
                    "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                    xml_escape(value)
                ));
            }
            data.push_str("</row>");
        }
        let sheet_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\n  <sheetData>{data}</sheetData>\n</worksheet>\n"
        );
        entries.push((
            format!("xl/worksheets/sheet{}.xml", index + 1),
            sheet_xml.into_bytes(),
        ));
    }
    zip_entries(&entries)
}

/// Load the `allocation_rows.json` sheets into XlsxSheet structs.
pub fn allocation_sheets_from_fixture() -> Vec<XlsxSheet> {
    let value = read_fixture_json("agenda/allocation_rows.json");
    let sheets = value["sheets"]
        .as_array()
        .expect("allocation_rows.json sheets array");
    sheets
        .iter()
        .map(|sheet| {
            let name = sheet["name"].as_str().expect("sheet name").to_owned();
            let rows = sheet["rows"]
                .as_array()
                .expect("sheet rows array")
                .iter()
                .map(|row| {
                    row.as_array()
                        .expect("row array")
                        .iter()
                        .map(|cell| cell.as_str().expect("string cell").to_owned())
                        .collect()
                })
                .collect();
            XlsxSheet::new(name, rows)
        })
        .collect()
}

/// Deterministic bytes for `agenda/allocation_synthetic.xlsx`.
pub fn allocation_workbook_bytes() -> Vec<u8> {
    build_xlsx_stored(&allocation_sheets_from_fixture())
}

// ---------------------------------------------------------------------------
// Synthetic v7 Mirko database builder
// ---------------------------------------------------------------------------

/// Isolated temporary meeting folder containing a migrated v7 `mirko.sqlite`.
pub struct SyntheticMeetingDb {
    _temp: TempDir,
    folder: PathBuf,
    db_path: PathBuf,
}

impl SyntheticMeetingDb {
    /// Create a fresh empty meeting folder and migrate its database to the
    /// latest embedded schema version (v7 with embedded migrations 0001..0007).
    pub fn empty() -> Self {
        let temp = tempdir().expect("create temporary fixture directory");
        let folder = temp.path().join("SA3-900");
        fs::create_dir_all(&folder).expect("create synthetic meeting folder");
        let db_path = folder.join("mirko.sqlite");
        let db = open_mirko_db(&db_path).expect("open and migrate synthetic v7 database");
        let version = db
            .current_schema_version()
            .expect("read synthetic schema version");
        assert_eq!(
            version, LATEST_SCHEMA_VERSION,
            "synthetic DB must be at latest embedded schema version"
        );
        db.validate_schema().expect("validated synthetic v7 schema");
        Self {
            _temp: temp,
            folder,
            db_path,
        }
    }

    /// Create an empty v7 database and seed deterministic synthetic rows.
    pub fn seeded() -> Self {
        let meeting = Self::empty();
        seed_synthetic_meeting(&meeting.connect_writable());
        meeting
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn db(&self) -> MirkoDb {
        MirkoDb::new(&self.db_path)
    }

    pub fn connect_writable(&self) -> Connection {
        self.db().connect().expect("connect writable synthetic DB")
    }

    pub fn connect_read_only(&self) -> Connection {
        self.db()
            .connect_read_only()
            .expect("connect read-only synthetic DB")
    }
}

/// Seed synthetic fictional rows across the v7 schema. Timestamps are fixed
/// so later snapshot/lineage/export tests can normalize or pin them.
pub fn seed_synthetic_meeting(conn: &Connection) {
    conn.execute_batch(
        r#"
        INSERT INTO meeting_meta(key, value) VALUES
            ('meeting_id', 'SA3#900'),
            ('title', 'SA3#900 Synthetic Fictional Meeting');
        INSERT INTO sync_state(
            source_kind, endpoint_id, last_attempt_at, last_success_at,
            last_error, next_due_at, health
        ) VALUES (
            'ftp', 'ftps://ftp.example.invalid:2121/Meetings_3GPP_SYNC/SA3',
            '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:05.000Z',
            NULL, '2026-10-16T12:10:00.000Z', 'ok'
        );
        INSERT INTO blob(hash, size) VALUES
            ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 123),
            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 456);
        INSERT INTO remote_entry(
            endpoint_id, path, name, size, mtime, last_blob_hash, fetch_state
        ) VALUES (
            'ftps://ftp.example.invalid:2121/Meetings_3GPP_SYNC/SA3',
            '/Inbox/', 'agenda_synthetic.htm', 123,
            '2026-10-16T11:00:00.000Z',
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            'cached'
        );
        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, source_kind, endpoint_id, status, raw_meta
        ) VALUES (
            1, 'agenda', 'Inbox/agenda_synthetic.htm', 'agenda_synthetic.htm',
            NULL, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            123, '2026-10-16T11:00:00.000Z', 'ftp',
            'ftps://ftp.example.invalid:2121/Meetings_3GPP_SYNC/SA3',
            'present', NULL
        );
        INSERT INTO artifact(
            id, kind, logical_path, filename, tdoc_number, blob_hash,
            remote_size, remote_mtime, source_kind, endpoint_id, status, raw_meta
        ) VALUES (
            2, 'working_draft', 'Inbox/Drafts/draft_S3-269001-r1.docx',
            'draft_S3-269001-r1.docx', NULL,
            'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
            456, '2026-10-16T11:30:00.000Z', 'ftp',
            'ftps://ftp.example.invalid:2121/Meetings_3GPP_SYNC/SA3',
            'present', NULL
        );
        INSERT INTO artifact_observation(
            id, artifact_id, observed_at, remote_size, blob_hash, change_kind
        ) VALUES (
            1, 1, '2026-10-16T12:00:00.000Z', 123,
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            'added'
        );
        INSERT INTO ingest_run(
            id, kind, endpoint_id, path, fetched_at, content_hash, row_count, status
        ) VALUES (
            1, 'agenda', 'ftps://ftp.example.invalid:2121/Meetings_3GPP_SYNC/SA3',
            '/Inbox/agenda_synthetic.htm', '2026-10-16T12:00:00.000Z',
            'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
            22, 'ok'
        );
        INSERT INTO tdoc(
            tdoc_number, agenda_item, topic, title, source, type, for_action,
            avail, treated, treated_note, decision, state_source,
            first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta
        ) VALUES (
            'S3-269001', '5.1', 'Synthetic security topics',
            'Baseline CR on fictional interface', 'Firma Alpha', 'CR',
            'Approval', 1, 1, 'Delegates to check the fictional LS.',
            'revised', 'agenda', '2026-10-16T12:00:00.000Z',
            '2026-10-16T12:00:00.000Z', 1, 0, NULL
        );
        INSERT INTO tdoc(
            tdoc_number, agenda_item, topic, title, source, type, for_action,
            avail, treated, treated_note, decision, state_source,
            first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta
        ) VALUES (
            'S3-269002', '5.1', 'Synthetic security topics',
            'Revision CR on fictional interface', 'Firma Beta', 'CR',
            'Decision', 1, 1, NULL, 'agreed', 'agenda',
            '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 0, 0, NULL
        );
        INSERT INTO tracked_tdoc(tdoc_number, added_at, added_by, origin)
            VALUES ('S3-269001', '2026-10-16T12:00:00.000Z', 'synthetic-operator', 'manual');
        INSERT INTO assertion(
            id, subject_kind, subject_ref, predicate, object_kind, object_ref,
            value, source, source_ref, confidence, verified, active, muted,
            observed_at, detail
        ) VALUES (
            1, 'tdoc', 'S3-269002', 'revision_of', 'tdoc', 'S3-269001',
            NULL, 'agenda', 'agenda_synthetic.htm', 1.0, 1, 1, 0,
            '2026-10-16T12:00:00.000Z', 'Synthetic lineage edge'
        );
        INSERT INTO conflict(
            id, predicate, subject_ref, assertion_ids, status, resolution,
            created_at, resolved_at
        ) VALUES (
            1, 'revision_of', 'S3-269002', '1', 'open', NULL,
            '2026-10-16T12:01:00.000Z', NULL
        );
        INSERT INTO note(
            id, target_kind, target_ref, body, author, source,
            created_at, updated_at
        ) VALUES (
            1, 'tdoc', 'S3-269001', 'Synthetic clarify note',
            'synthetic-operator', 'user',
            '2026-10-16T12:02:00.000Z', '2026-10-16T12:02:00.000Z'
        );
        INSERT INTO thread(id, root_message_id, normalized_subject)
            VALUES (1, 'msg-sa3-900-001@mail.example.invalid', 'fictional thread');
        INSERT INTO email(
            id, message_id, thread_id, subject, from_addr, to_addrs, cc_addrs,
            date_utc, agenda_item, meeting_id, body_blob_hash, raw_blob_hash,
            ingested_at, inference
        ) VALUES (
            1, 'msg-sa3-900-001@mail.example.invalid', 1,
            '[SA3#900][S3-269001] Draft CR on fictional API',
            'Alice Example <alice@test.invalid>',
            'SA3 Delegates <delegates@example.invalid>', NULL,
            '2026-10-12T09:00:00.000000Z', NULL, 'SA3#900',
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
            '2026-10-16T12:00:00.000Z', '{"synthetic":true}'
        );
        INSERT INTO email_mention(email_id, tdoc_number, scope, confidence)
            VALUES (1, 'S3-269001', 'subject', 0.9);
        INSERT INTO user_action(id, action, target_kind, target_ref, detail, created_at)
            VALUES (
                1, 'note.added', 'tdoc', 'S3-269001', 'Synthetic action',
                '2026-10-16T12:03:00.000Z'
            );
        INSERT INTO node_status(target_kind, target_ref, status, updated_at)
            VALUES ('tdoc', 'S3-269001', 'Clarify', '2026-10-16T12:02:00.000Z');
        INSERT INTO hidden_node(target_kind, target_ref, hidden_at)
            VALUES ('tdoc', 'S3-269002', '2026-10-16T12:04:00.000Z');
        INSERT INTO notification_seen(ref, seen_at)
            VALUES ('conflict:1', '2026-10-16T12:05:00.000Z');
        INSERT INTO tdoc_fts(tdoc_number, title)
            VALUES ('S3-269001', 'Baseline CR on fictional interface');
        INSERT INTO email_fts(message_id, body)
            VALUES (
                'msg-sa3-900-001@mail.example.invalid',
                'Synthetic fictional email body about S3-269002'
            );
        "#,
    )
    .expect("seed synthetic v7 database rows");
}

// ---------------------------------------------------------------------------
// Synthetic mbox inspection helpers
// ---------------------------------------------------------------------------

/// One message split out of a synthetic mbox file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MboxMessage {
    pub envelope_line: String,
    pub raw: String,
    pub headers: BTreeMap<String, Vec<String>>,
    pub body: String,
}

impl MboxMessage {
    pub fn header(&self, name: &str) -> Option<&str> {
        let key = name.to_ascii_lowercase();
        self.headers
            .get(&key)
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    pub fn message_id(&self) -> Option<&str> {
        self.header("message-id")
    }
}

fn parse_mbox_headers(header_block: &str) -> BTreeMap<String, Vec<String>> {
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    for line in header_block.lines() {
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some((name, value)) = current.as_mut() {
                value.push(' ');
                value.push_str(rest.trim());
                headers.insert(name.clone(), vec![value.clone()]);
            }
            continue;
        }
        if let Some((name, value)) = current.take() {
            headers.insert(name, vec![value]);
        }
        if let Some((name, value)) = line.split_once(':') {
            current = Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    if let Some((name, value)) = current {
        headers.insert(name, vec![value]);
    }
    headers
}

/// Split a simple synthetic mbox into messages.
///
/// A new message begins on a `From ` envelope line at the start of the file or
/// immediately after a blank line. The fixture bodies do not contain unescaped
/// `From ` lines; this helper is for test validation, not production parsing.
pub fn split_mbox(text: &str) -> Vec<MboxMessage> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut previous_blank = true;
    for line in text.split_inclusive('\n') {
        let is_envelope = line.starts_with("From ") && (current.is_empty() || previous_blank);
        if is_envelope && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        previous_blank = line.trim_end_matches('\n').is_empty();
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
        .into_iter()
        .filter(|chunk| !chunk.trim().is_empty())
        .map(|raw| {
            let (envelope_line, remainder) = raw
                .split_once('\n')
                .map(|(first, rest)| (first.trim_end_matches('\r').to_owned(), rest))
                .unwrap_or((raw.trim_end().to_owned(), ""));
            let (header_block, body) = remainder.split_once("\n\n").unwrap_or((remainder, ""));
            let headers = parse_mbox_headers(header_block);
            let body = body.to_owned();
            MboxMessage {
                envelope_line,
                raw,
                headers,
                body,
            }
        })
        .collect()
}
