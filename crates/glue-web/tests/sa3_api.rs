//! Offline integration tests for the typed SA3 `/api/v1` API, the
//! `/internal/v1/sa3/...` internal API and the deterministic OpenAPI 3.0.3
//! document (`S5-11`).
//!
//! Tests use a temporary role `sa3` config with auth, an injected runtime with
//! a fake `RemoteTransport` and synthetic `.xlsx` fixtures. No network or real
//! SA3 state is touched.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TransportError,
};
use glue_core::config::{Config, Role};
use glue_core::lock::ResourceLock;
use glue_sa3::filter::TITLE_FILTER_HINT;
use glue_sa3::{Sa3Runtime, SA3_DOWNLOADS_RESOURCE, SA3_VERSION, SA3_WORKBOOKS_RESOURCE};
use glue_web::{build_role_app_with_sa3, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_125_Dallas";
const MEETING_2: &str = "TSGS3_126_Goa";
const MEETING_3: &str = "TSGS3_127_Malta";
const INDEX_REMOTE: &str = "TDoc_List_125.xlsx";
const INDEX_REMOTE_2: &str = "TDoc_List_126.xlsx";
const REMOTE_TIME: &str = "2025-01-01T08:00:00Z";
const OPERATOR_TOKEN: &str = "glue-sa3-api-test-operator-token";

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
        writer.start_file(name.as_str(), options).expect("zip file");
        writer.write_all(data).expect("zip write");
    }
    writer.finish().expect("zip finish").into_inner()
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
            "Security & Assurance <v2>",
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
            "Security & Assurance <v2>",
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

struct FakeTransport {
    listings: Mutex<HashMap<String, Vec<RemoteEntry>>>,
    metadata: Mutex<HashMap<String, RemoteMetadata>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            listings: Mutex::new(HashMap::new()),
            metadata: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn set_entries(&self, dir: &str, entries: Vec<RemoteEntry>) {
        self.listings
            .lock()
            .expect("listings lock")
            .insert(dir.to_owned(), entries);
    }

    fn set_metadata(&self, path: &str, modified: Option<DateTime<Utc>>) {
        self.metadata.lock().expect("metadata lock").insert(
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
            .expect("files lock")
            .insert(path.to_owned(), bytes.into());
    }

    fn total_calls(&self) -> usize {
        self.calls.lock().expect("calls lock").len()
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
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("list:{remote_dir}"));
        let reply = self
            .listings
            .lock()
            .expect("listings lock")
            .get(remote_dir)
            .cloned();
        Ok(reply.unwrap_or_default())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("meta:{remote_path}"));
        Ok(self
            .metadata
            .lock()
            .expect("metadata lock")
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
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("download:{remote_path}"));
        let bytes = self
            .files
            .lock()
            .expect("files lock")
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

fn configure_meeting(fake: &FakeTransport, meeting: &str, index_filename: &str, workbook: Vec<u8>) {
    let docs = format!("{BASE_PATH}/{meeting}/Docs");
    fake.set_entries(
        &docs,
        vec![
            entry("notes.txt", false),
            entry(index_filename, false),
            entry("S3-250001.pdf", false),
            entry("S3-250002.docx", false),
        ],
    );
    let remote = format!("{docs}/{index_filename}");
    fake.set_metadata(&remote, Some(ts(REMOTE_TIME)));
    fake.set_file(&remote, workbook);
    fake.set_file(&format!("{docs}/S3-250001.pdf"), b"pdf-one".to_vec());
    fake.set_file(&format!("{docs}/S3-250002.docx"), b"docx-two".to_vec());
}

fn configure_all(fake: &FakeTransport) {
    fake.set_entries(
        BASE_PATH,
        vec![
            entry(MEETING, true),
            entry(MEETING_2, true),
            entry(MEETING_3, true),
        ],
    );
    configure_meeting(fake, MEETING, INDEX_REMOTE, fixture_workbook());
    configure_meeting(fake, MEETING_2, INDEX_REMOTE_2, fixture_workbook());
}

// ---------------------------------------------------------------------------
// Fixture and HTTP helpers
// ---------------------------------------------------------------------------

fn sa3_config(root: &Path) -> Config {
    let state_dir = root.join("state");
    let secret = root.join("operator.token");
    fs::create_dir_all(root).expect("role root");
    fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    let toml = format!(
        r#"role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[sa3]
my_company = "BSI"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
cookie_name = "glue_session"
"#,
        state_dir.display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        secret.display()
    );
    Config::from_toml_str(&toml).expect("valid SA3 config")
}

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    fake: Arc<FakeTransport>,
    state_dir: PathBuf,
}

impl Fixture {
    fn public(&self) -> Router {
        self.app.public.clone().expect("SA3 public router")
    }

    fn internal(&self) -> Router {
        self.app.internal.clone()
    }

    fn runtime(&self) -> Arc<Sa3Runtime> {
        self.app
            .state
            .sa3_runtime()
            .expect("SA3 runtime wired")
            .clone()
    }
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = sa3_config(dir.path());
    let state_dir = config.state_dir.clone();
    let fake = FakeTransport::new();
    configure_all(&fake);
    let runtime =
        Sa3Runtime::from_config_with_transport(&config, fake.clone()).expect("SA3 runtime");
    let app = build_role_app_with_sa3(config, Some(runtime)).expect("build SA3 app");
    assert_eq!(app.state.role(), Role::Sa3);
    Fixture {
        _dir: dir,
        app,
        fake,
        state_dir,
    }
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("GET request")
}

fn post_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST JSON request")
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json body")
}

fn assert_json_headers(headers: &HeaderMap, label: &str) {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .unwrap_or_else(|| panic!("{label}: missing content type"))
        .to_str()
        .unwrap();
    assert!(
        content_type.starts_with("application/json"),
        "{label}: content type {content_type}"
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff"),
        "{label}: nosniff"
    );
}

fn assert_typed_error(
    status: StatusCode,
    expected: StatusCode,
    body: &[u8],
    code: &str,
    label: &str,
) -> Value {
    assert_eq!(
        status,
        expected,
        "{label}: body {}",
        String::from_utf8_lossy(body)
    );
    let value = json_body(body);
    assert_eq!(value["error"], code, "{label}");
    let message = value["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{label}: missing message in {value}"));
    assert!(!message.is_empty(), "{label}: empty message");
    assert!(
        message.chars().count() <= 2048,
        "{label}: unbounded message"
    );
    assert!(
        value.get("traceback").is_none(),
        "{label}: traceback leaked"
    );
    value
}

#[derive(Default)]
struct CookieJar {
    values: HashMap<String, String>,
}

impl CookieJar {
    fn absorb(&mut self, headers: &HeaderMap) {
        for value in headers.get_all(header::SET_COOKIE) {
            let text = value.to_str().expect("ascii set-cookie");
            let pair = text.split(';').next().expect("cookie pair").trim();
            let (name, value) = pair.split_once('=').expect("cookie name=value");
            let cleared = text
                .to_ascii_lowercase()
                .split(';')
                .any(|part| part.trim() == "max-age=0");
            if value.is_empty() || cleared {
                self.values.remove(name);
            } else {
                self.values.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    fn header_value(&self) -> Option<String> {
        if self.values.is_empty() {
            return None;
        }
        Some(
            self.values
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn with_jar(
    builder: axum::http::request::Builder,
    jar: &CookieJar,
) -> axum::http::request::Builder {
    if let Some(cookie) = jar.header_value() {
        builder.header(header::COOKIE, cookie)
    } else {
        builder
    }
}

fn post_form_with_jar(path: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    with_jar(
        Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
        jar,
    )
    .body(Body::from(body.to_owned()))
    .expect("POST form request")
}

fn get_with_jar(path: &str, jar: &CookieJar) -> Request<Body> {
    with_jar(Request::builder().method("GET").uri(path), jar)
        .body(Body::empty())
        .expect("GET request")
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf hidden field") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn encode_form_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode_form_value(key), encode_form_value(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn url_encode(value: &str) -> String {
    encode_form_value(value)
}

struct Auth {
    jar: CookieJar,
    csrf: String,
}

async fn login(router: &Router) -> Auth {
    let mut jar = CookieJar::default();
    let (status, headers, body) = send(router, get("/login")).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let html = String::from_utf8(body).expect("login html");
    let login_csrf = extract_csrf(&html);
    let request = post_form_with_jar(
        "/login",
        &form_body(&[
            ("token", OPERATOR_TOKEN),
            ("_csrf", &login_csrf),
            ("next", "/"),
        ]),
        &jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, _, body) = send(router, get_with_jar("/login", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("authenticated login html");
    Auth {
        csrf: extract_csrf(&html),
        jar,
    }
}

fn authed_builder(method: &str, path: &str, auth: &Auth) -> axum::http::request::Builder {
    with_jar(Request::builder().method(method).uri(path), &auth.jar)
}

fn get_authed(path: &str, auth: &Auth) -> Request<Body> {
    authed_builder("GET", path, auth)
        .header("x-csrf-token", &auth.csrf)
        .body(Body::empty())
        .expect("GET authed")
}

fn post_json_authed(path: &str, body: &str, auth: &Auth) -> Request<Body> {
    authed_builder("POST", path, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-csrf-token", &auth.csrf)
        .body(Body::from(body.to_owned()))
        .expect("POST JSON authed")
}

fn post_json_cookie_no_csrf(path: &str, body: &str, auth: &Auth) -> Request<Body> {
    authed_builder("POST", path, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST JSON cookie only")
}

fn delete_authed(path: &str, auth: &Auth) -> Request<Body> {
    authed_builder("DELETE", path, auth)
        .header("x-csrf-token", &auth.csrf)
        .body(Body::empty())
        .expect("DELETE authed")
}

fn post_upload_authed(
    path: &str,
    bytes: Vec<u8>,
    auth: &Auth,
    header_filename: Option<&str>,
) -> Request<Body> {
    let mut builder = authed_builder("POST", path, auth)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("x-csrf-token", &auth.csrf);
    if let Some(filename) = header_filename {
        builder = builder.header("x-filename", filename);
    }
    builder.body(Body::from(bytes)).expect("upload request")
}

async fn load_index(router: &Router, auth: &Auth, meeting: &str) -> Value {
    let (status, headers, body) = send(
        router,
        post_json_authed(&format!("/api/v1/meetings/{meeting}/index"), "", auth),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "load index {meeting}: {}",
        String::from_utf8_lossy(&body)
    );
    assert_json_headers(&headers, "load index");
    json_body(&body)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_health_openapi_and_legacy_shapes() {
    let fx = fixture();
    let public = fx.public();
    let calls_before = fx.fake.total_calls();

    // Typed status is degraded-safe and read-only.
    let (status, headers, body) = send(&public, get("/api/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "/api/v1/status");
    let typed = json_body(&body);
    assert_eq!(typed["role"], "sa3");
    assert_eq!(typed["name"], "SA3 Document Manager");
    assert_eq!(typed["version"], SA3_VERSION);
    assert_eq!(typed["health"]["ok"], true);
    assert_eq!(typed["health"]["degraded_reasons"], json!([]));
    assert_eq!(
        typed["capabilities"],
        json!([
            "meetings",
            "index",
            "filter",
            "table",
            "downloads",
            "search",
            "fetch"
        ])
    );
    assert_eq!(typed["selected_meeting"], Value::Null);
    assert_eq!(typed["links"]["api_v1"], "/api/v1");
    assert_eq!(typed["links"]["internal"], "/internal/v1");
    assert_eq!(typed["data"]["counts"]["indexes"], 0);
    assert_eq!(typed["data"]["counts"]["operations"], 0);
    assert_eq!(fx.fake.total_calls(), calls_before);

    // Compact health summary.
    let (status, headers, body) = send(&public, get("/api/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "/api/v1/health");
    let health = json_body(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "sa3");
    assert_eq!(health["version"], SA3_VERSION);
    assert_eq!(health["ok"], true);
    assert!(health["detail"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));
    assert_eq!(fx.fake.total_calls(), calls_before);

    // Legacy six-key `/api/status` and `/health` stay unchanged.
    let (status, _, body) = send(&public, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let legacy = json_body(&body);
    let mut keys: Vec<&str> = legacy
        .as_object()
        .expect("legacy status object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["capabilities", "data", "health", "links", "name", "version"]
    );
    assert_eq!(legacy["data"]["counts"], json!({"indexes": 0}));
    let (status, _, body) = send(&public, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({
            "status": "healthy",
            "service": "SA3 Document Manager API",
            "version": SA3_VERSION,
        })
    );

    // Deterministic OpenAPI 3.0.3 document.
    let (status, headers, first) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "/api/v1/openapi.json");
    let document = json_body(&first);
    assert_eq!(document["openapi"], "3.0.3");
    assert_eq!(document["info"]["title"], "Glue SA3 API");
    assert_eq!(document["info"]["version"], env!("CARGO_PKG_VERSION"));

    let expected_paths = [
        ("/api/v1/status", vec!["get"]),
        ("/api/v1/health", vec!["get"]),
        ("/api/v1/meetings", vec!["get"]),
        ("/api/v1/meetings/refresh", vec!["post"]),
        ("/api/v1/indexes", vec!["get"]),
        (
            "/api/v1/meetings/{meeting}/index",
            vec!["get", "post", "delete"],
        ),
        ("/api/v1/meetings/{meeting}/index/upload", vec!["post"]),
        ("/api/v1/filter_options", vec!["get"]),
        ("/api/v1/meetings/{meeting}/filter_options", vec!["get"]),
        ("/api/v1/meetings/{meeting}/filter", vec!["post"]),
        ("/api/v1/meetings/{meeting}/tdocs", vec!["get"]),
        ("/api/v1/meetings/{meeting}/table", vec!["post"]),
        ("/api/v1/search", vec!["get"]),
        ("/api/v1/tdocs/{id}", vec!["get"]),
        ("/api/v1/meetings/{meeting}/downloads", vec!["post"]),
        ("/api/v1/operations", vec!["get"]),
        ("/api/v1/operations/{id}", vec!["get"]),
        ("/api/v1/events", vec!["get"]),
        ("/api/v1/openapi.json", vec!["get"]),
    ];
    let paths = document["paths"].as_object().expect("paths object");
    assert_eq!(paths.len(), expected_paths.len());
    for (path, expected_methods) in &expected_paths {
        let item = paths
            .get(*path)
            .unwrap_or_else(|| panic!("missing OpenAPI path {path}"));
        let methods = item
            .as_object()
            .expect("path item")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut methods = methods;
        methods.sort();
        let mut expected_methods = expected_methods.clone();
        expected_methods.sort();
        assert_eq!(methods, expected_methods, "methods for {path}");
        for method in &expected_methods {
            let operation = &item[*method];
            assert!(
                operation["operationId"].as_str().is_some(),
                "{method} {path}: missing operationId"
            );
            assert!(
                operation["responses"]["200"].is_object(),
                "{method} {path}: missing 200 response"
            );
            if *method != "get"
                && *path != "/api/v1/meetings/{meeting}/filter"
                && *path != "/api/v1/meetings/{meeting}/table"
            {
                assert!(
                    operation.get("security").is_some(),
                    "{method} {path}: mutation lacks security"
                );
            }
        }
    }
    // Read-only filter/table/search/fetch routes stay open; mutations document security.
    assert!(paths["/api/v1/meetings/{meeting}/filter"]["post"]
        .get("security")
        .is_none());
    assert!(paths["/api/v1/meetings/{meeting}/table"]["post"]
        .get("security")
        .is_none());
    assert!(paths["/api/v1/meetings/{meeting}/downloads"]["post"]
        .get("security")
        .is_some());

    let schemas = document["components"]["schemas"]
        .as_object()
        .expect("schemas object");
    for name in [
        "ErrorResponse",
        "Sa3Health",
        "Sa3TypedStatus",
        "Sa3Meeting",
        "Sa3Tdoc",
        "FilterOptions",
        "IndexManifest",
        "IndexSummary",
        "CachedIndexResponse",
        "IndexOperationResponse",
        "MeetingsResponse",
        "RefreshRequest",
        "RefreshOperationResponse",
        "FilterRequest",
        "FilterRowsResponse",
        "TableSelection",
        "TableRequest",
        "TableResponse",
        "SearchResult",
        "SearchResponse",
        "FetchOutcome",
        "DownloadRequest",
        "DownloadPlanResponse",
        "DownloadExecutionResponse",
        "DownloadResponse",
        "Operation",
        "OperationsResponse",
        "Event",
        "EventsResponse",
    ] {
        assert!(schemas.contains_key(name), "missing schema {name}");
    }
    assert_eq!(
        schemas["ErrorResponse"]["required"],
        json!(["error", "message"])
    );

    let mcp_tools = document["x-mcp-tools"].as_object().expect("x-mcp-tools");
    for tool in ["meetings", "table", "search", "fetch"] {
        assert!(
            mcp_tools.contains_key(tool),
            "missing MCP tool schema {tool}"
        );
        assert!(mcp_tools[tool]["inputSchema"].is_object());
        assert!(mcp_tools[tool]["resultSchema"]["$ref"]
            .as_str()
            .is_some_and(|value| value.starts_with("#/components/schemas/")));
    }
    assert_eq!(
        document["x-internal-api"]["documentedInPublicOpenApi"],
        false
    );

    let (status, _, second) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first, second, "OpenAPI bytes must be deterministic");
    let (_, _, third) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(first, third);
}

#[tokio::test]
async fn public_and_internal_routers_are_separated() {
    let fx = fixture();
    let public = fx.public();
    let internal = fx.internal();

    // Public router never mounts internal SA3 routes.
    let public_internal_paths = [
        "/internal/v1/sa3/status",
        "/internal/v1/sa3/health",
        "/internal/v1/sa3/meetings",
        "/internal/v1/sa3/meetings/TSGS3_125_Dallas/index",
        "/internal/v1/sa3/filter_options",
        "/internal/v1/sa3/table",
        "/internal/v1/sa3/search",
        "/internal/v1/sa3/tdocs/S3-250001",
        "/internal/v1/sa3/downloads",
        "/internal/v1/sa3/operations",
        "/internal/v1/sa3/operations/1",
        "/internal/v1/sa3/events",
    ];
    for path in public_internal_paths {
        let (status, _, _) = send(&public, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak GET {path}");
    }
    for path in ["/internal/v1/sa3/table", "/internal/v1/sa3/downloads"] {
        let (status, _, _) = send(&public, post_json(path, "{}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak POST {path}");
    }

    // Internal router does not expose legacy public pages/routes or /api/v1.
    for path in [
        "/",
        "/health",
        "/healthz",
        "/api/status",
        "/meetings",
        "/filter_options",
        "/table",
        "/webui",
        "/login",
        "/api/v1/status",
        "/api/v1/meetings",
        "/api/v1/openapi.json",
        "/static/app.css",
    ] {
        let (status, _, _) = send(&internal, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "internal leak GET {path}");
    }
    let (status, _, _) = send(&internal, post_json("/table", "{}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "internal leak POST /table");

    // Internal endpoints work without auth/CSRF.
    let (status, headers, body) = send(&internal, get("/internal/v1/sa3/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "internal status");
    assert_eq!(json_body(&body)["role"], "sa3");
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["role"], "sa3");
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/meetings")).await;
    assert_eq!(status, StatusCode::OK);
    let meetings = json_body(&body);
    assert_eq!(meetings["count"], 3);
    assert_eq!(meetings["cached"], false);
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/meetings")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["cached"], true);

    // Legacy public routes still behave as before.
    let (status, _, body) = send(&public, get("/meetings?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({"success": true, "meetings": [MEETING_3], "count": 1})
    );
    let (status, _, body) = send(&public, get("/filter_options")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["success"], false);

    let (status, _, body) = send(
        &public,
        post_json(
            "/table",
            r#"{"meeting_number":"125","filter":"source=BSI"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let markdown = String::from_utf8(body).expect("legacy markdown");
    assert!(markdown.starts_with("# Filtered Contributions - TSGS3_125_Dallas\n\n"));
    assert!(markdown.contains("Total contributions: 2\n"));
}

#[tokio::test]
async fn meetings_refresh_auth_csrf_and_locked_errors() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;

    // Validation errors use typed shape.
    for query in ["?limit=abc", "?limit=-1", "?refresh=maybe"] {
        let (status, _, body) = send(&public, get(&format!("/api/v1/meetings{query}"))).await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_request",
            query,
        );
    }

    // First listing contacts the archive and populates the in-memory cache.
    let calls_before = fx.fake.total_calls();
    let (status, headers, body) = send(&public, get("/api/v1/meetings")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "/api/v1/meetings");
    let payload = json_body(&body);
    assert_eq!(payload["count"], 3);
    assert_eq!(payload["cached"], false);
    assert_eq!(
        payload["meetings"][0],
        json!({
            "name": MEETING_3,
            "number": 127,
            "docs_ftp_path": format!("{BASE_PATH}/{MEETING_3}/Docs"),
            "docs_https_url": format!("https://ftp.3gpp.org{BASE_PATH}/{MEETING_3}/Docs"),
        })
    );
    assert!(fx.fake.total_calls() > calls_before);
    assert!(payload.get("operation_id").is_none());

    // Subsequent reads use the cache without transport calls.
    let calls_after_first = fx.fake.total_calls();
    let (status, _, body) = send(&public, get("/api/v1/meetings?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let limited = json_body(&body);
    assert_eq!(limited["count"], 1);
    assert_eq!(limited["cached"], true);
    assert_eq!(limited["meetings"][0]["name"], MEETING_3);
    let (status, _, body) = send(&public, get("/api/v1/meetings?limit=0")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 3);
    assert_eq!(fx.fake.total_calls(), calls_after_first);

    // GET refresh=true is an explicit mutation requiring operator+CSRF.
    let (status, _, body) = send(&public, get("/api/v1/meetings?refresh=true")).await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "refresh unauth",
    );
    let (status, _, body) = send(
        &public,
        with_jar(
            Request::builder()
                .method("GET")
                .uri("/api/v1/meetings?refresh=true"),
            &auth.jar,
        )
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "refresh no csrf",
    );
    let (status, _, body) = send(
        &public,
        get_authed("/api/v1/meetings?refresh=true&limit=2", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let refreshed = json_body(&body);
    assert_eq!(refreshed["count"], 2);
    assert_eq!(refreshed["cached"], false);
    assert_eq!(refreshed["fallback"], false);
    assert_eq!(refreshed["limit"], 2);
    assert!(refreshed["operation_id"].as_i64().is_some());
    assert!(refreshed["refreshed_at"].as_str().is_some());

    // POST /api/v1/meetings/refresh requires auth+CSRF and accepts JSON `_csrf`.
    let (status, _, body) = send(&public, post_json("/api/v1/meetings/refresh", "{}")).await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "refresh post unauth",
    );
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf("/api/v1/meetings/refresh", "{}", &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "refresh post no csrf",
    );
    let body_with_token = json!({
        "limit": 1,
        "_csrf": auth.csrf,
    })
    .to_string();
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf("/api/v1/meetings/refresh", &body_with_token, &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let outcome = json_body(&body);
    assert_eq!(outcome["count"], 1);
    assert_eq!(outcome["limit"], 1);
    assert_eq!(outcome["meetings"][0]["name"], MEETING_3);
    assert_eq!(outcome["fallback"], false);
    let refresh_op_id = outcome["operation_id"]
        .as_i64()
        .expect("refresh operation id");
    assert!(refresh_op_id > 0);

    // Invalid refresh body/filters.
    let (status, _, body) = send(
        &public,
        post_json_authed("/api/v1/meetings/refresh", r#"{"unknown":true}"#, &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_request",
        "refresh unknown field",
    );
    let (status, _, body) = send(
        &public,
        post_json_authed("/api/v1/meetings/refresh", "not json", &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_request",
        "refresh bad json",
    );

    // Locked resource maps to 409 with code/resource.
    let _lock = ResourceLock::try_acquire(&fx.runtime().paths().lock_dir, SA3_WORKBOOKS_RESOURCE)
        .expect("lock acquire")
        .expect("lock free");
    let (status, _, body) = send(
        &public,
        post_json_authed("/api/v1/meetings/refresh", "{}", &auth),
    )
    .await;
    let locked = assert_typed_error(
        status,
        StatusCode::CONFLICT,
        &body,
        "locked",
        "refresh locked",
    );
    assert_eq!(locked["resource"], SA3_WORKBOOKS_RESOURCE);
    drop(_lock);

    // Operations and events reflect the persisted refresh operations.
    let (status, _, body) = send(&public, get("/api/v1/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let operations = json_body(&body);
    assert_eq!(operations["count"], 2);
    assert_eq!(operations["operations"][0]["kind"], "sa3.meetings.refresh");
    let (status, _, body) =
        send(&public, get(&format!("/api/v1/operations/{refresh_op_id}"))).await;
    assert_eq!(status, StatusCode::OK);
    let op = json_body(&body);
    assert_eq!(op["id"], refresh_op_id);
    assert_eq!(op["status"], "succeeded");
    assert_eq!(op["kind"], "sa3.meetings.refresh");

    let (status, _, body) = send(&public, get("/api/v1/events?after=0&limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let events = json_body(&body);
    assert!(events["count"].as_u64().expect("event count") >= 2);
    assert_eq!(events["events"][0]["source"], "sa3");
    assert_eq!(events["events"][0]["kind"], "sa3.meetings.refresh");
    assert!(events["next_after"].as_i64().is_some());
}

#[tokio::test]
async fn index_cache_load_upload_delete_and_validation() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;
    let state_dir_text = fx.state_dir.to_string_lossy().into_owned();

    // Initially no cached indexes.
    let (status, _, body) = send(&public, get("/api/v1/indexes")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"indexes": [], "count": 0}));
    let (status, _, body) = send(&public, get(&format!("/api/v1/meetings/{MEETING}/index"))).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "no cached index",
    );

    // Invalid meeting identifiers are rejected before touching state.
    let (status, _, body) = send(&public, get("/api/v1/meetings/bad..name/filter_options")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "bad meeting get",
    );
    let (status, _, body) = send(
        &public,
        post_json_authed("/api/v1/meetings/bad..name/index", "", &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "bad meeting load",
    );

    // Load requires operator auth + CSRF.
    let (status, _, body) = send(
        &public,
        post_json(&format!("/api/v1/meetings/{MEETING}/index"), ""),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "index load unauth",
    );
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf(&format!("/api/v1/meetings/{MEETING}/index"), "", &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "index load no csrf",
    );

    // Load downloads the synthetic workbook from the fake transport.
    let loaded = load_index(&public, &auth, MEETING).await;
    assert!(loaded["operation_id"].as_i64().is_some());
    assert_eq!(loaded["meeting"]["name"], MEETING);
    assert_eq!(
        loaded["index_filename"],
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
    assert_eq!(loaded["row_count"], 3);
    assert_eq!(loaded["cached"], false);
    assert_eq!(loaded["downloaded"], true);
    assert_eq!(loaded["fallback"], false);
    assert_eq!(loaded["manual_upload"], false);
    assert_eq!(loaded["warnings"], json!([]));
    assert_eq!(loaded["last_error"], Value::Null);
    assert_eq!(loaded["remote_filename"], INDEX_REMOTE);
    assert_eq!(loaded["manifest"]["schema_version"], 1);
    assert_eq!(loaded["manifest"]["meeting"], MEETING);
    assert_eq!(
        loaded["manifest"]["local_filename"],
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
    assert_eq!(loaded["manifest"]["source"], "remote");
    assert_eq!(loaded["manifest"]["original_filename"], Value::Null);
    assert!(loaded["manifest"]["sha256"]
        .as_str()
        .is_some_and(|value| value.len() == 64));
    assert!(loaded["manifest"]["size_bytes"].as_u64().expect("size") > 0);
    assert_eq!(loaded["headers"].as_array().expect("headers").len(), 11);
    // Public response never exposes the absolute workbook path.
    let loaded_text = serde_json::to_string(&loaded).expect("serialize");
    assert!(!loaded_text.contains(&state_dir_text));
    assert!(loaded.get("workbook_path").is_none());

    // Indexes listing exposes the cached manifest summary.
    let (status, headers, body) = send(&public, get("/api/v1/indexes")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "/api/v1/indexes");
    let indexes = json_body(&body);
    assert_eq!(indexes["count"], 1);
    let summary = &indexes["indexes"][0];
    assert_eq!(summary["meeting"], MEETING);
    assert_eq!(
        summary["local_filename"],
        "meeting_index_TSGS3_125_Dallas.xlsx"
    );
    assert_eq!(summary["remote_filename"], INDEX_REMOTE);
    assert_eq!(summary["source"], "remote");
    assert_eq!(summary["sha256"], loaded["manifest"]["sha256"]);
    assert_eq!(summary["size_bytes"], loaded["manifest"]["size_bytes"]);
    assert!(summary["remote_mtime"].as_str().is_some());
    assert!(summary["updated_at"].as_str().is_some());
    assert!(!serde_json::to_string(&indexes)
        .unwrap()
        .contains(&state_dir_text));

    // Cached index read returns metadata, rows and filter options.
    let (status, _, body) = send(&public, get(&format!("/api/v1/meetings/{MEETING}/index"))).await;
    assert_eq!(status, StatusCode::OK);
    let cached = json_body(&body);
    assert_eq!(cached["meeting"]["name"], MEETING);
    assert_eq!(cached["row_count"], 3);
    assert_eq!(cached["manifest"], loaded["manifest"]);
    assert_eq!(cached["headers"], loaded["headers"]);
    assert_eq!(
        cached["filter_options"]["source"],
        json!(["BSI", "Nokia, Ericsson"])
    );
    assert_eq!(cached["filter_options"]["agenda"], json!(["6.1", "7.2"]));
    assert_eq!(
        cached["filter_options"]["title"],
        json!([TITLE_FILTER_HINT])
    );

    // Second load reuses the cache when the remote mtime is unchanged.
    let second = load_index(&public, &auth, MEETING).await;
    assert_eq!(second["cached"], true);
    assert_eq!(second["downloaded"], false);
    assert_eq!(second["row_count"], 3);
    assert!(second["operation_id"].as_i64().unwrap() > loaded["operation_id"].as_i64().unwrap());

    // Delete requires auth+CSRF and removes the cache.
    let (status, _, body) = send(
        &public,
        delete_authed(&format!("/api/v1/meetings/{MEETING}/index"), &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let removed = json_body(&body);
    assert_eq!(removed["meeting"], MEETING);
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["cleared_selection"], true);
    assert!(removed["operation_id"].as_i64().is_some());
    let (status, _, body) = send(&public, get(&format!("/api/v1/meetings/{MEETING}/index"))).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "deleted index",
    );
    let (status, _, body) = send(&public, get("/api/v1/indexes")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);

    // Upload validation: auth/CSRF, filename sources, workbook validation.
    let workbook = fixture_workbook();
    let (status, _, body) = send(
        &public,
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/v1/meetings/{MEETING_3}/index/upload?filename=manual.xlsx"
            ))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(workbook.clone()))
            .unwrap(),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "upload unauth",
    );
    let (status, _, body) = send(
        &public,
        authed_builder(
            "POST",
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=manual.xlsx"),
            &auth,
        )
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(workbook.clone()))
        .unwrap(),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "upload no csrf",
    );
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload"),
            workbook.clone(),
            &auth,
            None,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_filename",
        "upload no filename",
    );
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=..%2Fevil.xlsx"),
            workbook.clone(),
            &auth,
            None,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_filename",
        "upload traversal filename",
    );
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=bad.xlsx"),
            b"not an xlsx".to_vec(),
            &auth,
            None,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_workbook",
        "upload invalid workbook",
    );
    // The upload route raises the body limit above axum's 2 MiB default, so a
    // multi-megabyte workbook reaches validation instead of a transport 413.
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=large.xlsx"),
            vec![0_u8; 3 * 1024 * 1024],
            &auth,
            None,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_workbook",
        "upload large invalid workbook",
    );
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=empty.xlsx"),
            Vec::new(),
            &auth,
            None,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_request",
        "upload empty body",
    );

    // Upload raw bytes with query filename and CSRF header.
    let (status, headers, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_3}/index/upload?filename=manual.xlsx"),
            workbook.clone(),
            &auth,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "upload query filename");
    let uploaded = json_body(&body);
    assert_eq!(uploaded["meeting"]["name"], MEETING_3);
    assert_eq!(uploaded["row_count"], 3);
    assert_eq!(uploaded["manual_upload"], true);
    assert_eq!(uploaded["cached"], false);
    assert_eq!(uploaded["downloaded"], false);
    assert_eq!(uploaded["manifest"]["source"], "manual");
    assert_eq!(uploaded["manifest"]["original_filename"], "manual.xlsx");
    assert_eq!(uploaded["manifest"]["remote_filename"], Value::Null);
    assert!(uploaded["operation_id"].as_i64().is_some());

    // Upload with X-Filename header (no query filename).
    let (status, _, body) = send(
        &public,
        post_upload_authed(
            &format!("/api/v1/meetings/{MEETING_2}/index/upload"),
            workbook,
            &auth,
            Some("header-name.xlsx"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let header_uploaded = json_body(&body);
    assert_eq!(header_uploaded["meeting"]["name"], MEETING_2);
    assert_eq!(header_uploaded["manifest"]["source"], "manual");
    assert_eq!(
        header_uploaded["manifest"]["original_filename"],
        "header-name.xlsx"
    );

    let (status, _, body) = send(&public, get("/api/v1/indexes")).await;
    assert_eq!(status, StatusCode::OK);
    let indexes = json_body(&body);
    assert_eq!(indexes["count"], 2);
    let names: Vec<&str> = indexes["indexes"]
        .as_array()
        .expect("indexes")
        .iter()
        .map(|entry| entry["meeting"].as_str().expect("meeting"))
        .collect();
    assert_eq!(names, vec![MEETING_2, MEETING_3]);

    // Delete auth rules.
    let (status, _, body) = send(
        &public,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/meetings/{MEETING_3}/index"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "delete unauth",
    );
    let (status, _, body) = send(
        &public,
        authed_builder(
            "DELETE",
            &format!("/api/v1/meetings/{MEETING_3}/index"),
            &auth,
        )
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "delete no csrf",
    );
    // CSRF via `_csrf` query parameter works without the header.
    let (status, _, body) = send(
        &public,
        authed_builder(
            "DELETE",
            &format!("/api/v1/meetings/{MEETING_3}/index?_csrf={}", auth.csrf),
            &auth,
        )
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["removed"], true);
}

#[tokio::test]
async fn filter_options_filter_rows_and_tdoc_listing() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;

    // No selected meeting -> 400 for filter options.
    let (status, _, body) = send(&public, get("/api/v1/filter_options")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "filter options no selection",
    );

    let loaded = load_index(&public, &auth, MEETING).await;
    assert_eq!(loaded["row_count"], 3);

    // Filter options for selected and explicit meetings.
    for (path, label) in [
        (
            "/api/v1/filter_options".to_owned(),
            "selected filter options",
        ),
        (
            "/api/v1/filter_options?meeting=TSGS3_125_Dallas".to_owned(),
            "query meeting filter options",
        ),
        (
            format!("/api/v1/meetings/{MEETING}/filter_options"),
            "path meeting filter options",
        ),
    ] {
        let (status, headers, body) = send(&public, get(&path)).await;
        assert_eq!(status, StatusCode::OK, "{label}");
        assert_json_headers(&headers, label);
        let payload = json_body(&body);
        assert_eq!(payload["meeting"], MEETING, "{label}");
        let options = &payload["filter_options"];
        assert_eq!(options["agenda"], json!(["6.1", "7.2"]), "{label}");
        assert_eq!(
            options["agenda_desc"],
            json!(["Network Slicing", "Security & Assurance <v2>"]),
            "{label}"
        );
        assert_eq!(
            options["source"],
            json!(["BSI", "Nokia, Ericsson"]),
            "{label}"
        );
        assert_eq!(options["type"], json!(["CR", "TDoc"]), "{label}");
        assert_eq!(options["release"], json!(["Rel-18", "Rel-19"]), "{label}");
        assert_eq!(options["spec"], json!(["33.328", "33.501"]), "{label}");
        assert_eq!(
            options["status"],
            json!(["available", "revised"]),
            "{label}"
        );
        assert_eq!(options["wi"], json!(["WI1", "WI2", "WI3"]), "{label}");
        assert_eq!(options["title"], json!([TITLE_FILTER_HINT]), "{label}");
    }
    // Nine-key order preserved in raw JSON.
    let (_, _, body) = send(
        &public,
        get(&format!("/api/v1/meetings/{MEETING}/filter_options")),
    )
    .await;
    let text = String::from_utf8(body).expect("filter options utf8");
    let options_start = text
        .find("\"filter_options\":{")
        .expect("filter options start");
    let options_text = &text[options_start..];
    let mut last = 0;
    for key in [
        "agenda",
        "agenda_desc",
        "source",
        "type",
        "release",
        "spec",
        "status",
        "wi",
        "title",
    ] {
        let marker = format!("\"{key}\":");
        let position = options_text
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {key}"));
        assert!(position >= last, "filter option key order changed at {key}");
        last = position;
    }

    let (status, _, body) = send(
        &public,
        get("/api/v1/filter_options?meeting=TSGS3_999_Missing"),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "missing filter options",
    );
    let (status, _, body) = send(&public, get("/api/v1/meetings/bad..name/filter_options")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "bad filter options meeting",
    );

    // POST filter (read-only, open).
    let (status, headers, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/filter"),
            r#"{"filter":"source=BSI"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "filter rows");
    let filtered = json_body(&body);
    assert_eq!(filtered["meeting"], MEETING);
    assert_eq!(filtered["filter"], "source=BSI");
    assert_eq!(filtered["path"], "simple_or");
    assert_eq!(filtered["count"], 2);
    assert_eq!(filtered["rows"][0]["TDoc"], "S3-250001");
    assert_eq!(filtered["rows"][1]["TDoc"], "S3-250003");
    assert_eq!(filtered["rows"][0]["Source"], "BSI");

    let (status, _, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/filter"),
            r#"{"filter":""}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let all = json_body(&body);
    assert_eq!(all["path"], "identity");
    assert_eq!(all["count"], 3);

    for body_text in [
        "",
        "{}",
        "not json",
        r#"{"filter":123}"#,
        r#"{"unknown":true}"#,
    ] {
        let (status, _, body) = send(
            &public,
            post_json(&format!("/api/v1/meetings/{MEETING}/filter"), body_text),
        )
        .await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_request",
            &format!("filter body {body_text:?}"),
        );
    }

    // GET /tdocs with filter and no filter.
    let (status, _, body) = send(
        &public,
        get(&format!(
            "/api/v1/meetings/{MEETING}/tdocs?filter={}",
            url_encode("source=BSI")
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tdocs = json_body(&body);
    assert_eq!(tdocs["meeting"], MEETING);
    assert_eq!(tdocs["filter"], "source=BSI");
    assert_eq!(tdocs["path"], "simple_or");
    assert_eq!(tdocs["count"], 2);
    assert_eq!(tdocs["rows"][0]["TDoc"], "S3-250001");
    assert_eq!(tdocs["rows"][1]["TDoc"], "S3-250003");

    let (status, _, body) = send(&public, get(&format!("/api/v1/meetings/{MEETING}/tdocs"))).await;
    assert_eq!(status, StatusCode::OK);
    let tdocs_all = json_body(&body);
    assert_eq!(tdocs_all["filter"], "");
    assert_eq!(tdocs_all["path"], "identity");
    assert_eq!(tdocs_all["count"], 3);

    let (status, _, body) = send(
        &public,
        get(&format!(
            "/api/v1/meetings/{MEETING}/tdocs?filter=source%3DNoSuch"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);

    let (status, _, body) = send(&public, get("/api/v1/meetings/TSGS3_999_Missing/tdocs")).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "missing tdocs index",
    );
}

#[tokio::test]
async fn table_read_validation_grouping_and_save() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;
    let session = load_index(&public, &auth, MEETING).await;
    assert_eq!(session["row_count"], 3);

    // Open read-only table render.
    let (status, headers, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"filter":"source=BSI","selection":"own","title":"My Table"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "table render");
    let table = json_body(&body);
    assert_eq!(table["meeting"], MEETING);
    assert_eq!(table["title"], "My Table");
    assert_eq!(table["count"], 2);
    let markdown = table["markdown"].as_str().expect("markdown");
    assert!(markdown.starts_with("# My Table - TSGS3_125_Dallas\n\n"));
    assert!(markdown.contains("Filter: source=BSI\n\n"));
    assert!(markdown.contains("Total contributions: 2\n"));
    assert!(markdown.contains("[S3-250001](https://ftp.3gpp.org"));
    assert!(markdown.contains("S3-250003"));
    assert!(!markdown.contains("S3-250002"));
    assert!(markdown.contains("Generated on: "));
    assert!(table.get("saved_path").is_none());
    assert!(table.get("operation_id").is_none());

    // Selection modes: others and company object.
    let (status, _, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"selection":"others"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let others = json_body(&body);
    assert_eq!(others["count"], 1);
    assert!(others["markdown"].as_str().unwrap().contains("S3-250002"));
    assert!(!others["markdown"].as_str().unwrap().contains("S3-250001"));

    let (status, _, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"selection":{"company":"BSI"}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 2);

    // Sorting and grouping.
    let (status, _, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"sort":[{"column":"TDoc","descending":true}]}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sorted = json_body(&body);
    let sorted_md = sorted["markdown"].as_str().expect("sorted markdown");
    let p3 = sorted_md.find("[S3-250003]").unwrap();
    let p2 = sorted_md.find("[S3-250002]").unwrap();
    let p1 = sorted_md.find("[S3-250001]").unwrap();
    assert!(p3 < p2 && p2 < p1, "descending TDoc order");

    let (status, _, body) = send(
        &public,
        post_json(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"group_by":"Agenda item"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let grouped = json_body(&body);
    let grouped_md = grouped["markdown"].as_str().expect("grouped markdown");
    assert!(grouped_md.contains("## Agenda item: 6.1\n"));
    assert!(grouped_md.contains("## Agenda item: 7.2\n"));

    // Validation / no matches / bad options.
    let cases = [
        (
            r#"{"selection":"NoSuch"}"#,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"selection":{"company":"NoSuch"}}"#,
            StatusCode::NOT_FOUND,
            "no_matches",
        ),
        (
            r#"{"filter":"source=NoSuch"}"#,
            StatusCode::NOT_FOUND,
            "no_matches",
        ),
        (
            r#"{"sort":[{"column":"NoSuch"}]}"#,
            StatusCode::BAD_REQUEST,
            "unknown_sort_column",
        ),
        (
            r#"{"group_by":"NoSuch"}"#,
            StatusCode::BAD_REQUEST,
            "invalid_group_column",
        ),
        (
            r#"{"unknown":true}"#,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ];
    for (body_text, expected_status, code) in cases {
        let (status, _, body) = send(
            &public,
            post_json(&format!("/api/v1/meetings/{MEETING}/table"), body_text),
        )
        .await;
        assert_typed_error(status, expected_status, &body, code, body_text);
    }
    let (status, _, body) = send(
        &public,
        post_json("/api/v1/meetings/TSGS3_999_Missing/table", "{}"),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "table missing index",
    );
    let (status, _, body) =
        send(&public, post_json("/api/v1/meetings/bad..name/table", "{}")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "table bad meeting",
    );

    // save=true requires operator + CSRF and writes the exact returned markdown.
    let save_body = r#"{"filter":"source=BSI","save":true,"filename":"custom.md"}"#;
    let (status, _, body) = send(
        &public,
        post_json(&format!("/api/v1/meetings/{MEETING}/table"), save_body),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "table save unauth",
    );
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf(
            &format!("/api/v1/meetings/{MEETING}/table"),
            save_body,
            &auth,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "table save no csrf",
    );

    let (status, headers, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/table"),
            save_body,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "table save");
    let saved = json_body(&body);
    assert_eq!(saved["meeting"], MEETING);
    assert_eq!(saved["count"], 2);
    assert_eq!(saved["saved_path"], "custom.md");
    let save_op = saved["operation_id"].as_i64().expect("save operation id");
    assert!(save_op > 0);
    let saved_markdown = saved["markdown"].as_str().expect("saved markdown");
    let saved_file = fx.runtime().downloads_dir().join("custom.md");
    assert_eq!(
        fs::read_to_string(&saved_file).expect("saved table file"),
        saved_markdown
    );
    let (status, _, body) = send(&public, get(&format!("/api/v1/operations/{save_op}"))).await;
    assert_eq!(status, StatusCode::OK);
    let op = json_body(&body);
    assert_eq!(op["kind"], "sa3.table.save");
    assert_eq!(op["status"], "succeeded");

    // CSRF via JSON `_csrf` field.
    let body_with_csrf = json!({
        "filter": "source=BSI",
        "save": true,
        "filename": "csrf-body.md",
        "_csrf": auth.csrf,
    })
    .to_string();
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf(
            &format!("/api/v1/meetings/{MEETING}/table"),
            &body_with_csrf,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["saved_path"], "csrf-body.md");

    // Path traversal filename rejected and nothing written outside downloads.
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"filter":"source=BSI","save":true,"filename":"../escape.md"}"#,
            &auth,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_path",
        "table traversal filename",
    );
    assert!(!fx.state_dir.join("escape.md").exists());

    // Locked table save maps to 409.
    let _lock = ResourceLock::try_acquire(&fx.runtime().paths().lock_dir, SA3_DOWNLOADS_RESOURCE)
        .expect("lock acquire")
        .expect("lock free");
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/table"),
            r#"{"filter":"source=BSI","save":true,"filename":"locked.md"}"#,
            &auth,
        ),
    )
    .await;
    let locked = assert_typed_error(
        status,
        StatusCode::CONFLICT,
        &body,
        "locked",
        "table save locked",
    );
    assert_eq!(locked["resource"], SA3_DOWNLOADS_RESOURCE);
    drop(_lock);
}

#[tokio::test]
async fn search_fetch_and_selected_meeting_errors() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;

    // No selection and no explicit meeting.
    let (status, _, body) = send(&public, get("/api/v1/search?q=S3-250001")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "search no selection",
    );
    let (status, _, body) = send(&public, get("/api/v1/tdocs/S3-250001")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "fetch no selection",
    );

    load_index(&public, &auth, MEETING).await;

    // Search ranking/limit/validation.
    let (status, headers, body) = send(&public, get("/api/v1/search?q=S3-250001")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "search");
    let search = json_body(&body);
    assert_eq!(search["query"], "S3-250001");
    assert_eq!(search["meeting"], MEETING);
    assert_eq!(search["limit"], 20);
    assert_eq!(search["total_matches"], 2);
    assert_eq!(search["truncated"], false);
    let results = search["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["id"], "S3-250001");
    assert_eq!(results[0]["tdoc"], "S3-250001");
    assert_eq!(results[0]["title"], "SCAS Security");
    assert_eq!(results[0]["type"], "CR");
    assert_eq!(results[0]["meeting"], MEETING);
    assert!(results[0]["url"]
        .as_str()
        .is_some_and(|value| value.ends_with("/S3-250001.zip")));
    assert_eq!(results[1]["id"], "S3-250003");

    let (status, _, body) = send(&public, get("/api/v1/search?q=S3-250001&limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let limited = json_body(&body);
    assert_eq!(limited["limit"], 1);
    assert_eq!(limited["total_matches"], 2);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["results"].as_array().unwrap().len(), 1);

    let (status, _, body) = send(
        &public,
        get(&format!(
            "/api/v1/search?q=S3-250001&meeting={MEETING}&limit=500"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["limit"], 100);

    let (status, _, body) = send(&public, get("/api/v1/search?q=")).await;
    assert_eq!(status, StatusCode::OK);
    let empty = json_body(&body);
    assert_eq!(empty["query"], "");
    assert_eq!(empty["total_matches"], 0);
    assert_eq!(empty["results"], json!([]));

    for query in ["?q=x&limit=abc", "?q=x&limit=-1"] {
        let (status, _, body) = send(&public, get(&format!("/api/v1/search{query}"))).await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_request",
            query,
        );
    }
    let (status, _, body) =
        send(&public, get("/api/v1/search?q=x&meeting=TSGS3_999_Missing")).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "search missing index",
    );

    // Fetch selected and explicit meeting; case-insensitive id; artifact status.
    let (status, headers, body) = send(&public, get("/api/v1/tdocs/S3-250001")).await;
    assert_eq!(status, StatusCode::OK);
    assert_json_headers(&headers, "fetch selected");
    let fetched = json_body(&body);
    assert_eq!(fetched["id"], "S3-250001");
    assert_eq!(fetched["tdoc"], "S3-250001");
    assert_eq!(fetched["title"], "SCAS Security");
    assert_eq!(fetched["meeting"], MEETING);
    assert_eq!(fetched["source"], "BSI");
    assert_eq!(fetched["spec"], "33.328");
    assert_eq!(fetched["agenda_item"], "6.1");
    assert_eq!(fetched["type"], "CR");
    assert_eq!(fetched["agenda_description"], "Security & Assurance <v2>");
    assert_eq!(fetched["release"], "Rel-18");
    assert_eq!(fetched["current_version"], "1");
    assert_eq!(fetched["related_wis"], "WI1");
    assert_eq!(fetched["tdoc_status"], "available");
    assert_eq!(fetched["artifact_available"], false);
    assert_eq!(fetched["artifact_filename"], Value::Null);
    assert_eq!(fetched["artifact_path"], Value::Null);
    assert!(fetched["url"]
        .as_str()
        .is_some_and(|value| value.ends_with("/S3-250001.zip")));

    let (status, _, body) = send(
        &public,
        get(&format!("/api/v1/tdocs/s3-250001?meeting={MEETING}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], "S3-250001");

    let (status, _, body) = send(
        &public,
        get(&format!("/api/v1/tdocs/S3-999999?meeting={MEETING}")),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "tdoc_not_found",
        "fetch missing tdoc",
    );
    let (status, _, body) = send(
        &public,
        get("/api/v1/tdocs/S3-250001?meeting=TSGS3_999_Missing"),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "fetch missing index",
    );

    // Clearing the selection restores no-selected errors.
    fx.runtime().clear_selected();
    let (status, _, body) = send(&public, get("/api/v1/search?q=S3-250001")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "search cleared selection",
    );
    let (status, _, body) = send(&public, get("/api/v1/tdocs/S3-250001")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "fetch cleared selection",
    );
}

#[tokio::test]
async fn downloads_plan_execute_artifact_fetch_and_errors() {
    let fx = fixture();
    let public = fx.public();
    let auth = login(&public).await;
    load_index(&public, &auth, MEETING).await;
    let downloads_dir = fx.runtime().downloads_dir().to_path_buf();

    // Auth rules on public downloads.
    let dry_body = r#"{"tdocs":["S3-250001"],"dry_run":true}"#;
    let (status, _, body) = send(
        &public,
        post_json(&format!("/api/v1/meetings/{MEETING}/downloads"), dry_body),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::UNAUTHORIZED,
        &body,
        "unauthorized",
        "downloads unauth",
    );
    let (status, _, body) = send(
        &public,
        post_json_cookie_no_csrf(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            dry_body,
            &auth,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::FORBIDDEN,
        &body,
        "csrf_failed",
        "downloads no csrf",
    );

    // Dry run plan with explicit tdocs; no operation or files created.
    let (status, _, body_before) = send(&public, get("/api/v1/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let ops_before = json_body(&body_before)["count"]
        .as_u64()
        .expect("ops count");
    let plan_body = r#"{"tdocs":["S3-250001","S3-250002","S3-250003"],"dry_run":true}"#;
    let (status, headers, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            plan_body,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "downloads plan");
    let plan = json_body(&body);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["meeting"], MEETING);
    assert_eq!(
        plan["counts"],
        json!({"total": 3, "present": 2, "missing": 1, "duplicates": 0})
    );
    assert_eq!(plan["duplicates"], json!([]));
    let items = plan["items"].as_array().expect("plan items");
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["tdoc"], "S3-250001");
    assert_eq!(items[0]["selected_extension"], ".pdf");
    assert_eq!(items[0]["remote_filename"], "S3-250001.pdf");
    assert_eq!(items[0]["destination_filename"], "S3-250001.pdf");
    assert_eq!(items[0]["present"], true);
    assert_eq!(items[0]["available_candidates"], json!(["S3-250001.pdf"]));
    assert_eq!(items[1]["selected_extension"], ".docx");
    assert_eq!(items[1]["remote_filename"], "S3-250002.docx");
    assert_eq!(items[2]["present"], false);
    assert_eq!(items[2]["selected_extension"], Value::Null);
    assert!(plan.get("operation_id").is_none());
    let (status, _, body_after) = send(&public, get("/api/v1/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body_after)["count"].as_u64().expect("ops count"),
        ops_before,
        "dry run must not create an operation"
    );
    assert_eq!(
        fs::read_dir(&downloads_dir).expect("downloads dir").count(),
        0,
        "dry run must not write files"
    );

    // Dry run with filter selection and default all-rows selection.
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            r#"{"filter":"source=BSI","dry_run":true}"#,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let filtered_plan = json_body(&body);
    assert_eq!(
        filtered_plan["counts"],
        json!({"total": 2, "present": 1, "missing": 1, "duplicates": 0})
    );
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            r#"{"dry_run":true}"#,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["counts"]["total"], 3);

    // Validation errors.
    for (body_text, expected, code) in [
        (
            r#"{"tdocs":[],"dry_run":true}"#,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"tdocs":["S3-250001"],"filter":"source=BSI","dry_run":true}"#,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"tdocs":["../evil"],"dry_run":true}"#,
            StatusCode::BAD_REQUEST,
            "invalid_tdoc",
        ),
        (
            r#"{"filter":"source=NoSuch","dry_run":true}"#,
            StatusCode::NOT_FOUND,
            "no_matches",
        ),
        (
            r#"{"unknown":true,"dry_run":true}"#,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ] {
        let (status, _, body) = send(
            &public,
            post_json_authed(
                &format!("/api/v1/meetings/{MEETING}/downloads"),
                body_text,
                &auth,
            ),
        )
        .await;
        assert_typed_error(status, expected, &body, code, body_text);
    }
    let (status, _, body) = send(
        &public,
        post_json_authed("/api/v1/meetings/bad..name/downloads", "{}", &auth),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "downloads bad meeting",
    );

    // Execute downloads; verify summary, operation, files and fetch artifact status.
    let (status, headers, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            r#"{"tdocs":["S3-250001","S3-250002"]}"#,
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_json_headers(&headers, "downloads execute");
    let executed = json_body(&body);
    assert_eq!(executed["dry_run"], false);
    let download_op = executed["operation_id"]
        .as_i64()
        .expect("download operation id");
    assert!(download_op > 0);
    assert_eq!(
        executed["destination_dir"],
        downloads_dir.to_string_lossy().as_ref()
    );
    assert_eq!(executed["total"], 2);
    assert_eq!(executed["downloaded"], 2);
    assert_eq!(executed["skipped"], 0);
    assert_eq!(executed["missing"], 0);
    assert_eq!(executed["failed"], 0);
    assert_eq!(executed["all_failed"], false);
    let executed_items = executed["items"].as_array().expect("download items");
    assert_eq!(executed_items.len(), 2);
    assert_eq!(executed_items[0]["tdoc"], "S3-250001");
    assert_eq!(executed_items[0]["status"], "downloaded");
    assert_eq!(executed_items[0]["remote_filename"], "S3-250001.pdf");
    assert_eq!(executed_items[0]["bytes"], 7);
    assert_eq!(executed_items[1]["tdoc"], "S3-250002");
    assert_eq!(executed_items[1]["status"], "downloaded");
    assert_eq!(executed_items[1]["remote_filename"], "S3-250002.docx");
    assert_eq!(
        fs::read(downloads_dir.join("S3-250001.pdf")).expect("pdf file"),
        b"pdf-one"
    );
    assert_eq!(
        fs::read(downloads_dir.join("S3-250002.docx")).expect("docx file"),
        b"docx-two"
    );

    let (status, _, body) = send(&public, get(&format!("/api/v1/operations/{download_op}"))).await;
    assert_eq!(status, StatusCode::OK);
    let op = json_body(&body);
    assert_eq!(op["kind"], "sa3.downloads");
    assert_eq!(op["status"], "succeeded");
    let (status, _, body) = send(&public, get("/api/v1/events?after=0&limit=50")).await;
    assert_eq!(status, StatusCode::OK);
    let events = json_body(&body);
    assert!(events["events"]
        .as_array()
        .expect("events")
        .iter()
        .any(|event| event["kind"] == "sa3.downloads" && event["operation_id"] == download_op));

    let (status, _, body) = send(
        &public,
        get(&format!("/api/v1/tdocs/S3-250001?meeting={MEETING}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fetched = json_body(&body);
    assert_eq!(fetched["artifact_available"], true);
    assert_eq!(fetched["artifact_filename"], "S3-250001.pdf");
    assert!(fetched["artifact_path"]
        .as_str()
        .is_some_and(|value| value.ends_with("S3-250001.pdf")));

    // All missing execute maps to 500 and records a failed operation.
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            r#"{"tdocs":["S3-999999"]}"#,
            &auth,
        ),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        &body,
        "downloads_failed",
        "all missing execute",
    );
    let (status, _, body) = send(&public, get("/api/v1/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let operations = json_body(&body);
    assert!(operations["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .any(|operation| operation["kind"] == "sa3.downloads" && operation["status"] == "failed"));

    // Locked downloads resource maps to 409.
    let _lock = ResourceLock::try_acquire(&fx.runtime().paths().lock_dir, SA3_DOWNLOADS_RESOURCE)
        .expect("lock acquire")
        .expect("lock free");
    let (status, _, body) = send(
        &public,
        post_json_authed(
            &format!("/api/v1/meetings/{MEETING}/downloads"),
            r#"{"tdocs":["S3-250001"]}"#,
            &auth,
        ),
    )
    .await;
    let locked = assert_typed_error(
        status,
        StatusCode::CONFLICT,
        &body,
        "locked",
        "downloads locked",
    );
    assert_eq!(locked["resource"], SA3_DOWNLOADS_RESOURCE);
    drop(_lock);
}

#[tokio::test]
async fn internal_sa3_api_end_to_end() {
    let fx = fixture();
    let internal = fx.internal();
    let runtime = fx.runtime();
    runtime
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");

    // status/health
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["role"], "sa3");
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["ok"], true);

    // meetings (internal refresh allowed without auth)
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/meetings?limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    let meetings = json_body(&body);
    assert_eq!(meetings["count"], 2);
    assert_eq!(meetings["meetings"][0]["name"], MEETING_3);
    assert_eq!(meetings["meetings"][1]["name"], MEETING_2);
    let (status, _, body) = send(
        &internal,
        get("/internal/v1/sa3/meetings?refresh=true&limit=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let refreshed = json_body(&body);
    assert_eq!(refreshed["count"], 1);
    assert!(refreshed["operation_id"].as_i64().is_some());

    // cached index
    let (status, _, body) = send(
        &internal,
        get(&format!("/internal/v1/sa3/meetings/{MEETING}/index")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cached = json_body(&body);
    assert_eq!(cached["meeting"]["name"], MEETING);
    assert_eq!(cached["row_count"], 3);
    let (status, _, body) = send(
        &internal,
        get("/internal/v1/sa3/meetings/TSGS3_999_Missing/index"),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "index_not_cached",
        "internal cached index missing",
    );
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/meetings/bad..name/index")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_meeting",
        "internal bad index meeting",
    );

    // filter_options
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/filter_options")).await;
    assert_eq!(status, StatusCode::OK);
    let options = json_body(&body);
    assert_eq!(options["meeting"], MEETING);
    assert_eq!(
        options["filter_options"]["source"],
        json!(["BSI", "Nokia, Ericsson"])
    );
    let (status, _, body) = send(
        &internal,
        get(&format!(
            "/internal/v1/sa3/filter_options?meeting={MEETING}"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["meeting"], MEETING);

    // table (read-only and save=true without auth/CSRF)
    let (status, _, body) = send(
        &internal,
        post_json(
            "/internal/v1/sa3/table",
            &json!({"meeting": MEETING, "filter": "source=BSI", "selection": "all"}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let table = json_body(&body);
    assert_eq!(table["meeting"], MEETING);
    assert_eq!(table["count"], 2);
    assert!(table.get("saved_path").is_none());

    let (status, _, body) = send(
        &internal,
        post_json(
            "/internal/v1/sa3/table",
            &json!({
                "meeting": MEETING,
                "filter": "source=BSI",
                "save": true,
                "filename": "internal.md"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let saved = json_body(&body);
    assert_eq!(saved["saved_path"], "internal.md");
    assert!(saved["operation_id"].as_i64().is_some());
    assert!(fx.runtime().downloads_dir().join("internal.md").is_file());

    // When no meeting is selected and body omits meeting -> typed error.
    fx.runtime().clear_selected();
    let (status, _, body) = send(&internal, post_json("/internal/v1/sa3/table", "{}")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "no_selected_meeting",
        "internal table no meeting",
    );
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("reselect fixture meeting");

    // search/fetch
    let (status, _, body) = send(
        &internal,
        get(&format!(
            "/internal/v1/sa3/search?q=S3-250001&meeting={MEETING}"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["total_matches"], 2);
    let (status, _, body) = send(
        &internal,
        get(&format!(
            "/internal/v1/sa3/tdocs/S3-250001?meeting={MEETING}"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["tdoc"], "S3-250001");
    let (status, _, body) = send(
        &internal,
        get(&format!(
            "/internal/v1/sa3/tdocs/S3-999999?meeting={MEETING}"
        )),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "tdoc_not_found",
        "internal fetch missing",
    );

    // downloads (dry run and execute)
    let (status, _, body) = send(
        &internal,
        post_json(
            "/internal/v1/sa3/downloads",
            &json!({"meeting": MEETING, "tdocs": ["S3-250001"], "dry_run": true}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let plan = json_body(&body);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["counts"]["present"], 1);
    let (status, _, body) = send(
        &internal,
        post_json(
            "/internal/v1/sa3/downloads",
            &json!({"meeting": MEETING, "tdocs": ["S3-250002"], "dry_run": false}).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let executed = json_body(&body);
    assert_eq!(executed["dry_run"], false);
    assert_eq!(executed["downloaded"], 1);
    assert!(executed["operation_id"].as_i64().is_some());
    let (status, _, body) = send(&internal, post_json("/internal/v1/sa3/downloads", "{}")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let default_plan = json_body(&body);
    assert_eq!(default_plan["dry_run"], false);
    // Default body executed all rows; at least one document existed remotely.

    // operations/events
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/operations?limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    let operations = json_body(&body);
    assert_eq!(operations["count"], 2);
    let op_id = operations["operations"][0]["id"]
        .as_i64()
        .expect("operation id");
    let (status, _, body) = send(
        &internal,
        get(&format!("/internal/v1/sa3/operations/{op_id}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], op_id);
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/operations/abc")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_operation_id",
        "internal bad op id",
    );
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/operations/999999")).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "operation_not_found",
        "internal missing op",
    );
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/events?after=0&limit=5")).await;
    assert_eq!(status, StatusCode::OK);
    let events = json_body(&body);
    assert!(events["count"].as_u64().unwrap() <= 5);
    assert!(events["events"][0]["source"] == "sa3");
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/events?after=-1")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_request",
        "internal bad after",
    );
    let (status, _, body) = send(&internal, get("/internal/v1/sa3/operations?limit=abc")).await;
    assert_typed_error(
        status,
        StatusCode::BAD_REQUEST,
        &body,
        "invalid_request",
        "internal bad limit",
    );

    // Oversized JSON body is bounded and typed.
    let huge = format!(r#"{{"filter":"{}"}}"#, "a".repeat(1024 * 1024));
    let (status, _, body) = send(
        &internal,
        post_json(&format!("/internal/v1/sa3/table?meeting={MEETING}"), &huge),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        &body,
        "payload_too_large",
        "internal huge body",
    );
}

#[tokio::test]
async fn oversized_json_and_operation_error_shapes() {
    let fx = fixture();
    let public = fx.public();

    // >1 MiB JSON body rejected with 413 typed error before runtime work.
    let huge = format!(r#"{{"filter":"{}"}}"#, "a".repeat(1024 * 1024));
    let (status, _, body) = send(
        &public,
        post_json(&format!("/api/v1/meetings/{MEETING}/filter"), &huge),
    )
    .await;
    assert_typed_error(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        &body,
        "payload_too_large",
        "public huge filter body",
    );

    // Operations/events query validation and not-found errors.
    for query in ["?limit=abc", "?limit=-1"] {
        let (status, _, body) = send(&public, get(&format!("/api/v1/operations{query}"))).await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_request",
            query,
        );
    }
    for id in ["0", "-1", "abc", "1.5"] {
        let (status, _, body) = send(&public, get(&format!("/api/v1/operations/{id}"))).await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_operation_id",
            id,
        );
    }
    let (status, _, body) = send(&public, get("/api/v1/operations/999999")).await;
    assert_typed_error(
        status,
        StatusCode::NOT_FOUND,
        &body,
        "operation_not_found",
        "missing operation",
    );
    for query in [
        "?after=abc",
        "?after=-1",
        "?after=0&limit=abc",
        "?after=0&limit=-2",
    ] {
        let (status, _, body) = send(&public, get(&format!("/api/v1/events{query}"))).await;
        assert_typed_error(
            status,
            StatusCode::BAD_REQUEST,
            &body,
            "invalid_request",
            query,
        );
    }
    let (status, _, body) = send(&public, get("/api/v1/events?after=999999&limit=5")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({"events": [], "count": 0, "next_after": null})
    );

    // The typed status degrades safely when the workbooks directory is missing
    // instead of failing the route.
    let workbooks = fx.runtime().workbooks_dir().to_path_buf();
    fs::remove_dir_all(&workbooks).expect("remove workbooks dir");
    let (status, _, body) = send(&public, get("/api/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let degraded = json_body(&body);
    assert_eq!(degraded["health"]["ok"], false);
    assert!(!degraded["health"]["degraded_reasons"]
        .as_array()
        .expect("degraded reasons")
        .is_empty());
    let (status, _, body) = send(&public, get("/api/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["status"], "degraded");
    assert_eq!(health["ok"], false);
}

fn openapi_normalized_snapshot(document: &Value, bytes: &[u8]) -> Value {
    let doc_paths = document["paths"].as_object().expect("OpenAPI paths object");
    let mut path_names: Vec<&String> = doc_paths.keys().collect();
    path_names.sort();
    let mut paths = serde_json::Map::new();
    for path in path_names {
        let item = doc_paths[path].as_object().expect("OpenAPI path item");
        let mut method_names: Vec<&String> = item.keys().collect();
        method_names.sort();
        let mut methods = serde_json::Map::new();
        for method in method_names {
            let operation = &item[method];
            let mut responses: Vec<String> = operation["responses"]
                .as_object()
                .expect("OpenAPI responses")
                .keys()
                .cloned()
                .collect();
            responses.sort();
            let mut request_content_types: Vec<String> = operation
                .get("requestBody")
                .and_then(|body| body.get("content"))
                .and_then(Value::as_object)
                .map(|content| content.keys().cloned().collect())
                .unwrap_or_default();
            request_content_types.sort();
            methods.insert(
                method.clone(),
                json!({
                    "operationId": operation["operationId"],
                    "security": operation.get("security").is_some(),
                    "responses": responses,
                    "request_content_types": request_content_types,
                }),
            );
        }
        paths.insert(path.clone(), Value::Object(methods));
    }

    let mut schema_names: Vec<String> = document["components"]["schemas"]
        .as_object()
        .expect("OpenAPI schemas")
        .keys()
        .cloned()
        .collect();
    schema_names.sort();
    let mut security_schemes: Vec<String> = document["components"]["securitySchemes"]
        .as_object()
        .expect("OpenAPI security schemes")
        .keys()
        .cloned()
        .collect();
    security_schemes.sort();

    let tool_object = document["x-mcp-tools"]
        .as_object()
        .expect("x-mcp-tools object");
    let mut tool_names: Vec<&String> = tool_object.keys().collect();
    tool_names.sort();
    let mut mcp_tools = serde_json::Map::new();
    for name in tool_names {
        let tool = &tool_object[name];
        let mut input_properties: Vec<String> = tool["inputSchema"]["properties"]
            .as_object()
            .expect("tool input properties")
            .keys()
            .cloned()
            .collect();
        input_properties.sort();
        mcp_tools.insert(
            name.clone(),
            json!({
                "relatedOperations": tool["relatedOperations"],
                "resultSchema": tool["resultSchema"],
                "input_properties": input_properties,
            }),
        );
    }

    json!({
        "schema_version": 1,
        "provenance": "Normalized snapshot plus exact deterministic bytes hash of the public SA3 OpenAPI 3.0.3 document generated by glue-web; the full document is intentionally not duplicated.",
        "openapi": document["openapi"],
        "info": document["info"],
        "servers": document["servers"],
        "paths": paths,
        "schema_names": schema_names,
        "error_response_required": document["components"]["schemas"]["ErrorResponse"]["required"],
        "security_schemes": security_schemes,
        "mcp_tools": mcp_tools,
        "internal_api": document["x-internal-api"],
        "exact_bytes_len": bytes.len(),
        "exact_bytes_sha256": sha256_hex_bytes(bytes),
    })
}

fn openapi_golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sa3/openapi.golden.json")
}

#[tokio::test]
async fn openapi_normalized_golden_is_deterministic() {
    let fx = fixture();
    let public = fx.public();
    let (status, _, first) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    let document = json_body(&first);
    let actual = openapi_normalized_snapshot(&document, &first);
    let expected: Value = serde_json::from_str(
        &fs::read_to_string(openapi_golden_path()).expect("read fixtures/sa3/openapi.golden.json"),
    )
    .expect("parse openapi golden");
    assert_eq!(
        actual, expected,
        "OpenAPI golden mismatch; review and regenerate with: cargo test -p glue-web --test sa3_api regenerate_openapi_golden -- --ignored"
    );
    let (status, _, second) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first, second, "OpenAPI bytes must be deterministic");
}

#[tokio::test]
#[ignore = "rewrites fixtures/sa3/openapi.golden.json; review git diff"]
async fn regenerate_openapi_golden() {
    let fx = fixture();
    let public = fx.public();
    let (status, _, bytes) = send(&public, get("/api/v1/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    let document = json_body(&bytes);
    let snapshot = openapi_normalized_snapshot(&document, &bytes);
    let mut pretty = serde_json::to_vec_pretty(&snapshot).expect("serialize openapi golden");
    pretty.push(b'\n');
    fs::write(openapi_golden_path(), pretty).expect("write openapi golden");
}
