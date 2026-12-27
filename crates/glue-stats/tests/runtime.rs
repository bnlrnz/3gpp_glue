//! Stats runtime, typed operations, locking/events and status manifest tests
//! (P4-17a). All tests are offline and use synthetic snapshots/workbooks.

use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use chrono::{DateTime, Utc};
use glue_core::config::{Config, Role};
use glue_core::lock::ResourceLock;
use glue_core::ops::OperationStatus;
use glue_core::INTERRUPTED_ERROR;
use glue_stats::control::STATS_SOURCE;
use glue_stats::db::{validate_stats_database, StatsDb};
use glue_stats::fetch::{
    FetchError, MeetingsFetchOptions, ParticipantsFetchOptions, PortalTransport,
};
use glue_stats::ingest::IngestOptions;
use glue_stats::recipes::{
    ContributionChartRecipe, CountryContributionsParams, CountryPieParams, Recipe,
    RecipeExecutionContext, Sa3PlotParams,
};
use glue_stats::runs::RunStatus;
use glue_stats::sa3::REQUIRED_COLUMNS;
use glue_stats::schema::ensure_stats_schema;
use glue_stats::settings::{StatsPaths, StatsSettings};
use glue_stats::status::{
    collect_status, StatsLastFetch, STATS_CAPABILITIES, STATS_ROLE, STATS_STATUS_NAME,
};
use glue_stats::{
    bounded_message, OP_FETCH_MEETINGS, OP_FETCH_PARTICIPANTS, OP_INGEST, OP_LEGACY_IMPORT,
    OP_PRUNE, OP_RECIPE, OP_RESOLVE_APPLY, OP_RESOLVE_EXPORT, STATS_DB_RESOURCE,
    STATS_RUNS_RESOURCE,
};
use glue_stats::{ResolveApplyOptions, ResolveExportOptions, StatsOpsError, StatsRuntime};
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

type TestResult = Result<(), Box<dyn Error>>;

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .expect("valid timestamp")
        .with_timezone(&Utc)
}

fn config_for(state_root: &Path) -> Config {
    Config {
        role: Role::Stats,
        state_dir: state_root.to_path_buf(),
        public_listener: None,
        internal_listener: state_root.join("stats.sock"),
        auth: None,
        hub: None,
        specs: None,
        scas: None,
        stats: None,
        sa3: None,
        meetings: None,
    }
}

fn settings_for(state_root: &Path) -> StatsSettings {
    StatsSettings {
        paths: StatsPaths::from_config(&config_for(state_root)),
    }
}

fn runtime_for(state_root: &Path) -> StatsRuntime {
    StatsRuntime::from_config(&config_for(state_root)).expect("runtime")
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn meeting_json(id: i64, short_title: &str, start: &str) -> Value {
    json!({
        "Id": id,
        "TBId": 369,
        "TB": "3GPP SA 3",
        "Type": "OR",
        "Title": short_title,
        "ShortTitle": short_title,
        "StartDate": start,
        "EndDate": start,
        "Location": "Toulouse",
        "DocCount": 42,
        "Status": "New",
        "Attendeesf2f": 7
    })
}

fn participant_json(
    participant_id: i64,
    person_id: i64,
    first: &str,
    last: &str,
    org: &str,
    country: &str,
) -> Value {
    json!({
        "ParticipantId": participant_id,
        "PersonId": person_id,
        "Firstname": first,
        "Lastname": last,
        "HiringOrganisation": {
            "ShortName": org,
            "Name": org,
            "Country": { "Name": country }
        },
        "RepresentingOrganisation": {
            "ShortName": org,
            "Name": org,
            "Country": { "Name": country }
        },
        "Role": { "Name": "Delegate" },
        "PresenceType": 2,
        "PresenceStatus": 1,
        "RegistrationDate": "/Date(1704153600000+0100)/",
        "LastPresenceConfirmationDate": "/Date(1704240000000+0100)/"
    })
}

fn write_synthetic_raw(
    raw_dir: &Path,
    meeting_id: i64,
    participant_id: i64,
    person_id: i64,
    org: &str,
    country: &str,
) {
    write_json(
        &raw_dir.join("meetings.json"),
        &json!([meeting_json(
            meeting_id,
            "SA3#109-Toulouse",
            "2024-01-15 00:00:00"
        )]),
    );
    write_json(
        &raw_dir.join(format!("part_{meeting_id}.json")),
        &json!([participant_json(
            participant_id,
            person_id,
            "Alice",
            "Smith",
            org,
            country
        )]),
    );
}

fn open_canonical_readonly(runtime: &StatsRuntime) -> rusqlite::Connection {
    glue_core::db::open_read_only(&runtime.paths().database_path).expect("open canonical read-only")
}

fn count_events(runtime: &StatsRuntime, kind: &str) -> usize {
    runtime
        .list_events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == kind)
        .count()
}

// --- fake portal transport --------------------------------------------------

struct ScriptedTransport {
    responses: VecDeque<Result<Value, FetchError>>,
    calls: Vec<(String, Value)>,
    login_calls: usize,
}

impl ScriptedTransport {
    fn ok(responses: Vec<Value>) -> Self {
        Self {
            responses: responses.into_iter().map(Ok).collect(),
            calls: Vec::new(),
            login_calls: 0,
        }
    }

    fn error(message: &str) -> Self {
        let mut responses = VecDeque::new();
        responses.push_back(Err(FetchError::Transport {
            url: glue_stats::fetch::URL_MEETINGS.to_owned(),
            message: message.to_owned(),
            retryable: false,
        }));
        Self {
            responses,
            calls: Vec::new(),
            login_calls: 0,
        }
    }
}

impl PortalTransport for ScriptedTransport {
    fn login(&mut self) -> Result<(), FetchError> {
        self.login_calls += 1;
        Ok(())
    }

    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, FetchError> {
        self.calls.push((url.to_owned(), body.clone()));
        self.responses.pop_front().unwrap_or_else(|| {
            Err(FetchError::Transport {
                url: url.to_owned(),
                message: "no scripted response".to_owned(),
                retryable: false,
            })
        })
    }
}

// --- synthetic xlsx builder -------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  </cellXfs>
</styleSheet>
"#;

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

fn text_cell(reference: &str, text: &str) -> String {
    format!(
        r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
        xml_escape(text)
    )
}

fn column_letter(index: usize) -> String {
    let mut number = index + 1;
    let mut letters = String::new();
    while number > 0 {
        let remainder = (number - 1) % 26;
        letters.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    letters
}

fn sheet_row(row: usize, cells: &[&str]) -> String {
    let mut xml = format!(r#"<row r="{row}">"#);
    for (column, text) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_letter(column), row);
        xml.push_str(&text_cell(&reference, text));
    }
    xml.push_str("</row>");
    xml
}

fn build_xlsx_rows(headers: &[&str], rows: &[Vec<&str>]) -> Vec<u8> {
    let mut sheet = sheet_row(1, headers);
    for (index, row) in rows.iter().enumerate() {
        sheet.push_str(&sheet_row(index + 2, row));
    }
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>
"#;
    let package_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>
"#;
    let workbook = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="TDoc List" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet}</sheetData>
</worksheet>
"#
    );
    let entries: Vec<(&str, Vec<u8>)> = vec![
        ("[Content_Types].xml", content_types.as_bytes().to_vec()),
        ("_rels/.rels", package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml", workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels",
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml", STYLES_XML.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml", sheet_xml.into_bytes()),
    ];
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(ZipDateTime::default());
        writer.start_file(name, options).unwrap();
        writer.write_all(&data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn write_sa3_workbooks(state_root: &Path) -> TestResult {
    let workbooks_dir = state_root.join("workbooks");
    fs::create_dir_all(&workbooks_dir)?;
    let headers: Vec<&str> = REQUIRED_COLUMNS.to_vec();
    let rows: Vec<Vec<&str>> = vec![
        vec![
            "BSI (DE), Nokia",
            "33.501",
            "CR",
            "approved",
            "SCAS_5G",
            "A",
            "Ben Lorenz",
            "Title 501",
        ],
        vec![
            "Huawei",
            "33.501",
            "CR",
            "agreed",
            "SCAS_5G",
            "B",
            "Other",
            "Huawei doc",
        ],
        vec![
            "Ericsson",
            "33.102",
            "CR",
            "approved",
            "FS_SEC",
            "A",
            "Other",
            "Ericsson doc",
        ],
        vec![
            "Qualcomm, Samsung",
            "33.501",
            "CR",
            "revised",
            "SCAS_5G",
            "B",
            "Other",
            "Qualcomm doc",
        ],
    ];
    fs::write(
        workbooks_dir.join("TDoc_List_Meeting_SA3#109.xlsx"),
        build_xlsx_rows(&headers, &rows),
    )?;
    Ok(())
}

fn seed_canonical_db(path: &Path) -> TestResult {
    let mut conn = glue_core::db::open(path)?;
    ensure_stats_schema(&mut conn)?;
    conn.execute(
        "INSERT INTO meeting(meeting_id, tb_id, tb, group_code, type, title, short_title, \
         start_date, end_date, location, online, doc_count, cancelled, truncated, weight) \
         VALUES (1, 369, '3GPP SA 3', 'SA3', 'OR', 'SA3#109-Toulouse', 'SA3#109-Toulouse', \
         '2024-01-15', '2024-01-16', 'Toulouse', 0, 42, 0, 0, 1.0)",
        [],
    )?;
    conn.execute(
        "INSERT INTO person(person_id, display, first_seen, last_seen) \
         VALUES (1, 'Alice Smith', '2024-01-15', '2024-01-15')",
        [],
    )?;
    conn.execute(
        "INSERT INTO org(org_id, canonical_name, kind) VALUES (1, 'Alpha', 'unknown')",
        [],
    )?;
    conn.execute(
        "INSERT INTO org_ownership(org_id, version, registration_country, owner_country, \
         method, confidence, decided_at, decided_by) \
         VALUES (1, 1, 'Sweden', 'Sweden', 'test', 1.0, '2024-01-01T00:00:00Z', 'test')",
        [],
    )?;
    conn.execute(
        "INSERT INTO attendance(participant_id, person_id, meeting_id, hiring_org_id, \
         representing_org_id, role_raw, role_class, presence_type, presence_confirmed, \
         registration_country, legacy_owner_country, resolution_version) \
         VALUES (1, 1, 1, 1, 1, 'Delegate', 'delegate', 2, 1, 'Sweden', 'Sweden', 1)",
        [],
    )?;
    Ok(())
}

// --- tests ------------------------------------------------------------------

#[test]
fn runtime_from_config_creates_state_and_status_transitions_degraded_to_ok() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("stats-state");
    let config = config_for(&state);
    let runtime = StatsRuntime::from_config(&config)?;
    let paths = runtime.paths().clone();

    assert_eq!(paths.state_dir, state);
    assert!(paths.control_db_path.is_file());
    assert!(paths.lock_dir.is_dir());
    assert!(paths.snapshots_dir.is_dir());
    assert!(paths.resolution_dir.is_dir());
    assert!(paths.artifacts_dir.join("runs").is_dir());
    assert!(paths.artifacts_dir.join("runs").join(".staging").is_dir());

    let wrong_role = Config {
        role: Role::Hub,
        ..config_for(&state)
    };
    assert!(matches!(
        StatsRuntime::from_config(&wrong_role),
        Err(StatsOpsError::Config(_))
    ));

    let injected_now = ts("2026-01-01T00:00:00Z");
    let degraded = runtime.status(Some(injected_now));
    assert!(!degraded.health.ok);
    assert_eq!(degraded.name, STATS_STATUS_NAME);
    assert_eq!(degraded.role, STATS_ROLE);
    assert_eq!(degraded.version, env!("CARGO_PKG_VERSION"));
    assert!(degraded
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("stats database missing")));
    assert_eq!(
        degraded.data.updated_at.as_deref(),
        Some("2026-01-01T00:00:00.000Z")
    );
    assert_eq!(
        degraded.data.counts.get("recipes").copied(),
        Some(glue_stats::RECIPE_NAMES.len() as u64)
    );
    assert_eq!(degraded.data.counts.get("runs"), Some(&0));
    assert_eq!(degraded.data.counts.get("artifacts"), Some(&0));
    assert!(!degraded.data.counts.contains_key("meetings"));
    assert_eq!(degraded.capabilities.len(), STATS_CAPABILITIES.len());
    assert!(degraded.capabilities.iter().any(|value| value == "fetch"));
    assert!(degraded.capabilities.iter().any(|value| value == "recipes"));
    assert_eq!(degraded.links.status, "/internal/v1/stats/status");
    assert_eq!(degraded.links.artifacts, "/internal/v1/stats/artifacts");

    write_synthetic_raw(
        &paths.snapshots_dir,
        109,
        1001,
        501,
        "Brand New Unknown Startup",
        "Atlantis",
    );
    let ingest = runtime.ingest(
        &IngestOptions {
            decided_at: Some(ts("2026-01-02T00:00:00Z")),
            ..IngestOptions::default()
        },
        Some("tester"),
    )?;
    assert_eq!(ingest.outcome.meetings, 1);
    assert_eq!(ingest.outcome.persons, 1);
    assert_eq!(ingest.outcome.orgs, 1);
    assert_eq!(ingest.outcome.attendance, 1);
    assert!(runtime.operation(ingest.operation_id)?.is_some());
    let ingest_op = runtime.operation(ingest.operation_id)?.unwrap();
    assert_eq!(ingest_op.kind, OP_INGEST);
    assert_eq!(ingest_op.resource.as_deref(), Some(STATS_DB_RESOURCE));
    assert_eq!(ingest_op.status, OperationStatus::Succeeded);
    assert!(ingest_op.result.is_some());
    assert_eq!(count_events(&runtime, OP_INGEST), 1);
    let event = runtime
        .events_for_operation(ingest.operation_id, 10)?
        .into_iter()
        .find(|event| event.kind == OP_INGEST)
        .expect("ingest success event");
    assert_eq!(event.source, STATS_SOURCE);
    assert_eq!(event.severity, glue_core::Severity::Info);
    assert_eq!(event.payload["meetings"], 1);
    assert_eq!(event.payload["operation_id"], ingest.operation_id);
    assert!(runtime.paths().database_path.is_file());
    let validation = validate_stats_database(&runtime.paths().database_path)?;
    assert_eq!(validation.meeting_count, 1);

    let healthy = runtime.status(Some(injected_now));
    assert!(healthy.health.ok, "{:?}", healthy.health.degraded_reasons);
    assert_eq!(healthy.health.detail, "Stats state is healthy");
    assert_eq!(healthy.health.degraded_reasons, Vec::<String>::new());
    assert_eq!(healthy.data.counts.get("meetings"), Some(&1));
    assert_eq!(healthy.data.counts.get("persons"), Some(&1));
    assert_eq!(healthy.data.counts.get("orgs"), Some(&1));
    assert_eq!(healthy.data.counts.get("attendance"), Some(&1));
    assert_eq!(healthy.data.counts.get("operations"), Some(&1));
    assert_eq!(
        healthy.data.updated_at.as_deref(),
        Some("2026-01-01T00:00:00.000Z")
    );
    Ok(())
}

#[test]
fn fetch_meetings_and_participants_persist_snapshots_fetch_log_and_events() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);
    let paths = runtime.paths().clone();

    let mut transport = ScriptedTransport::ok(vec![json!([meeting_json(
        109,
        "SA3#109-Toulouse",
        "2024-01-15 00:00:00"
    )])]);
    let options = MeetingsFetchOptions::new("2024-01-01", "2024-02-01");
    let fetched = runtime.fetch_meetings(&mut transport, &options, Some("tester"))?;
    assert_eq!(transport.login_calls, 1);
    assert_eq!(transport.calls.len(), 1);
    assert_eq!(fetched.outcome.pages, 1);
    assert_eq!(fetched.outcome.fetched, 1);
    assert_eq!(fetched.outcome.entries, 1);
    assert!(fetched.outcome.path.is_file());
    assert!(fetched.outcome.snapshot_id.is_some());
    let op = runtime.operation(fetched.operation_id)?.unwrap();
    assert_eq!(op.kind, OP_FETCH_MEETINGS);
    assert_eq!(op.status, OperationStatus::Succeeded);
    let event = runtime
        .events_for_operation(fetched.operation_id, 10)?
        .into_iter()
        .find(|event| event.kind == OP_FETCH_MEETINGS)
        .expect("meeting fetch event");
    assert_eq!(event.source, STATS_SOURCE);
    assert_eq!(event.payload["entries"], 1);
    assert_eq!(event.payload["operation_id"], fetched.operation_id);

    let canonical = open_canonical_readonly(&runtime);
    let snapshot = glue_stats::snapshots::get_latest_snapshot(&canonical, "meetings", "meetings")?
        .expect("meeting snapshot");
    assert!(snapshot.body.contains("SA3#109-Toulouse"));
    let fetch_log = glue_stats::snapshots::latest_fetch_log(&canonical, "meetings", "meetings")?
        .expect("meeting fetch log");
    assert_eq!(fetch_log.status, "ok");

    let mut participants_transport = ScriptedTransport::ok(vec![json!([participant_json(
        1001, 501, "Alice", "Smith", "ERICSSON", "SWEDEN"
    )])]);
    let participants = runtime.fetch_participants(
        &mut participants_transport,
        &ParticipantsFetchOptions::default(),
        Some("tester"),
    )?;
    assert_eq!(participants_transport.login_calls, 1);
    assert_eq!(participants.outcome.written, 1);
    assert_eq!(participants.outcome.skipped, 0);
    assert_eq!(participants.outcome.pages, 1);
    assert!(paths.snapshots_dir.join("part_109.json").is_file());
    let part_snapshot =
        glue_stats::snapshots::get_latest_snapshot(&canonical, "participants", "109")?
            .expect("participant snapshot");
    assert!(part_snapshot.body.contains("ERICSSON"));
    let part_log = glue_stats::snapshots::latest_fetch_log(&canonical, "participants", "109")?
        .expect("participant fetch log");
    assert_eq!(part_log.status, "ok");
    assert_eq!(count_events(&runtime, OP_FETCH_PARTICIPANTS), 1);

    // Skip existing participant files unless refresh is requested; no request
    // is made so an empty response script is safe.
    let mut skip_transport = ScriptedTransport::ok(Vec::new());
    let skipped = runtime.fetch_participants(
        &mut skip_transport,
        &ParticipantsFetchOptions::default(),
        Some("tester"),
    )?;
    assert_eq!(skipped.outcome.written, 0);
    assert_eq!(skipped.outcome.skipped, 1);
    assert_eq!(skipped.outcome.pages, 0);
    assert!(skip_transport.calls.is_empty());
    let skip_log = glue_stats::snapshots::latest_fetch_log(&canonical, "participants", "109")?
        .expect("participant skip log");
    assert_eq!(skip_log.status, "skip");

    // Refresh overwrites the raw file and appends a fresh snapshot/fetch log.
    let mut refresh_transport = ScriptedTransport::ok(vec![json!([participant_json(
        1002, 502, "Bob", "Jones", "NOKIA", "FINLAND"
    )])]);
    let refreshed = runtime.fetch_participants(
        &mut refresh_transport,
        &ParticipantsFetchOptions {
            include_all: false,
            refresh: true,
        },
        Some("tester"),
    )?;
    assert_eq!(refreshed.outcome.written, 1);
    assert_eq!(refresh_transport.calls.len(), 1);

    // Transport failure records a failed operation and failure event.
    let mut failing = ScriptedTransport::error("offline test failure");
    let error = runtime
        .fetch_meetings(&mut failing, &options, Some("tester"))
        .unwrap_err();
    assert!(matches!(error, StatsOpsError::Fetch(_)));
    let failed_ops: Vec<_> = runtime
        .list_operations(20)?
        .into_iter()
        .filter(|op| op.kind == OP_FETCH_MEETINGS && op.status == OperationStatus::Failed)
        .collect();
    assert_eq!(failed_ops.len(), 1);
    let failed = &failed_ops[0];
    assert!(failed
        .error
        .as_deref()
        .unwrap()
        .contains("offline test failure"));
    assert_eq!(
        count_events(&runtime, &format!("{OP_FETCH_MEETINGS}.failed")),
        1
    );
    let failed_event = runtime
        .events_for_operation(failed.id, 10)?
        .into_iter()
        .find(|event| event.kind == format!("{OP_FETCH_MEETINGS}.failed"))
        .expect("failed fetch event");
    assert_eq!(failed_event.severity, glue_core::Severity::Error);
    assert!(failed_event.payload["error"]
        .as_str()
        .unwrap()
        .contains("offline test failure"));

    // The status manifest surfaces the latest fetch log and degraded health
    // due to the recorded failed operation.
    let status = runtime.status(Some(ts("2026-01-03T00:00:00Z")));
    assert!(!status.health.ok);
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("unhealthy operations")));
    let last_fetch: &StatsLastFetch = status.last_fetch.as_ref().expect("last fetch");
    assert_eq!(last_fetch.kind, "meetings");
    assert_eq!(last_fetch.status, "error");
    Ok(())
}

#[test]
fn ingest_failure_records_failed_operation_and_leaves_database_intact() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);
    let paths = runtime.paths().clone();
    write_synthetic_raw(&paths.snapshots_dir, 109, 1001, 501, "ERICSSON", "SWEDEN");
    let options = IngestOptions {
        decided_at: Some(ts("2026-01-02T00:00:00Z")),
        ..IngestOptions::default()
    };
    let first = runtime.ingest(&options, Some("tester"))?;
    assert_eq!(first.outcome.meetings, 1);
    assert_eq!(first.outcome.unresolved, 0);
    let before = fs::read(&paths.database_path)?;

    // Corrupt raw participant snapshot: atomic rebuild failure must leave the
    // canonical database byte-identical and record a failed op/event.
    fs::write(
        paths.snapshots_dir.join("part_109.json"),
        b"{ not valid json",
    )?;
    let error = runtime.ingest(&options, Some("tester")).unwrap_err();
    assert!(matches!(error, StatsOpsError::Ingest(_)));
    let after = fs::read(&paths.database_path)?;
    assert_eq!(before, after, "failed ingest must not modify canonical DB");
    let failed = runtime
        .list_operations(10)?
        .into_iter()
        .find(|op| op.kind == OP_INGEST && op.status == OperationStatus::Failed)
        .expect("failed ingest operation");
    assert!(failed.error.as_deref().unwrap().contains("malformed JSON"));
    let failed_event = runtime
        .events_for_operation(failed.id, 20)?
        .into_iter()
        .find(|event| event.kind == format!("{OP_INGEST}.failed"))
        .expect("failed ingest event");
    assert_eq!(failed_event.source, STATS_SOURCE);
    assert_eq!(failed_event.severity, glue_core::Severity::Error);
    assert!(failed_event.payload["error"].as_str().is_some());

    // Missing raw snapshots are a clear degraded/error result.
    fs::remove_file(paths.snapshots_dir.join("meetings.json"))?;
    let missing = runtime.ingest(&options, Some("tester")).unwrap_err();
    assert!(matches!(
        missing,
        StatsOpsError::Ingest(glue_stats::ingest::IngestError::MissingMeetings { .. })
    ));
    assert_eq!(fs::read(&paths.database_path)?, before);

    // Restoring valid snapshots succeeds, proving the failed attempt released
    // its database lock.
    write_synthetic_raw(&paths.snapshots_dir, 109, 1001, 501, "ERICSSON", "SWEDEN");
    let recovered = runtime.ingest(&options, Some("tester"))?;
    assert_eq!(recovered.outcome.meetings, 1);

    // The status manifest reports failed operations as degraded.
    let status = runtime.status(Some(ts("2026-01-03T00:00:00Z")));
    assert!(!status.health.ok);
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("unhealthy operations")));
    Ok(())
}

#[test]
fn resolution_export_apply_records_operations_and_confines_paths() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);
    let paths = runtime.paths().clone();
    write_synthetic_raw(
        &paths.snapshots_dir,
        109,
        1001,
        501,
        "Brand New Unknown Startup",
        "Atlantis",
    );
    runtime.ingest(
        &IngestOptions {
            decided_at: Some(ts("2026-01-02T00:00:00Z")),
            ..IngestOptions::default()
        },
        Some("tester"),
    )?;

    let export = runtime.export_review(&ResolveExportOptions::default(), Some("tester"))?;
    assert_eq!(export.outcome.version, 1);
    assert_eq!(export.outcome.rows, 1);
    assert_eq!(export.outcome.path, paths.resolution_dir.join("review.csv"));
    let text = fs::read_to_string(&export.outcome.path)?;
    assert!(text.starts_with("org_id,name,attendance,registration_country,country,note\r\n"));
    assert!(text.contains("Brand New Unknown Startup"));
    assert_eq!(count_events(&runtime, OP_RESOLVE_EXPORT), 1);
    let export_op = runtime.operation(export.operation_id)?.unwrap();
    assert_eq!(export_op.kind, OP_RESOLVE_EXPORT);
    assert_eq!(export_op.status, OperationStatus::Succeeded);
    assert_eq!(export_op.resource.as_deref(), Some("resolve"));

    // Fill the reviewer's country decision in the exported CSV.
    let mut updated = String::new();
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            updated.push_str(line);
            updated.push_str("\r\n");
        } else if line.contains("Brand New Unknown Startup") {
            let prefix = line.strip_suffix(",,").expect("empty country/note");
            updated.push_str(prefix);
            updated.push_str(",SWEDEN,\r\n");
        } else {
            updated.push_str(line);
            updated.push_str("\r\n");
        }
    }
    fs::write(&export.outcome.path, updated)?;

    let decided_at = ts("2026-02-02T03:04:05Z");
    let apply = runtime.apply_review(
        &ResolveApplyOptions {
            now: Some(decided_at),
            ..ResolveApplyOptions::default()
        },
        Some("tester"),
    )?;
    assert_eq!(apply.outcome.decisions, 1);
    assert_eq!(apply.outcome.version, 1);
    assert_eq!(
        apply.outcome.overrides_path,
        paths.resolution_dir.join("overrides.csv")
    );
    let overrides = fs::read_to_string(&apply.outcome.overrides_path)?;
    assert!(overrides.contains("Brand New Unknown Startup,SWEDEN,review"));
    assert_eq!(count_events(&runtime, OP_RESOLVE_APPLY), 1);
    let apply_op = runtime.operation(apply.operation_id)?.unwrap();
    assert_eq!(apply_op.kind, OP_RESOLVE_APPLY);
    assert_eq!(apply_op.status, OperationStatus::Succeeded);

    let conn = open_canonical_readonly(&runtime);
    let (owner, method, decided_by, decided_at_db): (Option<String>, String, String, String) = conn
        .query_row(
            "SELECT oo.owner_country, oo.method, oo.decided_by, oo.decided_at
             FROM org_ownership oo JOIN org o ON o.org_id = oo.org_id
             WHERE o.canonical_name = 'Brand New Unknown Startup' AND oo.version = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    assert_eq!(owner.as_deref(), Some("Sweden"));
    assert_eq!(method, "review");
    assert_eq!(decided_by, "review");
    assert_eq!(decided_at_db, "2026-02-02T03:04:05+00:00");

    // Paths outside the Stats state directory are rejected.
    let outside = dir.path().join("outside-review.csv");
    let rejected = runtime.export_review(
        &ResolveExportOptions {
            out_path: Some(outside.clone()),
            ..ResolveExportOptions::default()
        },
        Some("tester"),
    );
    assert!(matches!(rejected, Err(StatsOpsError::InvalidArgument(_))));
    assert!(!outside.exists());
    assert!(count_events(&runtime, &format!("{OP_RESOLVE_EXPORT}.failed")) >= 1);
    Ok(())
}

#[test]
fn recipe_execution_loads_inputs_reuses_runs_and_updates_status() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);
    let paths = runtime.paths().clone();
    seed_canonical_db(&paths.database_path)?;
    write_sa3_workbooks(&state)?;

    let recipe = Recipe::CountryPie(CountryPieParams {
        version: 1,
        top: 5,
        dpi: 40,
        figsize: (4.0, 3.0),
        ..CountryPieParams::default()
    });
    let context = RecipeExecutionContext::new(ts("2026-03-01T00:00:00Z"));
    let first = runtime.run_recipe(&recipe, &context, Some("tester"))?;
    assert!(!first.outcome.reused);
    assert_eq!(first.outcome.run.status, RunStatus::Succeeded);
    assert!(first
        .outcome
        .artifact_names()
        .contains(&"country_shares.png"));
    let manifest_path = runtime.run_store().manifest_path(first.outcome.run_id())?;
    assert!(manifest_path.is_file());
    assert!(manifest_path.to_string_lossy().contains("artifacts/runs"));
    let manifest = runtime.run_store().get_manifest(first.outcome.run_id())?;
    assert_eq!(manifest, first.outcome.manifest);
    let op = runtime.operation(first.operation_id)?.unwrap();
    assert_eq!(op.kind, OP_RECIPE);
    assert_eq!(op.status, OperationStatus::Succeeded);
    let result: Value = serde_json::from_str(op.result.as_deref().unwrap())?;
    assert_eq!(result["run_id"], first.outcome.run_id());
    assert_eq!(result["reused"], false);
    assert_eq!(result["artifact_count"], first.outcome.artifacts.len());
    let event = runtime
        .events_for_operation(first.operation_id, 10)?
        .into_iter()
        .find(|event| event.kind == OP_RECIPE)
        .expect("recipe event");
    assert_eq!(event.source, STATS_SOURCE);
    assert_eq!(event.payload["run_id"], first.outcome.run_id());
    assert_eq!(event.payload["recipe"], "attendance.country_pie");

    // Same recipe + params reuses the immutable run without rendering again.
    let repeated = runtime.run_recipe(
        &recipe,
        &RecipeExecutionContext::new(ts("2026-03-02T00:00:00Z")),
        Some("tester"),
    )?;
    assert!(repeated.outcome.reused);
    assert_eq!(repeated.outcome.run_id(), first.outcome.run_id());
    assert_eq!(repeated.outcome.artifacts, first.outcome.artifacts);
    assert_eq!(runtime.run_store().count_runs()?, 1);
    assert_eq!(count_events(&runtime, OP_RECIPE), 2);
    let repeated_event = runtime
        .events_for_operation(repeated.operation_id, 10)?
        .into_iter()
        .find(|event| event.kind == OP_RECIPE)
        .expect("repeated recipe event");
    assert_eq!(repeated_event.payload["reused"], true);

    // Explicit force bypasses reuse and creates a fresh immutable run.
    let forced = runtime.run_recipe(
        &recipe,
        &RecipeExecutionContext::new(ts("2026-03-02T12:00:00Z")).with_force(true),
        Some("tester"),
    )?;
    assert!(!forced.outcome.reused);
    assert_ne!(forced.outcome.run_id(), first.outcome.run_id());
    assert_eq!(forced.outcome.run.status, RunStatus::Succeeded);
    assert_eq!(runtime.run_store().count_runs()?, 2);

    // Contribution chart loads SA3 workbooks through runtime state and runs.
    let chart = Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
        CountryContributionsParams {
            top: 5,
            dpi: 40,
            figsize: (5.0, 3.0),
        },
    ));
    let chart_outcome = runtime.run_recipe(
        &chart,
        &RecipeExecutionContext::new(ts("2026-03-03T00:00:00Z")),
        Some("tester"),
    )?;
    assert_eq!(chart_outcome.outcome.run.status, RunStatus::Succeeded);
    assert!(chart_outcome
        .outcome
        .artifact_names()
        .contains(&"country_contributions.png"));
    assert!(chart_outcome
        .outcome
        .artifact_names()
        .contains(&"country_contributions.txt"));

    // SA3 static plot recipe exercises the registry/workbook loader path.
    let plot = Recipe::Sa3Plot(Sa3PlotParams {
        dpi: 40,
        figsize: Some((4.0, 3.0)),
        only: Some(vec!["meetings".to_owned()]),
        ..Sa3PlotParams::default()
    });
    let plot_outcome = runtime.run_recipe(
        &plot,
        &RecipeExecutionContext::new(ts("2026-03-04T00:00:00Z")),
        Some("tester"),
    )?;
    assert_eq!(plot_outcome.outcome.run.status, RunStatus::Succeeded);
    assert!(!plot_outcome.outcome.artifacts.is_empty());

    let injected_now = ts("2026-04-01T00:00:00Z");
    let status = runtime.status(Some(injected_now));
    assert!(status.health.ok, "{:?}", status.health.degraded_reasons);
    assert_eq!(status.data.counts.get("runs"), Some(&4));
    assert!(status.data.counts.get("artifacts").copied().unwrap() >= 4);
    assert_eq!(
        status.data.updated_at.as_deref(),
        Some("2026-03-04T00:00:00.000Z")
    );
    let latest = status.latest_run.expect("latest run");
    assert_eq!(latest.recipe, "sa3.plot");
    assert_eq!(latest.status, "succeeded");
    assert_eq!(latest.created_at, "2026-03-04T00:00:00.000Z");
    assert_eq!(latest.run_id, plot_outcome.outcome.run_id());

    // Without data timestamps the injected clock is used deterministically.
    let empty_state = dir.path().join("empty-state");
    let empty_settings = settings_for(&empty_state);
    let empty_status = collect_status(&empty_settings, Some(injected_now));
    assert_eq!(
        empty_status.data.updated_at.as_deref(),
        Some("2026-04-01T00:00:00.000Z")
    );
    Ok(())
}

#[test]
fn recipe_missing_inputs_return_typed_errors_and_failed_operations() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);

    let recipe = Recipe::CountryPie(CountryPieParams {
        dpi: 40,
        figsize: (4.0, 3.0),
        ..CountryPieParams::default()
    });
    let error = runtime
        .run_recipe(
            &recipe,
            &RecipeExecutionContext::new(ts("2026-03-01T00:00:00Z")),
            Some("tester"),
        )
        .unwrap_err();
    match &error {
        StatsOpsError::MissingInput(message) => {
            assert!(message.contains("canonical Stats database"), "{message}");
        }
        other => panic!("unexpected error: {other}"),
    }
    let failed = runtime
        .list_operations(10)?
        .into_iter()
        .find(|op| op.kind == OP_RECIPE && op.status == OperationStatus::Failed)
        .expect("failed recipe operation");
    assert!(failed
        .error
        .as_deref()
        .unwrap()
        .contains("canonical Stats database"));
    assert_eq!(count_events(&runtime, &format!("{OP_RECIPE}.failed")), 1);

    // Missing SA3 workbooks for a contribution chart.
    let chart = Recipe::ContributionChart(ContributionChartRecipe::CountryContributions(
        CountryContributionsParams::default(),
    ));
    let error = runtime
        .run_recipe(
            &chart,
            &RecipeExecutionContext::new(ts("2026-03-02T00:00:00Z")),
            Some("tester"),
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            StatsOpsError::Sa3(_) | StatsOpsError::MissingInput(_)
        ),
        "unexpected error: {error}"
    );
    assert_eq!(runtime.run_store().count_runs()?, 0);
    Ok(())
}

#[test]
fn legacy_import_and_prune_operations_record_runs_and_events() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let runtime = runtime_for(&state);

    let source_one = dir.path().join("legacy-one");
    fs::create_dir_all(&source_one)?;
    fs::write(source_one.join("chart.png"), b"legacy-png-1")?;
    fs::write(
        source_one.join("chart.txt"),
        b"# chart_class: country_pie\n",
    )?;
    let first = runtime.import_legacy(
        &source_one,
        Some("legacy-fixture"),
        ts("2026-05-01T00:00:00Z"),
        Some("tester"),
    )?;
    assert!(first.outcome.created);
    assert_eq!(first.outcome.run.status, RunStatus::Imported);
    assert_eq!(first.outcome.artifacts.len(), 2);
    let op = runtime.operation(first.operation_id)?.unwrap();
    assert_eq!(op.kind, OP_LEGACY_IMPORT);
    assert_eq!(op.resource.as_deref(), Some(STATS_RUNS_RESOURCE));
    assert_eq!(op.status, OperationStatus::Succeeded);
    assert_eq!(count_events(&runtime, OP_LEGACY_IMPORT), 1);
    let repeated = runtime.import_legacy(
        &source_one,
        Some("legacy-fixture"),
        ts("2026-05-02T00:00:00Z"),
        Some("tester"),
    )?;
    assert!(!repeated.outcome.created);
    assert_eq!(repeated.outcome.run.run_id, first.outcome.run.run_id);

    let source_two = dir.path().join("legacy-two");
    fs::create_dir_all(&source_two)?;
    fs::write(source_two.join("other.png"), b"legacy-png-2")?;
    let second = runtime.import_legacy(
        &source_two,
        Some("legacy-two"),
        ts("2026-05-03T00:00:00Z"),
        Some("tester"),
    )?;
    assert!(second.outcome.created);
    assert_eq!(runtime.run_store().count_runs()?, 2);

    let pruned = runtime.prune_runs(1, Some("tester"))?;
    assert_eq!(pruned.outcome.keep_latest, 1);
    assert_eq!(pruned.outcome.removed_count(), 1);
    assert_eq!(pruned.outcome.kept.len(), 1);
    assert_eq!(runtime.run_store().count_runs()?, 1);
    let removed_id = &pruned.outcome.removed[0].run_id;
    assert!(!runtime.run_store().run_dir(removed_id)?.exists());
    let keep_id = &pruned.outcome.kept[0];
    assert!(runtime.run_store().run_dir(keep_id)?.is_dir());
    let prune_op = runtime.operation(pruned.operation_id)?.unwrap();
    assert_eq!(prune_op.kind, OP_PRUNE);
    assert_eq!(prune_op.status, OperationStatus::Succeeded);
    assert_eq!(count_events(&runtime, OP_PRUNE), 1);
    let prune_event = runtime
        .events_for_operation(pruned.operation_id, 10)?
        .into_iter()
        .find(|event| event.kind == OP_PRUNE)
        .expect("prune event");
    assert_eq!(prune_event.payload["removed_count"], 1);
    Ok(())
}

#[test]
fn lock_contention_fails_cleanly_and_reopen_preserves_state_and_reconciles_orphans() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("state");
    let settings = settings_for(&state);
    let paths = settings.paths.clone();
    let runtime = StatsRuntime::from_settings(settings.clone())?;
    write_synthetic_raw(&paths.snapshots_dir, 109, 1001, 501, "ERICSSON", "SWEDEN");

    let operations_before = runtime.list_operations(100)?.len();
    let events_before = runtime.list_events_after(0, 1000)?.len();
    let held = ResourceLock::acquire(&paths.lock_dir, STATS_DB_RESOURCE)?;
    let error = runtime
        .ingest(&IngestOptions::default(), Some("tester"))
        .unwrap_err();
    match error {
        StatsOpsError::Locked { resource, .. } => assert_eq!(resource, STATS_DB_RESOURCE),
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(runtime.list_operations(100)?.len(), operations_before);
    assert_eq!(runtime.list_events_after(0, 1000)?.len(), events_before);
    drop(held);

    // The locks resource is independent of db.
    let runs_held = ResourceLock::acquire(&paths.lock_dir, STATS_RUNS_RESOURCE)?;
    let ingested = runtime.ingest(&IngestOptions::default(), Some("tester"))?;
    assert_eq!(ingested.outcome.meetings, 1);
    drop(runs_held);

    // Create an orphan running operation owned by a dead PID.
    let orphan = {
        let store = runtime.control_store().operation_store()?;
        let created = store.create(
            "stats.orphan",
            Some(STATS_RUNS_RESOURCE),
            Some("{}"),
            Some("tester"),
        )?;
        store.start(created.id, i64::from(i32::MAX))?
    };
    assert_eq!(orphan.status, OperationStatus::Running);
    let ops_before_reopen = runtime.list_operations(100)?;
    let events_before_reopen = runtime.list_events_after(0, 1000)?;
    drop(runtime);

    let reopened = StatsRuntime::from_settings(settings)?;
    let reconciled = reopened.operation(orphan.id)?.expect("orphan row");
    assert_eq!(reconciled.status, OperationStatus::Interrupted);
    assert_eq!(reconciled.error.as_deref(), Some(INTERRUPTED_ERROR));
    let interrupted_events: Vec<_> = reopened
        .events_for_operation(orphan.id, 20)?
        .into_iter()
        .filter(|event| event.kind == "operation.interrupted")
        .collect();
    assert_eq!(interrupted_events.len(), 1);
    assert_eq!(interrupted_events[0].source, STATS_SOURCE);
    assert!(reopened.reconcile_startup()?.is_empty());

    // Previous operations/events survive, plus the interrupt event.
    assert_eq!(
        reopened.list_operations(100)?.len(),
        ops_before_reopen.len()
    );
    assert_eq!(
        reopened.list_events_after(0, 1000)?.len(),
        events_before_reopen.len() + 1
    );
    let status = reopened.status(Some(ts("2026-06-01T00:00:00Z")));
    assert!(!status.health.ok);
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("unhealthy operations")));
    assert_eq!(status.data.counts.get("meetings"), Some(&1));
    Ok(())
}

#[test]
fn status_manifest_json_shape_and_degraded_database_cases() -> TestResult {
    let dir = tempdir()?;
    let state = dir.path().join("absent-state");
    let settings = settings_for(&state);
    let injected = ts("2026-01-01T12:00:00Z");
    let status = collect_status(&settings, Some(injected));
    assert!(!status.health.ok);
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("stats database missing")));
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("control database missing")));
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("artifacts directory missing")));
    assert!(status
        .health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("runs directory missing")));
    assert_eq!(
        status.data.updated_at.as_deref(),
        Some("2026-01-01T12:00:00.000Z")
    );
    assert_eq!(status.data.counts.get("recipes").copied(), Some(15));
    assert!(status.latest_run.is_none());
    assert!(status.last_fetch.is_none());
    // Status collection is read-only and never creates the missing state dir.
    assert!(!state.exists());
    let json = serde_json::to_value(&status)?;
    for key in [
        "name",
        "role",
        "version",
        "health",
        "data",
        "capabilities",
        "links",
        "latest_run",
        "last_fetch",
    ] {
        assert!(json.get(key).is_some(), "missing JSON key {key}");
    }
    assert_eq!(json["name"], STATS_STATUS_NAME);
    assert_eq!(json["role"], STATS_ROLE);
    assert_eq!(json["health"]["ok"], false);
    assert!(json["health"]["degraded_reasons"].is_array());
    assert_eq!(json["data"]["updated_at"], "2026-01-01T12:00:00.000Z");
    assert_eq!(json["data"]["counts"]["recipes"], 15);
    assert!(json["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "ingest"));
    assert_eq!(json["links"]["status"], "/internal/v1/stats/status");
    assert_eq!(json["links"]["artifacts"], "/internal/v1/stats/artifacts");

    // Runtime-created state, then corrupt canonical DB.
    let runtime = StatsRuntime::from_settings(settings.clone())?;
    let paths = runtime.paths().clone();
    drop(runtime);
    fs::write(&paths.database_path, b"this is not a sqlite database")?;
    let corrupt = collect_status(&settings, Some(injected));
    assert!(!corrupt.health.ok);
    assert!(
        corrupt
            .health
            .degraded_reasons
            .iter()
            .any(|reason| reason.contains("stats database degraded")),
        "{:?}",
        corrupt.health.degraded_reasons
    );
    assert!(!corrupt.data.counts.contains_key("meetings"));
    assert_eq!(corrupt.data.counts.get("runs"), Some(&0));

    // Valid SQLite file missing required tables.
    fs::remove_file(&paths.database_path)?;
    let empty = StatsDb::new(&paths.database_path);
    let conn = glue_core::db::open(empty.path())?;
    drop(conn);
    let incomplete = collect_status(&settings, Some(injected));
    assert!(!incomplete.health.ok);
    assert!(
        incomplete
            .health
            .degraded_reasons
            .iter()
            .any(|reason| reason.contains("missing tables")),
        "{:?}",
        incomplete.health.degraded_reasons
    );

    // Canonical schema restored -> health returns to ok.
    let mut conn = glue_core::db::open(&paths.database_path)?;
    ensure_stats_schema(&mut conn)?;
    drop(conn);
    let ok = collect_status(&settings, Some(injected));
    assert!(ok.health.ok, "{:?}", ok.health.degraded_reasons);
    Ok(())
}

// Verify truncation of bounded failure messages used in events/operations.
#[test]
fn bounded_error_messages_are_truncated_to_the_limit() {
    let long = "x".repeat(glue_stats::MAX_OPERATION_ERROR_CHARS + 100);
    let bounded = bounded_message(&long);
    assert_eq!(
        bounded.chars().count(),
        glue_stats::MAX_OPERATION_ERROR_CHARS
    );
    assert!(bounded.len() < long.len());
    assert_eq!(bounded_message("short"), "short");
}
