//! S5-15 offline tests for the real SA3 MCP tools (`meetings`, `table`,
//! `search`, `fetch`) over `Sa3Runtime`.
//!
//! A fake `RemoteTransport` and synthetic workbook keep every test offline;
//! search/fetch/table read only the selected or cached index and assert the
//! fake transport receives no additional calls.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TransportError,
};
use glue_core::ops::OperationStatus;
use glue_sa3::config::Sa3Settings;
use glue_sa3::mcp::{
    McpServer, Sa3ToolBackend, DEFAULT_MEETINGS_LIMIT, INVALID_PARAMS_CODE, SA3_TOOL_NAMES,
};
use glue_sa3::operations::OP_MEETINGS_REFRESH;
use glue_sa3::paths::Sa3Paths;
use glue_sa3::runtime::Sa3Runtime;
use serde_json::{json, Value};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_125_Dallas";
const MEETING_2: &str = "TSGS3_126_Goa";
const MEETING_3: &str = "TSGS3_124_Berlin";
const INDEX_REMOTE: &str = "TDoc_List_125.xlsx";
const REMOTE_TIME: &str = "2025-01-01T08:00:00Z";

const HEADERS: [&str; 11] = [
    "TDoc",
    "Agenda item",
    "Spec",
    "Title",
    "Source",
    "Type",
    "Agenda item description",
    "Release",
    "Current Version",
    "Related WIs",
    "TDoc Status",
];

fn ts(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    ts("2025-01-03T12:00:00Z")
}

fn docs_path(meeting: &str) -> String {
    format!("{BASE_PATH}/{meeting}/Docs")
}

// ---------------------------------------------------------------------------
// Synthetic XLSX builder
// ---------------------------------------------------------------------------

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="1"><fill><patternFill patternType="none"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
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

fn column_name(index: usize) -> String {
    let mut name = String::new();
    let mut number = index + 1;
    while number > 0 {
        let remainder = (number - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        number = (number - 1) / 26;
    }
    name
}

fn row_xml(row_number: usize, cells: &[&str]) -> String {
    let mut row = format!(r#"<row r="{row_number}">"#);
    for (column, value) in cells.iter().enumerate() {
        let reference = format!("{}{}", column_name(column), row_number);
        row.push_str(&format!(
            r#"<c r="{reference}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(value)
        ));
    }
    row.push_str("</row>");
    row
}

fn zip_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(ZipDateTime::default());
        writer.start_file(name.as_str(), options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn build_xlsx(headers: &[&str], rows: &[Vec<&str>]) -> Vec<u8> {
    let mut sheet_data = row_xml(1, headers);
    for (index, row) in rows.iter().enumerate() {
        sheet_data.push_str(&row_xml(index + 2, row));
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
    <sheet name="TDoc_List" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>
"#;
    let workbook_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>
"#;
    let sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>{sheet_data}</sheetData>
</worksheet>
"#
    );
    zip_entries(&[
        (
            "[Content_Types].xml".to_owned(),
            content_types.as_bytes().to_vec(),
        ),
        ("_rels/.rels".to_owned(), package_rels.as_bytes().to_vec()),
        ("xl/workbook.xml".to_owned(), workbook.as_bytes().to_vec()),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_rels.as_bytes().to_vec(),
        ),
        ("xl/styles.xml".to_owned(), STYLES_XML.as_bytes().to_vec()),
        ("xl/worksheets/sheet1.xml".to_owned(), sheet.into_bytes()),
    ])
}

fn fixture_workbook() -> Vec<u8> {
    let rows = vec![
        vec![
            "S3-250001",
            "6.1",
            "33.328",
            "SCAS Security",
            "BSI",
            "CR",
            "Security | Assurance",
            "Rel-18",
            "1",
            "WI1",
            "available",
        ],
        vec![
            "S3-250002",
            "7.2",
            "33.501",
            "Other security title",
            "Nokia, Ericsson",
            "TDoc",
            "Network Slicing",
            "Rel-19",
            "2",
            "WI2",
            "revised",
        ],
        vec![
            "S3-250003",
            "6.1",
            "33.328",
            "S3-250001 overview",
            "BSI",
            "CR",
            "Security Assurance",
            "Rel-18",
            "1",
            "WI3",
            "available",
        ],
    ];
    build_xlsx(&HEADERS, &rows)
}

// ---------------------------------------------------------------------------
// Fake transport
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ListReply {
    Entries(Vec<RemoteEntry>),
    Error(String),
}

struct FakeTransport {
    listings: Mutex<HashMap<String, ListReply>>,
    metadata: Mutex<HashMap<String, RemoteMetadata>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    list_calls: Mutex<Vec<String>>,
    metadata_calls: Mutex<Vec<String>>,
    download_calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            listings: Mutex::new(HashMap::new()),
            metadata: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            list_calls: Mutex::new(Vec::new()),
            metadata_calls: Mutex::new(Vec::new()),
            download_calls: Mutex::new(Vec::new()),
        })
    }

    fn set_entries(&self, dir: &str, entries: Vec<RemoteEntry>) {
        self.listings
            .lock()
            .unwrap()
            .insert(dir.to_owned(), ListReply::Entries(entries));
    }

    fn set_listing_error(&self, dir: &str, message: &str) {
        self.listings
            .lock()
            .unwrap()
            .insert(dir.to_owned(), ListReply::Error(message.to_owned()));
    }

    fn set_metadata(&self, path: &str, modified: Option<DateTime<Utc>>) {
        self.metadata.lock().unwrap().insert(
            path.to_owned(),
            RemoteMetadata {
                size: None,
                modified,
            },
        );
    }

    fn set_file(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), bytes.into());
    }

    fn list_calls(&self) -> Vec<String> {
        self.list_calls.lock().unwrap().clone()
    }

    fn total_calls(&self) -> usize {
        self.list_calls.lock().unwrap().len()
            + self.metadata_calls.lock().unwrap().len()
            + self.download_calls.lock().unwrap().len()
    }
}

fn permanent(message: &str) -> TransportError {
    TransportError::PermanentStatus {
        protocol: "ftp",
        status: Some(550),
        message: message.to_owned(),
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.list_calls.lock().unwrap().push(remote_dir.to_owned());
        let reply = self.listings.lock().unwrap().get(remote_dir).cloned();
        match reply {
            Some(ListReply::Entries(entries)) => Ok(entries),
            Some(ListReply::Error(message)) => Err(permanent(&message)),
            None => Ok(Vec::new()),
        }
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.metadata_calls
            .lock()
            .unwrap()
            .push(remote_path.to_owned());
        Ok(self
            .metadata
            .lock()
            .unwrap()
            .get(remote_path)
            .cloned()
            .unwrap_or(RemoteMetadata {
                size: None,
                modified: None,
            }))
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.download_calls
            .lock()
            .unwrap()
            .push(remote_path.to_owned());
        let bytes = self
            .files
            .lock()
            .unwrap()
            .get(remote_path)
            .cloned()
            .ok_or_else(|| permanent("fake remote file missing"))?;
        if let Some(max) = options.max_bytes {
            if bytes.len() as u64 > max {
                return Err(TransportError::TooLarge {
                    limit: max,
                    context: format!("fake download of {remote_path}"),
                });
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| TransportError::Io {
                context: "create fake download parent".to_owned(),
                source,
            })?;
        }
        fs::write(dest, &bytes).map_err(|source| TransportError::Io {
            context: "write fake download".to_owned(),
            source,
        })?;
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: sha256_hex_bytes(&bytes),
        })
    }
}

fn entry(name: &str, is_dir: bool) -> RemoteEntry {
    RemoteEntry {
        name: name.to_owned(),
        size: None,
        modified: None,
        is_dir,
    }
}

fn configure_base_listing(fake: &FakeTransport) {
    fake.set_entries(
        BASE_PATH,
        vec![
            entry(MEETING, true),
            entry(MEETING_2, true),
            entry(MEETING_3, true),
        ],
    );
}

fn configure_meeting(fake: &FakeTransport, meeting: &str) {
    let docs = docs_path(meeting);
    fake.set_entries(
        &docs,
        vec![entry("notes.txt", false), entry(INDEX_REMOTE, false)],
    );
    let remote = format!("{docs}/{INDEX_REMOTE}");
    fake.set_metadata(&remote, Some(ts(REMOTE_TIME)));
    fake.set_file(&remote, fixture_workbook());
}

fn settings_in(dir: &Path) -> Sa3Settings {
    let state = dir.join("state");
    Sa3Settings {
        paths: Sa3Paths {
            state_dir: state.clone(),
            workbooks_dir: state.join("workbooks"),
            downloads_dir: state.join("downloads"),
            control_db_path: state.join("operations.db"),
            lock_dir: state.join("locks"),
        },
        ftp_server: "ftp.example.test".to_owned(),
        ftp_port: 21,
        base_path: BASE_PATH.to_owned(),
        sync_path: "/Meetings_3GPP_SYNC/SA3".to_owned(),
        my_company: "BSI".to_owned(),
        timeout_secs: 30,
    }
}

fn runtime_with(dir: &Path, fake: Arc<FakeTransport>) -> Sa3Runtime {
    Sa3Runtime::from_settings_with_transport(settings_in(dir), fake).expect("runtime builds")
}

fn fresh_runtime() -> (tempfile::TempDir, Sa3Runtime, Arc<FakeTransport>) {
    let dir = tempdir().unwrap();
    let fake = FakeTransport::new();
    configure_base_listing(&fake);
    configure_meeting(&fake, MEETING);
    let runtime = runtime_with(dir.path(), Arc::clone(&fake));
    (dir, runtime, fake)
}

fn selected_runtime() -> (tempfile::TempDir, Sa3Runtime, Arc<FakeTransport>) {
    let (dir, runtime, fake) = fresh_runtime();
    runtime
        .select_meeting(MEETING, now())
        .expect("selecting fixture meeting succeeds");
    (dir, runtime, fake)
}

// ---------------------------------------------------------------------------
// MCP helpers
// ---------------------------------------------------------------------------

fn request(id: u64, method: &str, params: Option<Value>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("jsonrpc".to_owned(), json!("2.0"));
    object.insert("id".to_owned(), json!(id));
    object.insert("method".to_owned(), json!(method));
    if let Some(params) = params {
        object.insert("params".to_owned(), params);
    }
    Value::Object(object)
}

fn list_tools(server: &McpServer) -> Vec<Value> {
    let response = server
        .handle_message(&request(1, "tools/list", None))
        .expect("tools/list response");
    assert!(
        response.get("error").is_none(),
        "tools/list failed: {response}"
    );
    response["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone()
}

fn call_tool_result(server: &McpServer, name: &str, arguments: Value) -> Value {
    let response = server
        .handle_message(&request(
            7,
            "tools/call",
            Some(json!({ "name": name, "arguments": arguments })),
        ))
        .expect("tools/call response");
    assert!(
        response.get("error").is_none(),
        "unexpected JSON-RPC error for `{name}` with {arguments}: {response}"
    );
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 7);
    response["result"].clone()
}

fn call_tool_error(server: &McpServer, name: &str, arguments: Value) -> Value {
    let response = server
        .handle_message(&request(
            7,
            "tools/call",
            Some(json!({ "name": name, "arguments": arguments })),
        ))
        .expect("tools/call response");
    assert_eq!(
        response["error"]["code"],
        i64::from(INVALID_PARAMS_CODE),
        "expected -32602 for `{name}` with {arguments}: {response}"
    );
    response
}

fn parse_tool_json(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "unexpected tool error: {result}");
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content.len(), 1, "expected one content block: {result}");
    assert_eq!(content[0]["type"], "text");
    let text = content[0]["text"].as_str().expect("text content");
    assert!(
        !text.contains('\n'),
        "tool text must be compact single-line JSON: {text:?}"
    );
    let value: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("tool text is not JSON: {error}\n{text:?}"));
    assert!(!text.contains('\r'));
    assert_eq!(
        result["structuredContent"], value,
        "structuredContent must mirror the text JSON"
    );
    value
}

fn parse_tool_error(result: &Value) -> Value {
    assert_eq!(result["isError"], true, "expected isError true: {result}");
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content.len(), 1, "expected one content block: {result}");
    assert_eq!(content[0]["type"], "text");
    let text = content[0]["text"].as_str().expect("text content");
    assert!(!text.contains('\n'));
    let value: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("error text is not JSON: {error}\n{text:?}"));
    assert!(!text.contains('\r'));
    assert_eq!(result["structuredContent"], value);
    value
}

fn server_for(runtime: Sa3Runtime) -> McpServer {
    McpServer::new(Sa3ToolBackend::new(runtime))
}

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

#[test]
fn tools_list_exposes_four_real_tools_with_valid_schemas() {
    let (_dir, runtime, _fake) = selected_runtime();
    let server = server_for(runtime);
    let tools = list_tools(&server);
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, SA3_TOOL_NAMES);
    assert_eq!(names, vec!["meetings", "table", "search", "fetch"]);

    for tool in &tools {
        assert!(tool.get("input_schema").is_none());
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "schema for {tool}");
        assert_eq!(
            schema["additionalProperties"],
            json!(false),
            "additionalProperties for {tool}"
        );
        assert!(schema["properties"].is_object(), "properties for {tool}");
        let description = tool["description"].as_str().expect("description");
        assert!(!description.is_empty());
        let lower = description.to_lowercase();
        assert!(
            !lower.contains("dummy"),
            "description for {tool}: {description}"
        );
        assert!(
            !lower.contains("example.org"),
            "description for {tool}: {description}"
        );
        assert!(
            !lower.contains("placeholder"),
            "description for {tool}: {description}"
        );
    }

    let meetings = &tools[0];
    assert_eq!(
        meetings["inputSchema"]["properties"]["limit"]["type"],
        "integer"
    );
    assert_eq!(meetings["inputSchema"]["properties"]["limit"]["minimum"], 0);
    assert_eq!(
        meetings["inputSchema"]["properties"]["limit"]["default"],
        DEFAULT_MEETINGS_LIMIT
    );
    assert_eq!(
        meetings["inputSchema"]["properties"]["refresh"]["type"],
        "boolean"
    );
    assert_eq!(
        meetings["inputSchema"]["properties"]["refresh"]["default"],
        false
    );
    assert!(meetings["inputSchema"].get("required").is_none());
    assert!(meetings["description"]
        .as_str()
        .unwrap()
        .contains("meetings"));

    let table = &tools[1];
    let table_schema = &table["inputSchema"];
    assert_eq!(table_schema["required"], json!(["meeting_number"]));
    let meeting_number = &table_schema["properties"]["meeting_number"];
    assert_eq!(meeting_number["type"], json!(["integer", "string"]));
    assert_eq!(table_schema["properties"]["filter"]["type"], "string");
    assert_eq!(table_schema["properties"]["filter"]["default"], "");
    let table_description = table["description"].as_str().unwrap();
    for needle in [
        "brackets",
        "parentheses",
        "case insensitive",
        "quotes",
        "&",
        "|",
        "~",
        "source=~Femto",
        "title=SCAS & source=Nokia",
    ] {
        assert!(
            table_description.contains(needle),
            "table description missing {needle:?}: {table_description}"
        );
    }

    let search = &tools[2];
    let search_schema = &search["inputSchema"];
    assert_eq!(search_schema["required"], json!(["query"]));
    assert_eq!(search_schema["properties"]["query"]["type"], "string");
    assert_eq!(search_schema["properties"]["meeting"]["type"], "string");
    assert_eq!(search_schema["properties"]["limit"]["type"], "integer");
    assert_eq!(search_schema["properties"]["limit"]["minimum"], 1);
    assert_eq!(search_schema["properties"]["limit"]["maximum"], 100);
    assert_eq!(search_schema["properties"]["limit"]["default"], 20);

    let fetch = &tools[3];
    let fetch_schema = &fetch["inputSchema"];
    assert_eq!(fetch_schema["required"], json!(["id"]));
    assert_eq!(fetch_schema["properties"]["id"]["type"], "string");
    assert_eq!(fetch_schema["properties"]["meeting"]["type"], "string");

    // Unknown tools are invalid params (-32602).
    let unknown = call_tool_error(&server, "no-such-tool", json!({}));
    assert_eq!(unknown["error"]["message"], "Invalid params");
}

// ---------------------------------------------------------------------------
// meetings
// ---------------------------------------------------------------------------

#[test]
fn meetings_lists_limits_refreshes_and_reports_legacy_shapes() {
    let (_dir, runtime, fake) = fresh_runtime();
    let server = server_for(runtime.clone());

    let listed = parse_tool_json(&call_tool_result(&server, "meetings", json!({})));
    assert_eq!(
        listed,
        json!({
            "meetings": [
                "TSGS3_126_Goa",
                "TSGS3_125_Dallas",
                "TSGS3_124_Berlin"
            ]
        })
    );
    assert_eq!(fake.list_calls(), vec![BASE_PATH.to_owned()]);

    // Cached list reuse: no additional transport listing.
    let limited = parse_tool_json(&call_tool_result(
        &server,
        "meetings",
        json!({ "limit": 2 }),
    ));
    assert_eq!(
        limited,
        json!({ "meetings": ["TSGS3_126_Goa", "TSGS3_125_Dallas"] })
    );
    assert_eq!(fake.list_calls().len(), 1);

    let one = parse_tool_json(&call_tool_result(
        &server,
        "meetings",
        json!({ "limit": 1 }),
    ));
    assert_eq!(one, json!({ "meetings": ["TSGS3_126_Goa"] }));

    let all = parse_tool_json(&call_tool_result(
        &server,
        "meetings",
        json!({ "limit": 0 }),
    ));
    assert_eq!(
        all,
        json!({
            "meetings": [
                "TSGS3_126_Goa",
                "TSGS3_125_Dallas",
                "TSGS3_124_Berlin"
            ]
        })
    );
    assert_eq!(fake.list_calls().len(), 1);

    // refresh bypasses the cached list and persists an operation row.
    fake.set_entries(BASE_PATH, vec![entry(MEETING_2, true)]);
    let refreshed = parse_tool_json(&call_tool_result(
        &server,
        "meetings",
        json!({ "refresh": true, "limit": 1 }),
    ));
    assert_eq!(refreshed, json!({ "meetings": ["TSGS3_126_Goa"] }));
    assert_eq!(fake.list_calls().len(), 2);
    let operation = runtime
        .list_operations(5)
        .unwrap()
        .into_iter()
        .next()
        .expect("refresh operation persisted");
    assert_eq!(operation.kind, OP_MEETINGS_REFRESH);
    assert_eq!(operation.status, OperationStatus::Succeeded);

    // A failed refresh falls back to the existing cache (runtime semantics).
    fake.set_listing_error(BASE_PATH, "archive offline");
    let fallback = parse_tool_json(&call_tool_result(
        &server,
        "meetings",
        json!({ "refresh": true }),
    ));
    assert_eq!(fallback, json!({ "meetings": ["TSGS3_126_Goa"] }));

    // Fresh runtime without cache: transport failure returns the legacy shape.
    let dir = tempdir().unwrap();
    let failing_fake = FakeTransport::new();
    failing_fake.set_listing_error(BASE_PATH, "listing down");
    let failing_runtime = runtime_with(dir.path(), Arc::clone(&failing_fake));
    let failing_server = server_for(failing_runtime);
    let failed = parse_tool_error(&call_tool_result(&failing_server, "meetings", json!({})));
    assert_eq!(failed["meetings"], json!([]));
    let error = failed["error"].as_str().expect("error string");
    assert!(error.contains("failed to list SA3 meetings"), "{error}");
    assert!(error.contains("listing down"), "{error}");

    // Argument validation maps to JSON-RPC -32602.
    for arguments in [
        json!({ "limit": -1 }),
        json!({ "limit": 1.5 }),
        json!({ "limit": "5" }),
        json!({ "refresh": "yes" }),
        json!({ "unknown": true }),
    ] {
        call_tool_error(&server, "meetings", arguments);
    }
}

// ---------------------------------------------------------------------------
// table
// ---------------------------------------------------------------------------

fn table_markdown_lines(markdown: &str) -> Vec<String> {
    let lines: Vec<String> = markdown.lines().map(str::to_owned).collect();
    let generated = lines
        .iter()
        .find(|line| line.starts_with("Generated on: "))
        .unwrap_or_else(|| panic!("missing Generated on line: {markdown}"));
    let timestamp = generated.trim_start_matches("Generated on: ");
    assert_eq!(
        timestamp.len(),
        "2026-12-22 23:45:09".len(),
        "unexpected timestamp: {timestamp:?}"
    );
    assert_eq!(timestamp.as_bytes()[4], b'-');
    assert_eq!(timestamp.as_bytes()[7], b'-');
    assert_eq!(timestamp.as_bytes()[10], b' ');
    assert_eq!(timestamp.as_bytes()[13], b':');
    assert_eq!(timestamp.as_bytes()[16], b':');
    lines
        .into_iter()
        .filter(|line| !line.starts_with("Generated on: "))
        .collect()
}

#[test]
fn table_generates_filtered_markdown_and_handles_errors_offline() {
    let (_dir, runtime, fake) = selected_runtime();
    let server = server_for(runtime.clone());

    // Populate the in-memory archive cache so the bare meeting number resolves.
    let listed = parse_tool_json(&call_tool_result(&server, "meetings", json!({})));
    assert!(listed["meetings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| name == MEETING));
    let calls_before = fake.total_calls();

    let result = call_tool_result(
        &server,
        "table",
        json!({ "meeting_number": 125, "filter": "source=BSI" }),
    );
    let parsed = parse_tool_json(&result);
    let markdown = parsed["table"].as_str().expect("table markdown");
    assert_eq!(
        table_markdown_lines(markdown),
        vec![
            "# Filtered Contributions - TSGS3_125_Dallas",
            "",
            "Data source: 3GPP FTP Server (ftp.example.test)",
            "Filter: source=BSI",
            "",
            "Total contributions: 2",
            "",
            "| TDoc | Agenda item | Spec | Title | Source | Type | Agenda item description | Release | Current Version | Related WIs | TDoc Status | Comment | Status |",
            "|------|------|------|------|------|------|------|------|------|------|------|------|------|",
            "| [S3-250001](https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip) | 6.1 | 33.328 | SCAS Security | BSI | CR | Security \\| Assurance | Rel-18 | 1 | WI1 | available |  |  |",
            "| [S3-250003](https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250003.zip) | 6.1 | 33.328 | S3-250001 overview | BSI | CR | Security Assurance | Rel-18 | 1 | WI3 | available |  |  |",
        ]
    );
    assert!(!markdown.contains("example.org"));
    assert!(!markdown.to_lowercase().contains("dummy"));
    assert_eq!(
        fake.total_calls(),
        calls_before,
        "table must not use network"
    );

    // Explicit cached meeting works without selection and without network.
    runtime.clear_selected();
    let cached = parse_tool_json(&call_tool_result(
        &server,
        "table",
        json!({ "meeting_number": MEETING, "filter": "source=BSI" }),
    ));
    assert_eq!(cached["table"], json!(markdown));
    assert_eq!(fake.total_calls(), calls_before);

    // Omitted/empty filter matches all rows and renders Filter: None.
    for arguments in [
        json!({ "meeting_number": MEETING }),
        json!({ "meeting_number": MEETING, "filter": "" }),
    ] {
        let unfiltered = parse_tool_json(&call_tool_result(&server, "table", arguments));
        let text = unfiltered["table"].as_str().expect("table markdown");
        assert!(text.contains("# Filtered Contributions - TSGS3_125_Dallas"));
        assert!(text.contains("Filter: None"));
        assert!(text.contains("Total contributions: 3"));
        assert!(text.contains(
            "[S3-250002](https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250002.zip)"
        ));
    }
    assert_eq!(fake.total_calls(), calls_before);

    // Filter with no matching rows uses the legacy error envelope.
    let no_match = parse_tool_error(&call_tool_result(
        &server,
        "table",
        json!({ "meeting_number": MEETING, "filter": "title=no-such-title" }),
    ));
    assert_eq!(
        no_match,
        json!({ "table": "Error: No documents found matching criteria" })
    );

    // Missing cached index is a legacy table error, not a panic.
    let missing = parse_tool_error(&call_tool_result(
        &server,
        "table",
        json!({ "meeting_number": "TSGS3_999_Missing" }),
    ));
    let message = missing["table"].as_str().expect("table error");
    assert!(message.starts_with("Error: "), "{message}");
    assert!(message.contains("unavailable"), "{message}");
    assert_eq!(fake.total_calls(), calls_before);

    // Argument validation maps to JSON-RPC -32602.
    for arguments in [
        json!({}),
        json!({ "meeting_number": true }),
        json!({ "meeting_number": 1.5 }),
        json!({ "meeting_number": -1 }),
        json!({ "meeting_number": MEETING, "filter": 5 }),
        json!({ "meeting_number": MEETING, "extra": "x" }),
    ] {
        call_tool_error(&server, "table", arguments);
    }
    assert_eq!(fake.total_calls(), calls_before);
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

#[test]
fn search_returns_real_ranked_results_and_handles_errors_offline() {
    let (_dir, runtime, fake) = selected_runtime();
    let server = server_for(runtime.clone());
    let calls_before = fake.total_calls();

    let response = call_tool_result(&server, "search", json!({ "query": "security" }));
    let parsed = parse_tool_json(&response);
    let results = parsed["results"].as_array().expect("results array");
    assert_eq!(results.len(), 3);
    let ids: Vec<&str> = results
        .iter()
        .map(|result| result["id"].as_str().expect("result id"))
        .collect();
    assert_eq!(ids, vec!["S3-250001", "S3-250002", "S3-250003"]);

    let first = &results[0];
    assert_eq!(first["title"], "SCAS Security");
    assert_eq!(
        first["url"],
        "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
    let text = first["text"].as_str().expect("result text");
    assert!(text.contains("Meeting: TSGS3_125_Dallas"), "{text}");
    assert!(text.contains("TDoc: S3-250001"), "{text}");
    assert!(
        text.contains("Agenda item description: Security | Assurance"),
        "{text}"
    );
    for key in [
        "id",
        "title",
        "text",
        "url",
        "meeting",
        "tdoc",
        "source",
        "spec",
        "agenda_item",
        "type",
        "release",
        "current_version",
        "related_wis",
        "tdoc_status",
    ] {
        assert!(
            first.get(key).is_some(),
            "missing result key {key}: {first}"
        );
    }
    assert_eq!(first["meeting"], MEETING);
    assert_eq!(first["tdoc"], "S3-250001");
    assert_eq!(first["source"], "BSI");
    assert_eq!(first["spec"], "33.328");
    assert_eq!(first["agenda_item"], "6.1");
    assert_eq!(first["type"], "CR");
    assert_eq!(first["release"], "Rel-18");
    assert_eq!(first["current_version"], "1");
    assert_eq!(first["related_wis"], "WI1");
    assert_eq!(first["tdoc_status"], "available");
    let serialized = response.to_string();
    assert!(!serialized.contains("example.org"));
    assert!(!serialized.to_lowercase().contains("dummy"));
    assert_eq!(
        fake.total_calls(),
        calls_before,
        "search must not use network"
    );

    // Search across workbook fields, case-insensitively.
    for (query, expected) in [
        ("Network Slicing", vec!["S3-250002"]),
        ("Nokia", vec!["S3-250002"]),
        ("33.328", vec!["S3-250001", "S3-250003"]),
        ("Rel-19", vec!["S3-250002"]),
        ("s3-250001", vec!["S3-250001", "S3-250003"]),
        ("S3-250003", vec!["S3-250003"]),
    ] {
        let parsed = parse_tool_json(&call_tool_result(
            &server,
            "search",
            json!({ "query": query }),
        ));
        let ids: Vec<&str> = parsed["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|result| result["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, expected, "query {query:?}");
    }

    // Limit controls truncation.
    let limited = parse_tool_json(&call_tool_result(
        &server,
        "search",
        json!({ "query": "security", "limit": 1 }),
    ));
    assert_eq!(limited["results"].as_array().unwrap().len(), 1);
    assert_eq!(limited["results"][0]["id"], "S3-250001");
    let max = parse_tool_json(&call_tool_result(
        &server,
        "search",
        json!({ "query": "security", "limit": 100 }),
    ));
    assert_eq!(max["results"].as_array().unwrap().len(), 3);

    // Empty/whitespace queries and unmatched queries return an empty list.
    for query in ["", "   ", "no-such-term"] {
        let empty = parse_tool_json(&call_tool_result(
            &server,
            "search",
            json!({ "query": query }),
        ));
        assert_eq!(empty, json!({ "results": [] }), "query {query:?}");
    }

    // Explicit cached meeting works without selection and without network.
    runtime.clear_selected();
    let cached = parse_tool_json(&call_tool_result(
        &server,
        "search",
        json!({ "query": "security", "meeting": MEETING }),
    ));
    assert_eq!(cached["results"].as_array().unwrap().len(), 3);
    assert_eq!(fake.total_calls(), calls_before);

    // No selected meeting and no explicit meeting is a tool error.
    let no_selection = parse_tool_error(&call_tool_result(
        &server,
        "search",
        json!({ "query": "security" }),
    ));
    assert_eq!(no_selection["results"], json!([]));
    let error = no_selection["error"].as_str().expect("error");
    assert!(error.contains("no meeting is selected"), "{error}");
    assert_eq!(fake.total_calls(), calls_before);

    // Argument validation maps to JSON-RPC -32602.
    for arguments in [
        json!({}),
        json!({ "query": 5 }),
        json!({ "query": "x", "meeting": 125 }),
        json!({ "query": "x", "limit": 0 }),
        json!({ "query": "x", "limit": 101 }),
        json!({ "query": "x", "limit": 1.5 }),
        json!({ "query": "x", "limit": "5" }),
        json!({ "query": "x", "extra": true }),
    ] {
        call_tool_error(&server, "search", arguments);
    }
    assert_eq!(fake.total_calls(), calls_before);
}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

#[test]
fn fetch_returns_metadata_artifact_and_errors_offline() {
    let (_dir, runtime, fake) = selected_runtime();
    let server = server_for(runtime.clone());
    let calls_before = fake.total_calls();

    let parsed = parse_tool_json(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "  s3-250001  " }),
    ));
    assert_eq!(parsed["id"], "S3-250001");
    assert_eq!(parsed["title"], "SCAS Security");
    assert_eq!(
        parsed["url"],
        "https://ftp.example.test/tsg_sa/WG3_Security/TSGS3_125_Dallas/Docs/S3-250001.zip"
    );
    let text = parsed["text"].as_str().expect("fetch text");
    assert!(text.contains("Meeting: TSGS3_125_Dallas"), "{text}");
    assert!(text.contains("TDoc: S3-250001"), "{text}");
    assert!(
        text.contains("Agenda item description: Security | Assurance"),
        "{text}"
    );
    assert_eq!(parsed["meeting"], MEETING);
    assert_eq!(parsed["tdoc"], "S3-250001");
    assert_eq!(parsed["source"], "BSI");
    assert_eq!(parsed["spec"], "33.328");
    assert_eq!(parsed["agenda_item"], "6.1");
    assert_eq!(parsed["type"], "CR");
    assert_eq!(parsed["agenda_description"], "Security | Assurance");
    assert_eq!(parsed["release"], "Rel-18");
    assert_eq!(parsed["current_version"], "1");
    assert_eq!(parsed["related_wis"], "WI1");
    assert_eq!(parsed["tdoc_status"], "available");
    assert_eq!(parsed["artifact_available"], false);
    assert!(parsed["artifact_filename"].is_null());
    assert!(parsed["artifact_path"].is_null());
    let serialized = parsed.to_string();
    assert!(!serialized.contains("example.org"));
    assert!(!serialized.to_lowercase().contains("dummy"));
    assert_eq!(
        fake.total_calls(),
        calls_before,
        "fetch must not use network"
    );

    // Local artifacts are reported using legacy extension precedence.
    let pdf = runtime.downloads_dir().join("S3-250001.pdf");
    fs::write(&pdf, b"%PDF-test").unwrap();
    let with_pdf = parse_tool_json(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "S3-250001" }),
    ));
    assert_eq!(with_pdf["artifact_available"], true);
    assert_eq!(with_pdf["artifact_filename"], "S3-250001.pdf");
    assert_eq!(with_pdf["artifact_path"], pdf.display().to_string());

    let doc = runtime.downloads_dir().join("S3-250001.doc");
    fs::write(&doc, b"doc-test").unwrap();
    let with_doc = parse_tool_json(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "S3-250001" }),
    ));
    assert_eq!(with_doc["artifact_filename"], "S3-250001.doc");
    assert_eq!(with_doc["artifact_path"], doc.display().to_string());
    assert_eq!(fake.total_calls(), calls_before);

    // Explicit cached meeting works without selection and without network.
    runtime.clear_selected();
    let cached = parse_tool_json(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "S3-250002", "meeting": MEETING }),
    ));
    assert_eq!(cached["id"], "S3-250002");
    assert_eq!(cached["title"], "Other security title");
    assert_eq!(cached["artifact_available"], false);
    assert_eq!(fake.total_calls(), calls_before);

    // Not found and invalid ids are tool errors with clear JSON text.
    let missing = parse_tool_error(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "S3-999999", "meeting": MEETING }),
    ));
    let message = missing["error"].as_str().expect("error");
    assert!(message.contains("S3-999999"), "{message}");
    assert!(message.contains("was not found"), "{message}");

    let empty = parse_tool_error(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "   ", "meeting": MEETING }),
    ));
    assert!(empty["error"]
        .as_str()
        .unwrap()
        .contains("must not be empty"));

    let no_selection = parse_tool_error(&call_tool_result(
        &server,
        "fetch",
        json!({ "id": "S3-250001" }),
    ));
    assert!(no_selection["error"]
        .as_str()
        .unwrap()
        .contains("no meeting is selected"));

    // Argument validation maps to JSON-RPC -32602.
    for arguments in [
        json!({}),
        json!({ "id": 7 }),
        json!({ "id": "S3-250001", "meeting": 125 }),
        json!({ "id": "S3-250001", "extra": "x" }),
    ] {
        call_tool_error(&server, "fetch", arguments);
    }
    assert_eq!(fake.total_calls(), calls_before);
}
