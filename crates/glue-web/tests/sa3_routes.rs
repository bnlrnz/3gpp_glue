//! Offline integration tests for the SA3 runtime wiring and legacy-compatible
//! public routes (`/health`, `/api/status`, `/meetings`, `/filter_options`,
//! `/table`, `/webui`, `/`) plus SSR page behavior. No network is used: a fake
//! `RemoteTransport` drives meeting listing and cached synthetic workbooks.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use glue_3gpp::transport::{
    sha256_hex_bytes, DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry,
    RemoteMetadata, RemoteTransport, TransportError,
};
use glue_core::config::{Config, Role};
use glue_sa3::filter::TITLE_FILTER_HINT;
use glue_sa3::{Sa3Runtime, TableRequest, SA3_VERSION};
use glue_web::{build_role_app, build_role_app_with_sa3, RoleApp, WebError};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime as ZipDateTime, ZipWriter};

const BASE_PATH: &str = "/tsg_sa/WG3_Security";
const MEETING: &str = "TSGS3_125_Dallas";
const MEETING_2: &str = "TSGS3_126_Goa";
const INDEX_REMOTE: &str = "TDoc_List_125.xlsx";
const REMOTE_TIME: &str = "2025-01-01T08:00:00Z";
const OPERATOR_TOKEN: &str = "glue-sa3-test-operator-token";

const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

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

fn fixed_timestamp() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(2 * 3600)
        .expect("fixed offset")
        .with_ymd_and_hms(2026, 12, 22, 23, 45, 9)
        .single()
        .expect("fixed timestamp")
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

#[derive(Clone)]
enum ListReply {
    Entries(Vec<RemoteEntry>),
    Error(String),
}

struct FakeTransport {
    listings: Mutex<HashMap<String, ListReply>>,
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
            .insert(dir.to_owned(), ListReply::Entries(entries));
    }

    fn set_listing_error(&self, dir: &str, message: &str) {
        self.listings
            .lock()
            .expect("listings lock")
            .insert(dir.to_owned(), ListReply::Error(message.to_owned()));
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
        match reply {
            Some(ListReply::Entries(entries)) => Ok(entries),
            Some(ListReply::Error(message)) => Err(permanent(&message)),
            None => Ok(Vec::new()),
        }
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

fn configure_meeting(fake: &FakeTransport, meeting: &str, workbook: Vec<u8>) {
    let docs = format!("{BASE_PATH}/{meeting}/Docs");
    fake.set_entries(
        &docs,
        vec![entry("notes.txt", false), entry(INDEX_REMOTE, false)],
    );
    let remote = format!("{docs}/{INDEX_REMOTE}");
    fake.set_metadata(&remote, Some(ts(REMOTE_TIME)));
    fake.set_file(&remote, workbook);
}

fn configure_all(fake: &FakeTransport) {
    fake.set_entries(
        BASE_PATH,
        vec![entry(MEETING, true), entry(MEETING_2, true)],
    );
    configure_meeting(fake, MEETING, fixture_workbook());
    configure_meeting(fake, MEETING_2, fixture_workbook());
}

// ---------------------------------------------------------------------------
// App fixture and HTTP helpers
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

fn other_role_config(root: &Path, role: Role) -> Config {
    fs::create_dir_all(root).expect("role root");
    let state_dir = root.join("state");
    let mut toml = format!(
        "role = \"{}\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        role.as_str(),
        state_dir.display(),
        root.join("run/internal.sock").display()
    );
    if role.requires_public_listener() {
        toml.push_str(&format!(
            "public_listener = \"{}\"\n",
            root.join("run/public.sock").display()
        ));
    }
    if role.requires_operator_auth() {
        let secret = root.join("operator.token");
        fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
        toml.push_str(&format!(
            "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            secret.display()
        ));
    }
    Config::from_toml_str(&toml).expect("valid role config")
}

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    fake: Arc<FakeTransport>,
}

impl Fixture {
    fn router(&self) -> Router {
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

fn fixture_with(configure: impl FnOnce(&FakeTransport)) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = sa3_config(dir.path());
    let fake = FakeTransport::new();
    configure(&fake);
    let runtime =
        Sa3Runtime::from_config_with_transport(&config, fake.clone()).expect("SA3 runtime");
    let app = build_role_app_with_sa3(config, Some(runtime)).expect("build SA3 app");
    Fixture {
        _dir: dir,
        app,
        fake,
    }
}

fn fixture() -> Fixture {
    fixture_with(configure_all)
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

fn post_form(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("POST form request")
}

async fn get_text(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, body) = send(router, get(path)).await;
    (
        status,
        headers,
        String::from_utf8(body).expect("utf-8 body"),
    )
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json body")
}

fn assert_security_headers(headers: &HeaderMap, label: &str) {
    assert_eq!(
        headers
            .get("x-content-type-options")
            .unwrap_or_else(|| panic!("{label}: missing nosniff"))
            .to_str()
            .unwrap(),
        "nosniff",
        "{label}"
    );
    assert_eq!(
        headers
            .get("x-frame-options")
            .unwrap_or_else(|| panic!("{label}: missing frame header"))
            .to_str()
            .unwrap(),
        "DENY",
        "{label}"
    );
    assert_eq!(
        headers
            .get("referrer-policy")
            .unwrap_or_else(|| panic!("{label}: missing referrer policy"))
            .to_str()
            .unwrap(),
        "same-origin",
        "{label}"
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .unwrap_or_else(|| panic!("{label}: missing CSP"))
            .to_str()
            .unwrap(),
        CSP,
        "{label}"
    );
}

fn assert_json_content_type(headers: &HeaderMap, label: &str) {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .unwrap_or_else(|| panic!("{label}: missing content type"))
        .to_str()
        .unwrap();
    assert!(
        content_type.starts_with("application/json"),
        "{label}: content type {content_type}"
    );
}

fn assert_no_inline_assets(body: &str, label: &str) {
    assert!(!body.contains("<style"), "{label}: inline style element");
    assert!(!body.contains(" style="), "{label}: inline style attribute");
    assert!(!body.contains("<script>"), "{label}: inline script element");
    assert!(!body.contains("onclick="), "{label}: inline event handler");
    assert!(!body.contains("cdnjs"), "{label}: CDN reference");
    assert!(
        !body.contains("fontawesome"),
        "{label}: FontAwesome reference"
    );
    assert!(!body.contains("http://"), "{label}: external http URL");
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

fn get_with_jar(path: &str, jar: &CookieJar) -> Request<Body> {
    with_jar(Request::builder().method("GET").uri(path), jar)
        .body(Body::empty())
        .expect("GET request")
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

async fn login(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = send(router, get("/login")).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let login_html = String::from_utf8(body).expect("login html");
    let login_csrf = extract_csrf(&login_html);
    let request = post_form_with_jar(
        "/login",
        &form_body(&[
            ("token", OPERATOR_TOKEN),
            ("_csrf", &login_csrf),
            ("next", "/webui"),
        ]),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, _, body) = send(router, get_with_jar("/webui", jar)).await;
    assert_eq!(status, StatusCode::OK);
    extract_csrf(&String::from_utf8(body).expect("webui html"))
}

fn normalize_generated_line(markdown: &str) -> String {
    markdown
        .lines()
        .map(|line| {
            if line.starts_with("Generated on: ") {
                "Generated on: <timestamp>"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_status_and_manifests_are_separated_without_network() {
    let fx = fixture();
    let router = fx.router();
    let internal = fx.internal();
    let calls_before = fx.fake.total_calls();

    let (status, headers, body) = send(&router, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/health");
    assert_json_content_type(&headers, "/health");
    let health = json_body(&body);
    assert_eq!(
        health,
        json!({
            "status": "healthy",
            "service": "SA3 Document Manager API",
            "version": SA3_VERSION,
        })
    );
    let raw_health = String::from_utf8(body).expect("health utf8");
    let status_pos = raw_health.find("\"status\"").expect("status key");
    let service_pos = raw_health.find("\"service\"").expect("service key");
    let version_pos = raw_health.find("\"version\"").expect("version key");
    assert!(status_pos < service_pos && service_pos < version_pos);

    let (status, headers, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/api/status");
    assert_json_content_type(&headers, "/api/status");
    let manifest = json_body(&body);
    let mut keys: Vec<&str> = manifest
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
    assert_eq!(manifest["name"], "SA3 Document Manager");
    assert_eq!(manifest["version"], SA3_VERSION);
    assert_eq!(manifest["health"]["ok"], true);
    assert_eq!(
        manifest["health"]["detail"],
        "No cached meeting index found; select a meeting to download one."
    );
    assert_eq!(manifest["data"]["updated_at"], Value::Null);
    assert_eq!(manifest["data"]["counts"], json!({"indexes": 0}));
    assert_eq!(manifest["capabilities"], json!([]));
    assert_eq!(
        manifest["links"],
        json!({
            "home": "/",
            "meetings": "/meetings",
            "filter_options": "/filter_options",
        })
    );
    assert_eq!(
        fx.fake.total_calls(),
        calls_before,
        "/api/status must not contact transport"
    );

    let (status, _, body) = send(&router, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let generic_health = json_body(&body);
    assert_eq!(generic_health["status"], "ok");
    assert_eq!(generic_health["role"], "sa3");
    assert_eq!(generic_health["version"], env!("CARGO_PKG_VERSION"));

    let (status, _, body) = send(&internal, get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_manifest = json_body(&body);
    assert_eq!(internal_manifest["role"], "sa3");
    assert_eq!(internal_manifest["name"], "SA3 Document Manager");
    assert_eq!(internal_manifest["version"], env!("CARGO_PKG_VERSION"));
    assert!(internal_manifest["health"]["ok"].is_boolean());
    assert_eq!(internal_manifest["links"]["home"], "/");
    assert_eq!(internal_manifest["links"]["health"], "/healthz");
    assert_eq!(internal_manifest["links"]["status"], "/api/status");

    let (status, _, body) = send(&internal, get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({
            "status": "ok",
            "role": "sa3",
            "version": env!("CARGO_PKG_VERSION"),
        })
    );

    for path in [
        "/internal/v1/health",
        "/internal/v1/status",
        "/internal/v1/events",
        "/internal/v1/sa3/status",
    ] {
        let (status, _, _) = send(&router, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak: {path}");
    }

    // Cached index counts are reflected by the legacy manifest without any
    // further transport call.
    let runtime = fx.runtime();
    runtime
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let calls_after_select = fx.fake.total_calls();
    let (status, _, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["data"]["counts"], json!({"indexes": 1}));
    assert!(manifest["data"]["updated_at"]
        .as_str()
        .is_some_and(|value| value.ends_with("+00:00")));
    assert!(manifest["health"]["detail"]
        .as_str()
        .expect("health detail")
        .contains("1 cached meeting index"));
    assert_eq!(fx.fake.total_calls(), calls_after_select);
}

#[tokio::test]
async fn meetings_route_limits_default_zero_and_errors() {
    let fx = fixture();
    let router = fx.router();

    let (status, headers, body) = send(&router, get("/meetings")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/meetings");
    assert_json_content_type(&headers, "/meetings");
    let payload = json_body(&body);
    assert_eq!(
        payload,
        json!({
            "success": true,
            "meetings": [MEETING_2, MEETING],
            "count": 2,
        })
    );
    assert!(payload["meetings"]
        .as_array()
        .expect("meetings array")
        .iter()
        .all(Value::is_string));
    let calls_after_first = fx.fake.total_calls();

    let (status, _, body) = send(&router, get("/meetings?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({"success": true, "meetings": [MEETING_2], "count": 1})
    );
    assert_eq!(
        fx.fake.total_calls(),
        calls_after_first,
        "cached listing must avoid transport"
    );

    let (status, _, body) = send(&router, get("/meetings?limit=0")).await;
    assert_eq!(status, StatusCode::OK);
    let all = json_body(&body);
    assert_eq!(all["count"], 2);
    assert_eq!(all["meetings"], json!([MEETING_2, MEETING]));

    for query in ["?limit=not-a-number", "?limit=", "?limit=-5", "?limit=2"] {
        let (status, _, body) = send(&router, get(&format!("/meetings{query}"))).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        assert_eq!(json_body(&body)["count"], 2, "{query}");
    }

    let error_fx = fixture_with(|fake| fake.set_listing_error(BASE_PATH, "offline archive"));
    let (status, headers, body) = send(&error_fx.router(), get("/meetings")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_security_headers(&headers, "/meetings error");
    assert_json_content_type(&headers, "/meetings error");
    let error = json_body(&body);
    assert_eq!(error["success"], false);
    let message = error["error"].as_str().expect("error message");
    assert!(message.contains("offline archive"), "{message}");
    assert!(message.chars().count() <= 2048);
    assert!(error.get("traceback").is_none());
}

#[tokio::test]
async fn filter_options_route_selection_envelope_and_key_order() {
    let fx = fixture();
    let router = fx.router();

    let (status, headers, body) = send(&router, get("/filter_options")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_security_headers(&headers, "/filter_options 400");
    assert_json_content_type(&headers, "/filter_options 400");
    assert_eq!(
        json_body(&body),
        json!({
            "success": false,
            "error": "No meeting selected. Provide meeting_number parameter.",
        })
    );

    let (status, headers, body) = send(&router, get("/filter_options?meeting_number=125")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/filter_options");
    assert_json_content_type(&headers, "/filter_options");
    let text = String::from_utf8(body.clone()).expect("filter options utf8");
    let mut last = 0;
    for token in [
        "\"success\":true",
        "\"meeting\":\"TSGS3_125_Dallas\"",
        "\"filter_options\":{",
    ] {
        let position = text
            .find(token)
            .unwrap_or_else(|| panic!("missing {token}"));
        assert!(position >= last, "top-level key order changed at {token}");
        last = position;
    }
    let options_start = text.find("\"filter_options\":{").expect("filter options");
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
            .unwrap_or_else(|| panic!("missing filter option key {key}"));
        assert!(position >= last, "filter option key order changed at {key}");
        last = position;
    }

    let payload = json_body(&body);
    assert_eq!(payload["success"], true);
    assert_eq!(payload["meeting"], MEETING);
    let options = &payload["filter_options"];
    assert_eq!(options["agenda"], json!(["6.1", "7.2"]));
    assert_eq!(
        options["agenda_desc"],
        json!(["Network Slicing", "Security & Assurance <v2>"])
    );
    assert_eq!(options["source"], json!(["BSI", "Nokia, Ericsson"]));
    assert_eq!(options["type"], json!(["CR", "TDoc"]));
    assert_eq!(options["release"], json!(["Rel-18", "Rel-19"]));
    assert_eq!(options["spec"], json!(["33.328", "33.501"]));
    assert_eq!(options["status"], json!(["available", "revised"]));
    assert_eq!(options["wi"], json!(["WI1", "WI2", "WI3"]));
    assert_eq!(options["title"], json!([TITLE_FILTER_HINT]));

    let (status, _, body) = send(&router, get("/filter_options")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["meeting"], MEETING);

    let (status, _, body) = send(
        &router,
        get("/filter_options?meeting_number=TSGS3_999_Missing"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let payload = json_body(&body);
    assert_eq!(payload["success"], false);
    assert!(payload.get("traceback").is_none());
    let message = payload["error"].as_str().expect("error message");
    assert!(!message.is_empty());
    assert!(message.chars().count() <= 2048);
}

#[tokio::test]
async fn table_route_validation_filtering_markdown_and_errors() {
    let fx = fixture();
    let router = fx.router();

    for (body_text, expected_error) in [
        ("", "No JSON body provided"),
        ("   ", "No JSON body provided"),
        ("{}", "No JSON body provided"),
        ("[]", "No JSON body provided"),
        ("null", "No JSON body provided"),
        ("not json", "No JSON body provided"),
        (r#"{"filter":"source=BSI"}"#, "meeting_number is required"),
        (r#"{"meeting_number":null}"#, "meeting_number is required"),
        (r#"{"meeting_number":""}"#, "meeting_number is required"),
        (r#"{"meeting_number":0}"#, "meeting_number is required"),
        (r#"{"meeting_number":false}"#, "meeting_number is required"),
    ] {
        let (status, headers, body) = send(&router, post_json("/table", body_text)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body_text:?}");
        assert_security_headers(&headers, "/table 400");
        assert_json_content_type(&headers, "/table 400");
        assert_eq!(
            json_body(&body),
            json!({"success": false, "error": expected_error}),
            "{body_text:?}"
        );
    }

    let (status, headers, body) = send(
        &router,
        post_json(
            "/table",
            r#"{"meeting_number":"125","filter":"source=BSI"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/table");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .expect("table content type")
            .to_str()
            .unwrap(),
        "text/plain; charset=utf-8"
    );
    let markdown = String::from_utf8(body).expect("markdown utf8");
    assert!(markdown.starts_with("# Filtered Contributions - TSGS3_125_Dallas\n\n"));
    assert!(markdown.contains("Filter: source=BSI\n\n"));
    assert!(markdown.contains("Total contributions: 2\n"));
    let generated = markdown
        .lines()
        .find(|line| line.starts_with("Generated on: "))
        .expect("generated timestamp line");
    assert_eq!(generated.len(), "Generated on: ".len() + 19);
    let runtime = fx.runtime();
    let expected = runtime
        .render_table_markdown(
            &TableRequest::for_meeting(MEETING)
                .with_filter("source=BSI")
                .with_title("Filtered Contributions"),
            fixed_timestamp(),
        )
        .expect("expected markdown");
    assert_eq!(
        normalize_generated_line(&markdown),
        normalize_generated_line(&expected)
    );

    // No filter (numeric meeting_number) and explicit empty filter both return
    // every row with legacy `Filter: None` (stateless, no stale filter).
    let expected_all = runtime
        .render_table_markdown(
            &TableRequest::for_meeting(MEETING).with_title("Filtered Contributions"),
            fixed_timestamp(),
        )
        .expect("expected all markdown");
    let (status, _, body) = send(&router, post_json("/table", r#"{"meeting_number":125}"#)).await;
    assert_eq!(status, StatusCode::OK);
    let markdown = String::from_utf8(body).expect("markdown utf8");
    assert!(markdown.contains("Filter: None\n\n"));
    assert!(markdown.contains("Total contributions: 3\n"));
    assert_eq!(
        normalize_generated_line(&markdown),
        normalize_generated_line(&expected_all)
    );

    let (status, _, body) = send(
        &router,
        post_json(
            "/table",
            r#"{"meeting_number":"TSGS3_125_Dallas","filter":""}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let markdown = String::from_utf8(body).expect("markdown utf8");
    assert!(markdown.contains("Filter: None\n\n"));
    assert!(markdown.contains("Total contributions: 3\n"));

    let (status, headers, body) = send(
        &router,
        post_json(
            "/table",
            r#"{"meeting_number":"125","filter":"source=NoSuchCompany"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_security_headers(&headers, "/table 404");
    assert_eq!(
        json_body(&body),
        json!({
            "success": false,
            "error": "No documents found matching criteria",
        })
    );

    let (status, _, body) = send(
        &router,
        post_json("/table", r#"{"meeting_number":"TSGS3_999_Missing"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let payload = json_body(&body);
    assert_eq!(payload["success"], false);
    assert!(payload.get("traceback").is_none());
    let message = payload["error"].as_str().expect("error message");
    assert!(!message.is_empty());
    assert!(message.chars().count() <= 2048);

    let (status, _, body) = send(
        &router,
        post_json("/table", r#"{"meeting_number":"125","filter":123}"#),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let payload = json_body(&body);
    assert_eq!(payload["success"], false);
    assert!(payload.get("traceback").is_none());
}

#[tokio::test]
async fn webui_get_rendering_escaping_csrf_and_shell() {
    let fx = fixture();
    let router = fx.router();

    // Unselected GET: meeting chooser, no filter form, no inline assets.
    let (status, headers, html) = get_text(&router, "/webui").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/webui unselected");
    assert_no_inline_assets(&html, "/webui unselected");
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("/static/app.css"));
    assert!(html.contains("/static/app.js"));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("action=\"/webui\""));
    assert!(html.contains("name=\"action\" value=\"select_meeting\""));
    assert!(html.contains("name=\"_csrf\""));
    assert!(html.contains(">-- Select a meeting --</option>"));
    assert!(html.contains(MEETING));
    assert!(html.contains(MEETING_2));
    assert!(!html.contains("name=\"filter\""));
    assert!(html.contains("Operator login"));
    assert!(html.contains("href=\"/login?next=%2Fwebui\""));

    // Select a cached meeting, then verify the full selected page.
    let runtime = fx.runtime();
    runtime
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let (status, headers, html) = get_text(&router, "/webui").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/webui selected");
    assert_no_inline_assets(&html, "/webui selected");
    assert!(html.contains("<h1>SA3 Document Manager</h1>"));
    assert!(html.contains(&format!(
        "<option value=\"{MEETING}\" selected>{MEETING}</option>"
    )));
    assert!(html.contains(&format!("<option value=\"{MEETING_2}\">")));
    assert!(html.contains("<strong>Current Meeting:</strong>"));
    assert!(html.contains("<strong>Total Documents:</strong> 3"));
    assert!(html.contains("<time datetime=\""));
    assert!(html.contains("data-timestamp=\""));
    assert!(html.contains("Filter Syntax:"));
    assert!(html.contains("Simple OR:"));
    assert!(html.contains("Boolean AND:"));
    assert!(html.contains("Negation:"));
    assert!(html.contains("Quotes for phrases:"));
    assert!(html.contains("Available Filter Values"));
    assert!(html.contains("agenda:\tagenda_desc:"));
    assert!(html.contains("6.1 \t Security &amp; Assurance &lt;v2&gt;"));
    assert!(html.contains("7.2 \t Network Slicing"));
    assert!(html.contains("BSI, Ericsson, Nokia"));
    assert!(!html.contains("Security & Assurance <v2>"));
    assert!(!html.contains("<v2>"));
    assert!(html.contains("name=\"action\" value=\"apply_filter\""));
    assert!(html.contains("id=\"filter\""));
    assert!(html.contains("name=\"filter\""));
    assert!(html.contains(&format!("name=\"meeting\" value=\"{MEETING}\"")));
    assert!(html.contains(&format!(
        "<input type=\"hidden\" name=\"_csrf\" value=\"{}\">",
        extract_csrf(&html)
    )));
    // Select, upload, filter and contribution-table forms each carry CSRF.
    assert_eq!(html.matches("name=\"_csrf\"").count(), 4);
    assert!(html.contains("&amp; source=Nokia"));
    assert!(!html.contains("Filtered Documents:"));
    assert!(!html.contains("3. Results (Markdown Table)"));

    let (status, headers, html) = get_text(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/ selected");
    assert_no_inline_assets(&html, "/ selected");
    assert!(html.contains("action=\"/webui\""));
    assert!(html.contains("name=\"action\" value=\"select_meeting\""));
    assert!(html.contains("name=\"action\" value=\"apply_filter\""));
    assert!(html.contains(&format!(
        "<option value=\"{MEETING}\" selected>{MEETING}</option>"
    )));
    assert!(html.contains("href=\"/login?next=%2F\""));
}

#[tokio::test]
async fn webui_post_select_apply_auth_csrf_and_messages() {
    let fx = fixture();
    let router = fx.router();
    let select_body = form_body(&[("action", "select_meeting"), ("meeting", MEETING)]);

    // POST actions require operator auth and CSRF.
    let (status, headers, body) = send(&router, post_form("/webui", &select_body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_json_content_type(&headers, "/webui unauthenticated");
    assert!(json_body(&body)["error"]
        .as_str()
        .is_some_and(|message| message.contains("operator authentication required")));
    let (status, _, _) = send(&router, post_form("/", &select_body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let mut jar = CookieJar::default();
    let active_csrf = login(&router, &mut jar).await;
    assert!(!active_csrf.is_empty());
    let (_, _, html) = send(&router, get_with_jar("/webui", &jar)).await;
    let html = String::from_utf8(html).expect("webui html");
    assert!(html.contains(&format!(
        "<input type=\"hidden\" name=\"_csrf\" value=\"{active_csrf}\">"
    )));

    let (status, _, _) = send(&router, post_form_with_jar("/webui", &select_body, &jar)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", "wrong-token"),
                ("action", "select_meeting"),
                ("meeting", MEETING),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(json_body(&body)["error"]
        .as_str()
        .is_some_and(|message| message.contains("CSRF")));

    // Empty meeting without an existing selection -> legacy error string.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "select_meeting"),
                ("meeting", ""),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Please select a meeting"));
    assert_no_inline_assets(&html, "empty select");

    // Successful selection.
    let (status, headers, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "select_meeting"),
                ("meeting", MEETING),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "select meeting POST");
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Meeting TSGS3_125_Dallas selected and index loaded"));
    assert!(html.contains("<strong>Current Meeting:</strong>"));
    assert!(html.contains("<strong>Total Documents:</strong> 3"));
    assert!(html.contains("6.1 \t Security &amp; Assurance &lt;v2&gt;"));
    assert_no_inline_assets(&html, "select success");

    // Selection failure on `/` renders the legacy error prefix and keeps the
    // page self-contained.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "select_meeting"),
                ("meeting", "TSGS3_999_Missing"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Failed to load index for meeting TSGS3_999_Missing:"));
    assert!(!html.contains("traceback"));
    assert_no_inline_assets(&html, "select failure");

    // Empty filter expression.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "apply_filter"),
                ("meeting", MEETING),
                ("filter", ""),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Please enter a filter expression"));

    // Successful filter: count, success message and result Markdown.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "apply_filter"),
                ("meeting", MEETING),
                ("filter", "source=BSI"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Filter applied: 2 documents found"));
    assert!(html.contains("Filtered Documents:</strong> 2"));
    assert!(html.contains("3. Results (Markdown Table)"));
    assert!(html.contains("# Filtered Contributions - TSGS3_125_Dallas"));
    assert!(html.contains("Filter: source=BSI"));
    assert!(html.contains("Total contributions: 2"));
    assert!(html.contains("S3-250001"));
    assert!(html.contains("S3-250003"));
    assert!(!html.contains("S3-250002"));
    assert!(html.contains(">source=BSI</textarea>"));

    // No match: legacy error string and zero count.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "apply_filter"),
                ("meeting", MEETING),
                ("filter", "source=NoSuchCompany"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("No documents match the filter criteria"));
    assert!(html.contains("Filtered Documents:</strong> 0"));
    assert!(!html.contains("# Filtered Contributions"));

    // User-supplied filter text is escaped in the textarea.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "apply_filter"),
                ("meeting", MEETING),
                ("filter", "title=<script>alert(1)</script>"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert_no_inline_assets(&html, "escaped filter");

    // No selection -> legacy `Filter error: ...` prefix.
    fx.runtime().clear_selected();
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &active_csrf),
                ("action", "apply_filter"),
                ("meeting", ""),
                ("filter", "source=BSI"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Filter error:"));
    assert!(html.contains("no meeting is selected"));
}

#[test]
fn sa3_runtime_wiring_injection_and_rejection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = sa3_config(dir.path());
    let fake = FakeTransport::new();
    let runtime =
        Sa3Runtime::from_config_with_transport(&config, fake.clone()).expect("SA3 runtime");

    let state = glue_web::AppState::from_config_with_sa3(config.clone(), Some(runtime))
        .expect("state with injected SA3 runtime");
    assert_eq!(state.role(), Role::Sa3);
    assert!(state.sa3_runtime().is_some());

    let runtime =
        Sa3Runtime::from_config_with_transport(&config, fake.clone()).expect("SA3 runtime");
    let app = build_role_app_with_sa3(config.clone(), Some(runtime)).expect("build SA3 app");
    assert!(app.public.is_some());
    assert!(app.state.sa3_runtime().is_some());

    // Default construction assembles the SA3 runtime offline without network.
    let default_dir = tempfile::tempdir().expect("tempdir");
    let default_config = sa3_config(default_dir.path());
    let default_app = build_role_app(default_config).expect("build default SA3 app");
    assert!(default_app.public.is_some());
    assert!(default_app.state.sa3_runtime().is_some());

    // Supplying an SA3 runtime for another role is rejected.
    let hub_root = dir.path().join("hub");
    let hub_config = other_role_config(&hub_root, Role::Hub);
    let reject_dir = tempfile::tempdir().expect("tempdir");
    let reject_config = sa3_config(reject_dir.path());
    let reject_runtime =
        Sa3Runtime::from_config_with_transport(&reject_config, fake).expect("SA3 runtime");
    let error = match build_role_app_with_sa3(hub_config, Some(reject_runtime)) {
        Ok(_) => panic!("SA3 runtime must be rejected for Hub"),
        Err(error) => error,
    };
    match error {
        WebError::InvalidConfig(message) => {
            assert!(message.contains("SA3 runtime"), "{message}");
            assert!(message.contains("non-sa3"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// S5-12 extended web UI tests: upload, structured builder, tables, downloads
// ---------------------------------------------------------------------------

const UPLOAD_BOUNDARY: &str = "----glueSa3UiBoundary";

fn multipart_body(fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some((field_name, filename, bytes)) = file {
        body.extend_from_slice(
            format!(
                "--{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\nContent-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.sheet\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{UPLOAD_BOUNDARY}--\r\n").as_bytes());
    body
}

fn multipart_oversize_body(csrf: &str, meeting: &str, file_len: usize) -> Vec<u8> {
    let prefix = format!(
        "--{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{csrf}\r\n\
         --{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"action\"\r\n\r\nupload_index\r\n\
         --{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"meeting\"\r\n\r\n{meeting}\r\n\
         --{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"large.xlsx\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    );
    let suffix = format!("\r\n--{UPLOAD_BOUNDARY}--\r\n");
    let mut body = Vec::with_capacity(prefix.len() + file_len + suffix.len());
    body.extend_from_slice(prefix.as_bytes());
    body.resize(prefix.len() + file_len, b'x');
    body.extend_from_slice(suffix.as_bytes());
    body
}

fn multipart_request(path: &str, body: Vec<u8>, jar: Option<&CookieJar>) -> Request<Body> {
    let builder = Request::builder().method("POST").uri(path).header(
        header::CONTENT_TYPE,
        format!("multipart/form-data; boundary={UPLOAD_BOUNDARY}"),
    );
    let builder = match jar {
        Some(jar) => with_jar(builder, jar),
        None => builder,
    };
    builder
        .body(Body::from(body))
        .expect("multipart POST request")
}

fn extract_table_preview(html: &str) -> String {
    let marker = "<pre data-sa3-table-preview>";
    let start = html.find(marker).expect("table preview") + marker.len();
    let end = start + html[start..].find("</pre>").expect("table preview end");
    html[start..end].to_owned()
}

fn extract_saved_table_href(html: &str) -> String {
    let marker = "<strong>Saved table:</strong>";
    let start = html.find(marker).expect("saved table marker") + marker.len();
    let href_marker = "href=\"";
    let href_start =
        html[start..].find(href_marker).expect("saved table href") + start + href_marker.len();
    let href_end = href_start + html[href_start..].find('"').expect("saved table href end");
    html[href_start..href_end].to_owned()
}

fn upload_form_fields<'a>(csrf: &'a str, meeting: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("_csrf", csrf),
        ("action", "upload_index"),
        ("meeting", meeting),
    ]
}

#[tokio::test]
async fn sa3_ui_renders_upload_builder_table_hooks_and_status() {
    let fx = fixture();
    let router = fx.router();
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");

    let (status, headers, html) = get_text(&router, "/webui").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "/webui S5-12");
    assert_no_inline_assets(&html, "/webui S5-12");

    // Manual workbook upload form.
    assert!(html.contains("action=\"/webui/upload\""));
    assert!(html.contains("enctype=\"multipart/form-data\""));
    assert!(html.contains("data-sa3-upload-form"));
    assert!(html.contains("name=\"file\" id=\"upload-file\""));
    assert!(html.contains("id=\"upload-meeting\""));
    assert!(html.contains("name=\"action\" value=\"upload_index\""));

    // Structured filter builder and advanced text mode over the same form.
    assert!(html.contains("data-sa3-builder"));
    assert!(html.contains("data-sa3-advanced"));
    for index in 0..3 {
        assert!(html.contains(&format!("name=\"field_{index}\"")));
        assert!(html.contains(&format!("name=\"value_{index}\"")));
        assert!(html.contains(&format!("name=\"negate_{index}\"")));
    }
    assert!(html.contains("name=\"op_0\""));
    assert!(html.contains("name=\"op_1\""));
    for key in [
        "title",
        "agenda_desc",
        "source",
        "agenda",
        "spec",
        "type",
        "release",
        "wi",
        "status",
    ] {
        assert!(
            html.contains(&format!("<option value=\"{key}\"")),
            "missing field {key}"
        );
    }
    assert!(html.contains("name=\"mode\" value=\"auto\""));
    assert!(html.contains("name=\"mode\" value=\"structured\""));
    assert!(html.contains("name=\"mode\" value=\"advanced\""));
    assert!(html.contains("id=\"filter\""));
    assert!(html.contains("name=\"filter\""));

    // Contribution table builder with selection, company, grouping and sort.
    assert!(html.contains("data-sa3-table-form"));
    assert!(html.contains("name=\"table_selection\""));
    assert!(html.contains("value=\"own\""));
    assert!(html.contains("value=\"others\""));
    assert!(html.contains("value=\"company\""));
    assert!(html.contains("name=\"table_company\""));
    assert!(html.contains("name=\"table_title\""));
    assert!(html.contains("name=\"table_group_by\""));
    assert!(html.contains("name=\"table_sort_column\""));
    assert!(html.contains("name=\"table_sort_dir\""));
    assert!(html.contains("value=\"build_table\""));
    assert!(html.contains("value=\"save_table\""));

    // Cached index/manifest status, health, operations and events.
    assert!(html.contains("data-sa3-status"));
    assert!(html.contains("data-live-poll=\"/api/v1/status\""));
    assert!(html.contains("data-live-url=\"/api/v1/status\""));
    assert!(html.contains("data-live-target"));
    assert!(html.contains("data-live-key=\"health.detail\""));
    assert!(html.contains("SA3 state is healthy"));
    assert!(html.contains("<h3>Cached Indexes</h3>"));
    assert!(html.contains("<code>remote</code>"));
    assert!(html.contains("<td>3</td>"));
    assert!(html.contains("data-sa3-operations"));
    assert!(html.contains("data-sa3-events"));
    assert!(html.contains("<code>sa3.index.load</code>"));
    assert!(html.contains("data-timestamp=\""));
    assert!(!html.contains("<v2>"));
    assert!(html.contains("&lt;v2&gt;"));
}

#[tokio::test]
async fn sa3_ui_structured_filter_matches_advanced_and_handles_invalid_input() {
    let fx = fixture();
    let router = fx.router();
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let mut jar = CookieJar::default();
    let csrf = login(&router, &mut jar).await;

    // Structured: quoted multi-value title AND negated source.
    let structured = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "structured"),
        ("field_0", "title"),
        ("value_0", "\"Other security title\", \"SCAS Security\""),
        ("op_0", "&"),
        ("field_1", "source"),
        ("value_1", "BSI"),
        ("negate_1", "1"),
    ]);
    let (status, headers, body) =
        send(&router, post_form_with_jar("/webui", &structured, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "structured filter");
    let html = String::from_utf8(body).expect("html");
    assert_no_inline_assets(&html, "structured filter");
    assert!(html.contains("Filter applied: 1 documents found"));
    assert!(html.contains("Filtered Documents:</strong> 1"));
    assert!(html.contains("data-sa3-generated-filter"));
    assert!(html.contains("data-sa3-count"));
    assert!(html.contains("data-sa3-select-all=\"tdoc\""));
    assert!(html.contains("data-sa3-download-form"));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250002\""));
    assert!(!html.contains("name=\"tdoc\" value=\"S3-250001\""));
    assert!(!html.contains("name=\"tdoc\" value=\"S3-250003\""));

    // Equivalent advanced text yields the same rows.
    let advanced = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "advanced"),
        (
            "filter",
            "title=\"Other security title\",\"SCAS Security\" & ~source=BSI",
        ),
    ]);
    let (status, _, body) = send(&router, post_form_with_jar("/webui", &advanced, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html_advanced = String::from_utf8(body).expect("html");
    assert!(html_advanced.contains("Filter applied: 1 documents found"));
    assert!(html_advanced.contains("name=\"tdoc\" value=\"S3-250002\""));
    assert!(!html_advanced.contains("name=\"tdoc\" value=\"S3-250001\""));
    assert!(!html_advanced.contains("name=\"tdoc\" value=\"S3-250003\""));

    // Structured OR matches advanced OR.
    let structured_or = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "structured"),
        ("field_0", "source"),
        ("value_0", "BSI"),
        ("op_0", "|"),
        ("field_1", "title"),
        ("value_1", "Other security title"),
    ]);
    let (status, _, body) = send(&router, post_form_with_jar("/webui", &structured_or, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html_or = String::from_utf8(body).expect("html");
    assert!(html_or.contains("Filter applied: 3 documents found"));
    for tdoc in ["S3-250001", "S3-250002", "S3-250003"] {
        assert!(html_or.contains(&format!("name=\"tdoc\" value=\"{tdoc}\"")));
    }
    let advanced_or = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("filter", "source=BSI | title=\"Other security title\""),
    ]);
    let (status, _, body) = send(&router, post_form_with_jar("/webui", &advanced_or, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html_advanced_or = String::from_utf8(body).expect("html");
    assert!(html_advanced_or.contains("Filter applied: 3 documents found"));
    for tdoc in ["S3-250001", "S3-250002", "S3-250003"] {
        assert!(html_advanced_or.contains(&format!("name=\"tdoc\" value=\"{tdoc}\"")));
    }

    // Precedence: auto prefers non-empty advanced text over structured rows.
    let auto_both = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "auto"),
        ("filter", "source=BSI"),
        ("field_0", "title"),
        ("value_0", "Other security title"),
    ]);
    let (status, _, body) = send(&router, post_form_with_jar("/webui", &auto_both, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Filter applied: 2 documents found"));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250001\""));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250003\""));
    assert!(!html.contains("name=\"tdoc\" value=\"S3-250002\""));

    // Explicit structured ignores advanced text; explicit advanced ignores rows.
    let explicit_structured = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "structured"),
        ("filter", "source=BSI"),
        ("field_0", "title"),
        ("value_0", "Other security title"),
    ]);
    let (status, _, body) = send(
        &router,
        post_form_with_jar("/webui", &explicit_structured, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Filter applied: 1 documents found"));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250002\""));

    let explicit_advanced = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "advanced"),
        ("filter", "source=BSI"),
        ("field_0", "title"),
        ("value_0", "Other security title"),
    ]);
    let (status, _, body) = send(
        &router,
        post_form_with_jar("/webui", &explicit_advanced, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Filter applied: 2 documents found"));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250001\""));

    // Invalid structured input is reported gracefully and escaped.
    for (pairs, expected) in [
        (
            vec![
                ("mode", "structured"),
                ("field_0", "bogus"),
                ("value_0", "x"),
            ],
            "unknown field",
        ),
        (
            vec![("mode", "structured"), ("field_0", ""), ("value_0", "x")],
            "select a field",
        ),
        (
            vec![
                ("mode", "structured"),
                ("field_0", "title"),
                ("value_0", ""),
            ],
            "enter at least one value",
        ),
        (
            vec![
                ("mode", "structured"),
                ("field_0", "title"),
                ("value_0", "SCAS"),
                ("op_0", "xor"),
                ("field_1", "source"),
                ("value_1", "BSI"),
            ],
            "Operator after condition 1",
        ),
        (
            vec![("mode", "structured")],
            "at least one structured filter condition",
        ),
        (
            vec![("mode", "bogus"), ("filter", "source=BSI")],
            "Invalid filter mode",
        ),
    ] {
        let mut all = vec![
            ("_csrf", csrf.as_str()),
            ("action", "apply_filter"),
            ("meeting", MEETING),
        ];
        all.extend(pairs);
        let (status, _, body) = send(
            &router,
            post_form_with_jar("/webui", &form_body(&all), &jar),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{expected}");
        let html = String::from_utf8(body).expect("html");
        assert!(html.contains("Filter error:"), "{expected}");
        assert!(html.contains(expected), "{expected}: {html}");
        assert!(!html.contains("3. Results (Markdown Table)"), "{expected}");
    }

    let escaped = form_body(&[
        ("_csrf", &csrf),
        ("action", "apply_filter"),
        ("meeting", MEETING),
        ("mode", "structured"),
        ("field_0", "<script>alert(1)</script>"),
        ("value_0", "x"),
    ]);
    let (status, _, body) = send(&router, post_form_with_jar("/webui", &escaped, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert_no_inline_assets(&html, "escaped structured error");
}

#[tokio::test]
async fn sa3_ui_upload_multipart_success_errors_auth_csrf_and_limits() {
    let fx = fixture();
    let router = fx.router();
    let workbooks_dir = fx.runtime().workbooks_dir().to_path_buf();
    let initial_entries = fs::read_dir(&workbooks_dir).expect("workbooks dir").count();
    assert_eq!(initial_entries, 0);

    let workbook = fixture_workbook();
    let fields = [("action", "upload_index"), ("meeting", MEETING)];

    // Unauthenticated upload is rejected before parsing.
    let body = multipart_body(&fields, Some(("file", "manual.xlsx", &workbook)));
    let (status, headers, response) =
        send(&router, multipart_request("/webui/upload", body, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_json_content_type(&headers, "upload unauth");
    assert!(json_body(&response)["error"]
        .as_str()
        .is_some_and(|message| message.contains("operator authentication required")));

    let mut jar = CookieJar::default();
    let csrf = login(&router, &mut jar).await;

    // Missing and wrong CSRF tokens are rejected.
    for token in [None, Some("wrong-token")] {
        let mut pairs = fields.to_vec();
        if let Some(token) = token {
            pairs.push(("_csrf", token));
        }
        let body = multipart_body(&pairs, Some(("file", "manual.xlsx", &workbook)));
        let (status, headers, response) = send(
            &router,
            multipart_request("/webui/upload", body, Some(&jar)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_json_content_type(&headers, "upload csrf");
        assert!(json_body(&response)["error"]
            .as_str()
            .is_some_and(|message| message.contains("CSRF")));
    }

    // Malformed multipart body renders an HTML error page.
    let malformed = Request::builder()
        .method("POST")
        .uri("/webui/upload")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={UPLOAD_BOUNDARY}"),
        );
    let malformed = with_jar(malformed, &jar)
        .body(Body::from("this is not multipart"))
        .expect("malformed upload request");
    let (status, headers, response) = send(&router, malformed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_security_headers(&headers, "upload malformed");
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains("Upload error:"));
    assert_no_inline_assets(&html, "upload malformed");

    // Missing file part.
    let body = multipart_body(&upload_form_fields(&csrf, MEETING), None);
    let (status, _, response) = send(
        &router,
        multipart_request("/webui/upload", body, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains("Please choose a workbook file"));

    // Invalid filename: traversal and wrong extension.
    for filename in ["../evil.xlsx", "notes.txt"] {
        let body = multipart_body(
            &upload_form_fields(&csrf, MEETING),
            Some(("file", filename, &workbook)),
        );
        let (status, _, response) = send(
            &router,
            multipart_request("/webui/upload", body, Some(&jar)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filename}");
        let html = String::from_utf8(response).expect("html");
        assert!(
            html.contains("Invalid workbook filename"),
            "{filename}: {html}"
        );
        assert!(!html.contains("<script>"));
    }

    // Invalid meeting identifier.
    let body = multipart_body(
        &upload_form_fields(&csrf, "../evil"),
        Some(("file", "manual.xlsx", &workbook)),
    );
    let (status, _, response) = send(
        &router,
        multipart_request("/webui/upload", body, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains("invalid meeting identifier"));
    assert_eq!(
        fs::read_dir(&workbooks_dir).expect("workbooks dir").count(),
        0,
        "rejected uploads must not write cache files"
    );

    // Oversize workbook part (64 MiB + 1) renders a 413 HTML error page.
    let oversize = multipart_oversize_body(&csrf, MEETING, 64 * 1024 * 1024 + 1);
    let (status, headers, response) = send(
        &router,
        multipart_request("/webui/upload", oversize, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_security_headers(&headers, "upload oversize");
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains("Upload error:"));
    assert!(html.contains("64 MiB"));
    assert_no_inline_assets(&html, "upload oversize");
    assert_eq!(
        fs::read_dir(&workbooks_dir).expect("workbooks dir").count(),
        0
    );

    // Select the meeting first, then upload a replacement workbook.
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let modified = build_xlsx(
        &HEADERS,
        &[
            vec![
                "S3-250010",
                "5.1",
                "33.328",
                "Uploaded One",
                "BSI",
                "CR",
                "Uploaded agenda",
                "Rel-18",
                "1",
                "WI9",
                "available",
            ],
            vec![
                "S3-250011",
                "5.2",
                "33.501",
                "Uploaded Two",
                "Nokia",
                "TDoc",
                "Uploaded agenda two",
                "Rel-19",
                "2",
                "WI10",
                "revised",
            ],
        ],
    );
    let body = multipart_body(
        &upload_form_fields(&csrf, MEETING),
        Some(("file", "manual.xlsx", &modified)),
    );
    let (status, headers, response) = send(
        &router,
        multipart_request("/webui/upload", body, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "upload success");
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains(
        "Uploaded workbook manual.xlsx for meeting TSGS3_125_Dallas: 2 documents loaded (manual index)"
    ));
    assert!(html.contains("<strong>Total Documents:</strong> 2"));
    assert!(html.contains("<code>manual</code>"));
    assert!(html.contains("<code>manual.xlsx</code>"));
    assert!(html.contains("<code>sa3.index.upload</code>"));
    assert_no_inline_assets(&html, "upload success");
    let selected = fx.runtime().selected_state().expect("selected state");
    assert_eq!(selected.index.rows.len(), 2);
    assert_eq!(selected.manifest.source, glue_sa3::IndexSource::Manual);
    assert_eq!(
        selected.manifest.original_filename.as_deref(),
        Some("manual.xlsx")
    );
    assert_eq!(
        fs::read(&selected.workbook_path).expect("uploaded workbook bytes"),
        modified
    );

    // Blank meeting field uses the currently selected meeting.
    let body = multipart_body(
        &upload_form_fields(&csrf, ""),
        Some(("file", "current.xlsx", &workbook)),
    );
    let (status, _, response) = send(
        &router,
        multipart_request("/webui/upload", body, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains(
        "Uploaded workbook current.xlsx for meeting TSGS3_125_Dallas: 3 documents loaded"
    ));
    assert!(html.contains("<strong>Total Documents:</strong> 3"));
    let selected = fx.runtime().selected_state().expect("selected state");
    assert_eq!(
        selected.manifest.original_filename.as_deref(),
        Some("current.xlsx")
    );

    // Invalid workbook bytes are rejected without replacing the selected cache.
    let body = multipart_body(
        &upload_form_fields(&csrf, MEETING),
        Some(("file", "bad.xlsx", b"not an xlsx workbook")),
    );
    let (status, _, response) = send(
        &router,
        multipart_request("/webui/upload", body, Some(&jar)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(response).expect("html");
    assert!(html.contains("Upload failed:"));
    assert_eq!(
        fx.runtime()
            .selected_state()
            .expect("selected state")
            .index
            .rows
            .len(),
        3
    );
}

#[tokio::test]
async fn sa3_ui_tables_preview_save_and_safe_download() {
    let fx = fixture();
    let router = fx.router();
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let mut jar = CookieJar::default();
    let csrf = login(&router, &mut jar).await;

    let table_post = |extra: Vec<(&'static str, &'static str)>| {
        let mut pairs = vec![
            ("_csrf", csrf.as_str()),
            ("meeting", MEETING),
            ("filter", ""),
        ];
        pairs.extend(extra);
        form_body(&pairs)
    };

    // All / own / others / company previews.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![("action", "build_table"), ("table_selection", "all")]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Table preview generated: 3 contributions"));
    let preview = extract_table_preview(&html);
    assert!(preview.contains("# All Contributions - TSGS3_125_Dallas"));
    assert!(preview.contains("Total contributions: 3"));
    for tdoc in ["S3-250001", "S3-250002", "S3-250003"] {
        assert!(preview.contains(tdoc));
    }

    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![("action", "build_table"), ("table_selection", "own")]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    let preview = extract_table_preview(&html);
    assert!(preview.contains("Own Contributions"));
    assert!(preview.contains("Total contributions: 2"));
    assert!(preview.contains("S3-250001"));
    assert!(preview.contains("S3-250003"));
    assert!(!preview.contains("S3-250002"));

    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![
                ("action", "build_table"),
                ("table_selection", "others"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    let preview = extract_table_preview(&html);
    assert!(preview.contains("Other Companies"));
    assert!(preview.contains("excluding BSI"));
    assert!(preview.contains("Total contributions: 1"));
    assert!(preview.contains("S3-250002"));
    assert!(!preview.contains("S3-250001"));

    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![
                ("action", "build_table"),
                ("table_selection", "company"),
                ("table_company", "Nokia"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    let preview = extract_table_preview(&html);
    assert!(preview.contains("# Nokia Contributions - TSGS3_125_Dallas"));
    assert!(preview.contains("Total contributions: 1"));
    assert!(preview.contains("S3-250002"));

    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![
                ("action", "build_table"),
                ("table_selection", "company"),
                ("table_company", ""),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Table error:"));
    assert!(html.contains("Please enter a company name"));
    assert!(!html.contains("data-sa3-table-preview"));

    // Filtered table uses the active filter rows.
    let filtered = form_body(&[
        ("_csrf", &csrf),
        ("action", "build_table"),
        ("meeting", MEETING),
        ("filter", "source=BSI"),
        ("table_selection", "all"),
    ]);
    let (_, _, body) = send(&router, post_form_with_jar("/webui", &filtered, &jar)).await;
    let html = String::from_utf8(body).expect("html");
    let preview = extract_table_preview(&html);
    assert!(preview.contains("# Filtered Contributions - TSGS3_125_Dallas"));
    assert!(preview.contains("Filter: source=BSI"));
    assert!(preview.contains("Total contributions: 2"));
    assert!(preview.contains("S3-250001"));
    assert!(!preview.contains("S3-250002"));

    // Grouping and sorting options.
    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &table_post(vec![
                ("action", "build_table"),
                ("table_selection", "all"),
                ("table_group_by", "Source"),
                ("table_sort_column", "TDoc"),
                ("table_sort_dir", "desc"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    let preview = extract_table_preview(&html);
    assert!(preview.contains("## Source: BSI"));
    assert!(preview.contains("## Source: Nokia, Ericsson"));
    let pos_3 = preview.find("S3-250003").expect("S3-250003");
    let pos_1 = preview.find("S3-250001").expect("S3-250001");
    let pos_2 = preview.find("S3-250002").expect("S3-250002");
    assert!(pos_3 < pos_1 && pos_1 < pos_2, "unexpected sort order");

    // Save requires auth+CSRF.
    let save_body = table_post(vec![
        ("action", "save_table"),
        ("table_selection", "own"),
        ("table_title", "Custom Own Table"),
    ]);
    let (status, _, _) = send(&router, post_form("/webui", &save_body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("action", "save_table"),
                ("meeting", MEETING),
                ("table_selection", "own"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, body) = send(&router, post_form_with_jar("/webui", &save_body, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Table saved: TSGS3_125_Dallas_table_"));
    assert!(html.contains("data-sa3-saved-table"));
    assert!(html.contains("Custom Own Table"));
    let preview = extract_table_preview(&html);
    assert!(preview.contains("# Custom Own Table - TSGS3_125_Dallas"));
    assert!(preview.contains("Total contributions: 2"));
    let href = extract_saved_table_href(&html);
    assert!(href.starts_with("/webui/tables/TSGS3_125_Dallas_table_"));
    let filename = href
        .strip_prefix("/webui/tables/")
        .expect("table href prefix");
    let saved_path = fx.runtime().downloads_dir().join(filename);
    assert!(saved_path.is_file(), "saved table file exists");

    // Safe download route serves the saved bytes without auth.
    let (status, headers, downloaded) = send(&router, get(&href)).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "table download");
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/markdown")));
    let downloaded = String::from_utf8(downloaded).expect("download utf8");
    assert_eq!(
        downloaded,
        fs::read_to_string(&saved_path).expect("saved table")
    );
    assert!(downloaded.contains("# Custom Own Table - TSGS3_125_Dallas"));
    assert!(downloaded.contains("Total contributions: 2"));
    assert!(!downloaded.contains("S3-250002"));

    // Traversal, absolute paths, symlinks and missing files are rejected.
    let root = fx._dir.path();
    fs::write(root.join("state").join("secret.md"), "top secret").expect("secret");
    for path in [
        "/webui/tables/..%2Fsecret.md",
        "/webui/tables/%2e%2e%2fsecret.md",
        "/webui/tables/%2Fetc%2Fpasswd",
    ] {
        let (status, _, body) = send(&router, get(path)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert!(!String::from_utf8_lossy(&body).contains("top secret"));
    }
    let (status, _, _) = send(&router, get("/webui/tables/missing.md")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let outside = root.join("outside.md");
    fs::write(&outside, "outside secret").expect("outside");
    let link = fx.runtime().downloads_dir().join("link.md");
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");
    let (status, _, body) = send(&router, get("/webui/tables/link.md")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!String::from_utf8_lossy(&body).contains("outside secret"));
    let big = fx.runtime().downloads_dir().join("big.md");
    let big_file = fs::File::create(&big).expect("big file");
    big_file
        .set_len((8 * 1024 * 1024 + 1) as u64)
        .expect("sparse big file");
    let (status, _, _) = send(&router, get("/webui/tables/big.md")).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn sa3_ui_download_selected_uses_fake_transport_and_summary() {
    let fx = fixture();
    let router = fx.router();
    let docs = format!("{BASE_PATH}/{MEETING}/Docs");
    fx.fake.set_entries(
        &docs,
        vec![
            entry("notes.txt", false),
            entry(INDEX_REMOTE, false),
            entry("S3-250001.pdf", false),
            entry("S3-250003.zip", false),
        ],
    );
    fx.fake
        .set_file(&format!("{docs}/S3-250001.pdf"), b"pdf-one");
    fx.fake
        .set_file(&format!("{docs}/S3-250003.zip"), b"zip-three");
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let mut jar = CookieJar::default();
    let csrf = login(&router, &mut jar).await;

    let download_body = form_body(&[
        ("_csrf", &csrf),
        ("action", "download_selected"),
        ("meeting", MEETING),
        ("tdoc", "S3-250001"),
        ("tdoc", "S3-250003"),
        ("tdoc", "S3-250002"),
        ("skip_unchanged", "1"),
    ]);

    // Auth and CSRF are required.
    let (status, _, _) = send(
        &router,
        post_form(
            "/webui",
            &form_body(&[
                ("action", "download_selected"),
                ("meeting", MEETING),
                ("tdoc", "S3-250001"),
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("action", "download_selected"),
                ("meeting", MEETING),
                ("tdoc", "S3-250001"),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, headers, body) =
        send(&router, post_form_with_jar("/webui", &download_body, &jar)).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "download selected");
    let html = String::from_utf8(body).expect("html");
    assert_no_inline_assets(&html, "download selected");
    assert!(html.contains("Download complete: 2 downloaded, 0 skipped, 1 missing, 0 failed"));
    assert!(html.contains("data-sa3-download-summary"));
    assert!(html.contains("S3-250001.pdf"));
    assert!(html.contains("S3-250003.zip"));
    assert!(html.contains("<span class=\"pill pill-ok\">downloaded</span>"));
    assert!(html.contains("<span class=\"pill pill-warn\">missing</span>"));
    assert!(html.contains("<code>sa3.downloads</code>"));
    let downloads = fx.runtime().downloads_dir().to_path_buf();
    assert_eq!(
        fs::read(downloads.join("S3-250001.pdf")).expect("pdf"),
        b"pdf-one"
    );
    assert_eq!(
        fs::read(downloads.join("S3-250003.zip")).expect("zip"),
        b"zip-three"
    );

    // Empty selection error.
    let (status, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &csrf),
                ("action", "download_selected"),
                ("meeting", MEETING),
            ]),
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Download error:"));
    assert!(html.contains("Please select at least one document to download"));
    assert!(!html.contains("data-sa3-download-summary"));

    // Unknown TDoc is rejected.
    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &csrf),
                ("action", "download_selected"),
                ("meeting", MEETING),
                ("tdoc", "S3-999999"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("is not in the current meeting index"));

    // Invalid skip_unchanged value is rejected.
    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &csrf),
                ("action", "download_selected"),
                ("meeting", MEETING),
                ("tdoc", "S3-250001"),
                ("skip_unchanged", "maybe"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("invalid skip_unchanged value"));

    // All-missing selection surfaces the legacy all-failed error.
    let (_, _, body) = send(
        &router,
        post_form_with_jar(
            "/webui",
            &form_body(&[
                ("_csrf", &csrf),
                ("action", "download_selected"),
                ("meeting", MEETING),
                ("tdoc", "S3-250002"),
            ]),
            &jar,
        ),
    )
    .await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("No documents could be downloaded from FTP server"));
    assert!(!html.contains("data-sa3-download-summary"));
}

#[tokio::test]
async fn sa3_ui_structured_builder_accepts_eight_rows() {
    let fx = fixture();
    let router = fx.router();
    fx.runtime()
        .select_meeting(MEETING, ts("2025-01-03T12:00:00Z"))
        .expect("select fixture meeting");
    let mut jar = CookieJar::default();
    let csrf = login(&router, &mut jar).await;

    // Conditions 0..6 match both S3-250001 and S3-250003; the eighth condition
    // (index 7) narrows to S3-250001 only, proving all eight rows are parsed.
    let rows = [
        ("spec", "33.328"),
        ("source", "BSI"),
        ("type", "CR"),
        ("release", "Rel-18"),
        ("status", "available"),
        ("agenda_desc", "Security"),
        ("agenda", "6.1"),
        ("title", "SCAS"),
    ];
    let mut pairs: Vec<(String, String)> = vec![
        ("_csrf".to_owned(), csrf.clone()),
        ("action".to_owned(), "apply_filter".to_owned()),
        ("meeting".to_owned(), MEETING.to_owned()),
        ("mode".to_owned(), "structured".to_owned()),
    ];
    for (index, (field, value)) in rows.iter().enumerate() {
        pairs.push((format!("field_{index}"), (*field).to_owned()));
        pairs.push((format!("value_{index}"), (*value).to_owned()));
        if index + 1 < rows.len() {
            pairs.push((format!("op_{index}"), "&".to_owned()));
        }
    }
    let form: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let (status, headers, body) = send(
        &router,
        post_form_with_jar("/webui", &form_body(&form), &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "eight-row structured filter");
    let html = String::from_utf8(body).expect("html");
    assert_no_inline_assets(&html, "eight-row structured filter");
    assert!(html.contains("Filter applied: 1 documents found"));
    assert!(html.contains("Filtered Documents:</strong> 1"));
    assert!(html.contains("name=\"tdoc\" value=\"S3-250001\""));
    assert!(!html.contains("name=\"tdoc\" value=\"S3-250003\""));

    let marker = "<code data-sa3-generated-filter>";
    let start = html.find(marker).expect("generated filter hook") + marker.len();
    let end = start + html[start..].find("</code>").expect("generated filter end");
    let generated = &html[start..end];
    for field in [
        "spec=",
        "source=",
        "type=",
        "release=",
        "status=",
        "agenda_desc=",
        "agenda=",
        "title=",
    ] {
        assert!(generated.contains(field), "missing {field} in {generated}");
    }
    assert_eq!(
        generated.matches(" &amp; ").count(),
        7,
        "expected seven AND separators: {generated}"
    );
}
