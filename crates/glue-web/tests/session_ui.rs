//! Offline integration tests for the Mirko session SSR UI shell, tabs,
//! lineage fallback/graph hooks, detail panel, forms, settings, export,
//! finalize, workbook upload, security and accessibility (S6-33).
//!
//! Every test builds a temporary synthetic portable meeting folder and uses an
//! injected local transport and fixed clock; no network or real data is used.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_meetings::blobs::BlobStore;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::transport::LocalMeetingTransport;
use glue_web::{build_role_app_with_session, RoleApp};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-session-ui-operator-token";
const FOLDER_PASSWORD: &str = "s3cret-meeting-folder-ui-password";
const UPDATED_PASSWORD: &str = "updated-ui-source-secret";
const MEETING_ID: &str = "SA3#900";
const FIXED_NOW: &str = "2026-10-16T12:00:00Z";
const DRAFT_269001: &str = "Inbox/Drafts/draft_S3-269001-r1.docx";
const DRAFT_BYTES: &[u8] = b"synthetic draft bytes for S6-33";
const AGENDA_FILENAME: &str = "AgendaWithTdocAllocation_2026-10-16_14h37.htm";
const EXCEL_FILENAME: &str = "S3-26_meeting_allocation.xlsx";

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FIXED_NOW)
        .expect("valid fixed timestamp")
        .with_timezone(&Utc)
}

fn fixture_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("fixtures")
        .join("mirko")
        .join(relative)
}

fn write_source_tree(source: &Path) {
    fs::create_dir_all(source.join("Inbox/Drafts")).expect("create drafts dir");
    fs::copy(
        fixture_path("agenda/agenda_synthetic.htm"),
        source.join(AGENDA_FILENAME),
    )
    .expect("copy synthetic agenda fixture");
    fs::copy(
        fixture_path("agenda/allocation_synthetic.xlsx"),
        source.join(EXCEL_FILENAME),
    )
    .expect("copy synthetic workbook fixture");
    fs::write(source.join(DRAFT_269001), DRAFT_BYTES).expect("write synthetic draft");
}

struct Fixture {
    _dir: TempDir,
    folder_root: PathBuf,
    app: RoleApp,
}

fn meeting_config(source_root: &Path) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": MEETING_ID,
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "hours": {"start": "09:00", "end": "18:00"},
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous",
            "password": FOLDER_PASSWORD
        },
        "poll": {
            "auto_sync": true,
            "meeting_interval_s": 45,
            "idle_interval_s": 600,
            "mail_interval_s": 120,
            "backoff_max_s": 900,
            "jitter": 0.2
        },
        "sync": {"lazy_drafts": true},
        "ui": {
            "default_mode": "auto",
            "bar_color": "#123456",
            "lineage_views": [{
                "id": "lineage-1",
                "label": "Lineage",
                "filters": {
                    "agenda": [],
                    "type": [],
                    "state": [],
                    "source": [],
                    "tracked": false,
                    "include_ephemeral": true,
                    "hide_withdrawn": false,
                    "hide_not_treated": false,
                    "hide_unknown": false,
                    "show_hidden": false
                }
            }],
            "active_lineage_view": "lineage-1"
        },
        "custom": {"keep": true}
    })
}

fn role_config(folder_root: &Path, internal_socket: &Path, secret_path: &Path) -> String {
    format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\ncookie_name = \"glue_session\"\n",
        folder_root.display(),
        internal_socket.display(),
        secret_path.display()
    )
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let source_root = root.join("source");
    write_source_tree(&source_root);
    let folder_root = root.join("SA3-900");
    let folder = MeetingFolder::create(&folder_root, meeting_config(&source_root))
        .expect("create portable meeting folder");
    let endpoint_id = folder.config().source.endpoint_id();
    let transport =
        Arc::new(LocalMeetingTransport::new(&source_root, &endpoint_id).expect("local transport"));
    let runtime = SessionRuntime::from_folder_with_transport(folder, transport)
        .expect("session runtime")
        .with_now(fixed_now());
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    let internal_socket = root.join("run/internal.sock");
    let config = Config::from_toml_str(&role_config(&folder_root, &internal_socket, &secret_path))
        .expect("session role config");
    let app = build_role_app_with_session(config, Some(runtime)).expect("build session app");
    let _ = &source_root;
    Fixture {
        _dir: dir,
        folder_root,
        app,
    }
}

impl Fixture {
    fn router(&self) -> &Router {
        &self.app.internal
    }

    fn folder(&self) -> MeetingFolder {
        MeetingFolder::open(&self.folder_root).expect("open meeting folder")
    }

    async fn login(&self) -> Auth {
        login(&self.app.internal).await
    }
}

#[derive(Clone, Debug)]
struct Auth {
    cookie: String,
    csrf: String,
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

fn get_request(path: &str, auth: Option<&Auth>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    builder.body(Body::empty()).expect("GET request")
}

async fn get(router: &Router, path: &str, auth: Option<&Auth>) -> (StatusCode, HeaderMap, Vec<u8>) {
    send(router, get_request(path, auth)).await
}

fn form_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn encode_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn post_form(
    router: &Router,
    path: &str,
    auth: Option<&Auth>,
    pairs: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let body = encode_pairs(pairs);
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    send(
        router,
        builder.body(Body::from(body)).expect("form request"),
    )
    .await
}

async fn post_form_csrf(
    router: &Router,
    path: &str,
    auth: &Auth,
    mut pairs: Vec<(&str, &str)>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    pairs.push(("_csrf", auth.csrf.as_str()));
    post_form(router, path, Some(auth), &pairs).await
}

async fn post_multipart(
    router: &Router,
    path: &str,
    auth: &Auth,
    fields: &[(&str, &str)],
    file: Option<(&str, &str, &[u8])>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let boundary = "----glueS633Boundary";
    let mut body: Vec<u8> = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some((name, filename, bytes)) = file {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header(header::COOKIE, auth.cookie.as_str())
        .body(Body::from(body))
        .expect("multipart request");
    send(router, request).await
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{}", body_text(body)))
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("_csrf hidden input") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn extract_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|text| text.split(';').next())
        .map(str::trim)
        .find(|pair| pair.starts_with("glue_session="))
        .map(str::to_owned)
}

async fn login(router: &Router) -> Auth {
    let (status, headers, body) = send(router, get_request("/login", None)).await;
    assert_eq!(status, StatusCode::OK, "GET /login: {}", body_text(&body));
    let csrf = extract_csrf(&body_text(&body));
    let anonymous_cookie = extract_cookie(&headers).expect("anonymous session cookie");
    let form = format!("token={OPERATOR_TOKEN}&_csrf={csrf}");
    let request = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, anonymous_cookie.as_str())
        .body(Body::from(form))
        .expect("login POST");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "login: {}", body_text(&body));
    let cookie = extract_cookie(&headers).expect("rotated session cookie");
    assert_ne!(cookie, anonymous_cookie);
    let auth = Auth {
        cookie,
        csrf: String::new(),
    };
    let (status, _, body) = get(router, "/api/session", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "/api/session: {}", body_text(&body));
    let csrf_token = json_body(&body)["csrf_token"]
        .as_str()
        .expect("csrf token")
        .to_owned();
    Auth {
        cookie: auth.cookie,
        csrf: csrf_token,
    }
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#x22;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_attr(html: &str, marker: &str, attr: &str) -> String {
    let marker_pos = html
        .find(marker)
        .unwrap_or_else(|| panic!("missing marker {marker}"));
    let tag_start = html[..marker_pos].rfind('<').expect("tag start");
    let tag_end = html[tag_start..]
        .find('>')
        .map(|offset| tag_start + offset)
        .expect("tag end");
    let tag = &html[tag_start..tag_end];
    let needle = format!("{attr}=\"");
    let attr_start = tag
        .find(&needle)
        .unwrap_or_else(|| panic!("missing attr {attr} in {tag}"))
        + needle.len();
    let attr_end = attr_start + tag[attr_start..].find('"').expect("attr end");
    html_unescape(&tag[attr_start..attr_end])
}

fn location(headers: &HeaderMap) -> String {
    headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

fn assert_ok(response: &(StatusCode, HeaderMap, Vec<u8>), label: &str) {
    assert_eq!(
        response.0,
        StatusCode::OK,
        "{label}: {}",
        body_text(&response.2)
    );
}

async fn sync_via_ui(router: &Router, auth: &Auth) -> String {
    let response = post_form_csrf(
        router,
        "/ui/sync",
        auth,
        vec![("return_tab", "lineage"), ("return_view", "lineage-1")],
    )
    .await;
    assert_eq!(
        response.0,
        StatusCode::SEE_OTHER,
        "sync: {}",
        body_text(&response.2)
    );
    let target = location(&response.1);
    assert!(target.starts_with("/?tab=lineage"), "{target}");
    assert!(target.contains("notice=Sync"), "{target}");
    target
}

fn db_conn(fixture: &Fixture) -> rusqlite::Connection {
    fixture
        .folder()
        .open_db()
        .expect("open db")
        .connect()
        .expect("connect")
}

fn draft_artifact_id(connection: &rusqlite::Connection) -> i64 {
    connection
        .query_row(
            "SELECT id FROM artifact WHERE logical_path = ?1",
            [DRAFT_269001],
            |row| row.get(0),
        )
        .expect("draft artifact id")
}

fn seed_collab(fixture: &Fixture) {
    let folder = fixture.folder();
    let body_hash = {
        let blobs = BlobStore::new(folder.blobs_dir());
        let info = blobs
            .add_bytes(b"Please review the fictional CR.\n<script>alert('mail')</script>")
            .expect("add blob");
        info.hash
    };
    let connection = db_conn(fixture);
    connection
        .execute(
            "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
            params![
                body_hash,
                b"Please review the fictional CR.\n<script>alert('mail')</script>".len() as i64
            ],
        )
        .expect("insert blob row");
    connection
        .execute(
            "INSERT INTO thread(id, root_message_id, normalized_subject) \
             VALUES (7, '<root@example.invalid>', 'CR on fictional interface')",
            [],
        )
        .expect("insert thread");
    connection
        .execute(
            "INSERT INTO email(message_id, thread_id, subject, from_addr, to_addrs, date_utc, \
             agenda_item, meeting_id, ingested_at, body_blob_hash, inference) \
             VALUES ('mail-1@example.invalid', 7, \
             '[SA3#900][S3-269001] CR on fictional interface <script>', \
             'Alice <alice@example.invalid>', 'SA3 <sa3@example.invalid>', \
             '2026-10-16T11:00:00.000000Z', '5.1', 'SA3#900', \
             '2026-10-16T11:00:00.000000Z', ?1, ?2)",
            params![
                body_hash,
                json!({"attachments": [{"filename": "cr.pdf", "size": 42}]}).to_string()
            ],
        )
        .expect("insert email");
    let email_id = connection.last_insert_rowid();
    connection
        .execute(
            "INSERT INTO email_fts(message_id, body) VALUES (?1, ?2)",
            params![
                "mail-1@example.invalid",
                "Please review the fictional CR.\n<script>alert('mail')</script>"
            ],
        )
        .expect("insert email fts");
    connection
        .execute(
            "INSERT INTO email_mention(email_id, tdoc_number, scope, confidence) \
             VALUES (?1, 'S3-269001', 'subject', 1.0)",
            params![email_id],
        )
        .expect("insert email mention");
    connection
        .execute(
            "INSERT INTO email(message_id, subject, from_addr, date_utc, agenda_item, \
             meeting_id, ingested_at) \
             VALUES ('mail-2@example.invalid', 'Agenda note without tdoc', \
             'Bob <bob@example.invalid>', '2026-10-16T10:00:00.000000Z', '5.1', \
             'SA3#900', '2026-10-16T10:00:00.000000Z')",
            [],
        )
        .expect("insert agenda mail");
    connection
        .execute(
            "INSERT INTO tdoc(tdoc_number, title, agenda_item, is_provisional, \
             first_seen_at, last_seen_at) \
             VALUES ('S3-269999', 'Provisional ghost', '5.1', 1, \
             '2026-10-16T09:00:00.000000Z', '2026-10-16T09:00:00.000000Z')",
            [],
        )
        .expect("insert provisional tdoc");
    connection
        .execute(
            "INSERT INTO artifact(kind, logical_path, filename, tdoc_number, status, \
             first_seen_at, last_seen_at, source_kind, endpoint_id) \
             VALUES ('working_draft', 'Inbox/Drafts/provisional S3-269999-r1.docx', \
             'provisional S3-269999-r1.docx', 'S3-269999', 'remote', \
             '2026-10-16T09:00:00.000000Z', '2026-10-16T09:00:00.000000Z', \
             'local', 'local')",
            [],
        )
        .expect("insert provisional artifact");
    connection
        .execute(
            "INSERT INTO assertion(subject_kind, subject_ref, predicate, object_kind, \
             object_ref, value, source, confidence, verified, active, muted, observed_at) \
             VALUES ('tdoc', 'S3-269001', 'revision_of', 'tdoc', 'S3-269999', NULL, \
             'filename', 0.5, 0, 0, 0, '2026-10-16T08:00:00.000000Z')",
            [],
        )
        .expect("insert filename hint");
}

async fn api_json(
    router: &Router,
    method: &str,
    path: &str,
    auth: &Auth,
    csrf_header: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, auth.cookie.as_str());
    if let Some(token) = csrf_header {
        builder = builder.header("x-csrf-token", token);
    }
    let payload = if let Some(value) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        value.to_string().into_bytes()
    } else {
        Vec::new()
    };
    send(
        router,
        builder.body(Body::from(payload)).expect("JSON request"),
    )
    .await
}

// ---------------------------------------------------------------------------
// 1. Authentication, shell, accessibility, graph hooks and security markers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_shell_security_accessibility_and_graph_hooks() {
    let fixture = fixture();
    let router = fixture.router();

    // Unauthenticated pages and mutations redirect to login (303).
    let (status, headers, _) = get(router, "/", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location(&headers), "/login?next=%2F");
    let (status, headers, _) = get(router, "/?tab=conflicts", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location(&headers), "/login?next=%2F%3Ftab%3Dconflicts");
    let (status, headers, _) = get(router, "/ui/export", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location(&headers).starts_with("/login?next="));
    let (status, headers, _) = post_form(router, "/ui/sync", None, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location(&headers), "/login?next=%2F");
    let (status, _, _) = get(router, "/ui/does-not-exist", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Legacy API stays independently usable and unchanged.
    let (status, _, body) = get(router, "/api/meeting", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body_text(&body).contains("operator authentication required"));
    let (status, _, body) = get(router, "/api/v1/meeting", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&body)["error"], "unauthorized");

    let auth = fixture.login().await;
    let (status, _, body) = get(router, "/api/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["id"], MEETING_ID);
    sync_via_ui(router, &auth).await;
    let (status, _, body) = get(router, "/api/v1/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["meeting"]["id"], MEETING_ID);

    // Anonymous navigation to /ui/export after login renders preview.
    let (status, headers, body) = get(router, "/ui/export", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let preview_html = body_text(&body);
    assert!(preview_html.contains("Markdown export preview"));
    assert!(preview_html.contains("/api/export/markdown?"));
    assert!(!location(&headers).contains("login"));

    // Authenticated SSR page over all tabs.
    for tab in [
        "lineage",
        "conflicts",
        "notifications",
        "log",
        "mail",
        "discovery",
        "health",
        "settings",
    ] {
        let path = format!("/?tab={tab}");
        let response = get(router, &path, Some(&auth)).await;
        assert_ok(&response, &path);
        let html = body_text(&response.2);
        assert!(
            html.contains(&format!("href=\"/?tab={tab}\" aria-current=\"page\"")),
            "active tab aria-current missing for {tab}"
        );
        for other in [
            "lineage",
            "conflicts",
            "notifications",
            "log",
            "mail",
            "discovery",
            "health",
            "settings",
        ] {
            assert!(
                html.contains(&format!("?tab={other}")),
                "tab link {other} missing on {tab}"
            );
        }
    }

    let response = get(router, "/", Some(&auth)).await;
    assert_ok(&response, "root");
    let html = body_text(&response.2);
    // Shared shell, skip link, local only assets, no inline scripts/styles/CDN.
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("<main id=\"main\""));
    assert!(html.contains("href=\"/static/app.css\""));
    assert!(html.contains("src=\"/static/app.js\""));
    assert!(!html.contains("<style"));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("<script type="));
    assert!(!html.contains("onclick="));
    assert!(!html.contains("https://"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("cdn."));
    // Deterministic local 24h time elements.
    assert!(html.contains("<time datetime=\""));
    assert!(html.contains("data-timestamp=\""));
    // Scoped table headers and captions.
    assert!(html.contains("<th scope=\"col\">"));
    assert!(html.contains("<th scope=\"row\">"));
    assert!(html.contains("<caption>"));
    // S6-34 lineage graph data hooks.
    assert!(html.contains("id=\"lineageGraph\""));
    assert!(html.contains("data-mirko-lineage"));
    assert!(html.contains("data-layout-api=\"/api/v1/lineage/layout\""));
    assert!(html.contains("data-tabs-api=\"/api/v1/lineage-views\""));
    assert!(html.contains("data-view-id=\"lineage-1\""));
    let layout_text = extract_attr(&html, "id=\"lineageGraph\"", "data-layout");
    let layout: Value = serde_json::from_str(&layout_text).expect("layout JSON hook");
    assert!(layout["width"].as_f64().is_some());
    assert!(layout["height"].as_f64().is_some());
    assert!(layout["nodes"].is_array());
    assert!(layout["edges"].is_array());
    assert!(layout["bands"].is_array());
    let tabs_text = extract_attr(&html, "id=\"lineageGraph\"", "data-tabs");
    let tabs: Value = serde_json::from_str(&tabs_text).expect("tabs JSON hook");
    assert_eq!(tabs["active_id"], "lineage-1");
    assert!(tabs["views"]
        .as_array()
        .is_some_and(|views| !views.is_empty()));
    assert_eq!(
        extract_attr(&html, "id=\"lineageGraph\"", "data-layout-api"),
        "/api/v1/lineage/layout"
    );
    assert!(html.contains("id=\"lineageFallback\""));
    assert!(html.contains("data-mirko-lineage-fallback"));
    assert!(html.contains("Tracked TDoc favourites"));
    assert!(!html.contains(OPERATOR_TOKEN));
    assert!(!html.contains(FOLDER_PASSWORD));

    // CSRF required on UI mutations (missing/wrong token => 403, no change).
    let response = post_form(
        router,
        "/ui/track",
        Some(&auth),
        &[
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("tracked", "1"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::FORBIDDEN);
    assert!(body_text(&response.2).contains("CSRF"));
    let response = post_form(
        router,
        "/ui/track",
        Some(&auth),
        &[
            ("_csrf", "wrong-token"),
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("tracked", "1"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::FORBIDDEN);
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    assert_eq!(detail["is_tracked"], false);

    // Header CSRF also works for UI form posts.
    let request = Request::builder()
        .method("POST")
        .uri("/ui/track")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, auth.cookie.as_str())
        .header("x-csrf-token", auth.csrf.as_str())
        .body(Body::from(
            "target_kind=tdoc&target_ref=S3-269001&tracked=1&return_tab=lineage",
        ))
        .expect("header csrf request");
    let (status, _, body) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{}", body_text(&body));
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    assert_eq!(detail["is_tracked"], true);

    // Malicious notice/error query parameters are escaped.
    let response = get(
        router,
        "/?notice=%3Cscript%3Ealert(1)%3C%2Fscript%3E&error=%3Cimg%20src%3Dx%20onerror%3Dalert(2)%3E",
        Some(&auth),
    )
    .await;
    assert_ok(&response, "malicious notice");
    let html = body_text(&response.2);
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)"));
    assert!(html.contains("&lt;img src=x onerror=alert(2)&gt;"));
    assert!(!html.contains("<img src=x"));

    // Oversized form body is rejected before mutation.
    let huge = "x".repeat(300 * 1024);
    let response = post_form(
        router,
        "/ui/notes",
        Some(&auth),
        &[
            ("_csrf", auth.csrf.as_str()),
            ("action", "add"),
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("body", huge.as_str()),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::PAYLOAD_TOO_LARGE);
}

// ---------------------------------------------------------------------------
// 2. Lineage filters/layout/fallback, detail/draft panel and mutations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lineage_filters_detail_draft_and_artifact_links() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    let sync_target = sync_via_ui(router, &auth).await;
    assert!(sync_target.contains("notice=Sync"));

    // Sync via UI populated TDocs, the draft and the timeline.
    let tdocs = json_body(&get(router, "/api/tdocs", Some(&auth)).await.2);
    let tdoc_rows = tdocs.as_array().expect("tdocs array");
    assert!(tdoc_rows
        .iter()
        .any(|row| row["tdoc_number"] == "S3-269001"));
    let untracked_tdoc = tdoc_rows
        .iter()
        .find(|row| row["tdoc_number"] != "S3-269001")
        .and_then(|row| row["tdoc_number"].as_str())
        .expect("another fixture tdoc")
        .to_owned();
    let draft_id = draft_artifact_id(&db_conn(&fixture));

    // Full-page graph host and no-JS fallback include nodes, edges and draft.
    let response = get(router, "/?tab=lineage", Some(&auth)).await;
    assert_ok(&response, "lineage");
    let html = body_text(&response.2);
    assert!(html.contains("href=\"/?tab=lineage&amp;tdoc=S3-269001\""));
    assert!(html.contains(&format!("href=\"/?tab=lineage&amp;draft={draft_id}\"")));
    assert!(html.contains("Lineage nodes"));
    assert!(html.contains("Lineage edges"));
    assert!(html.contains("active"));
    let full_layout: Value =
        serde_json::from_str(&extract_attr(&html, "id=\"lineageGraph\"", "data-layout"))
            .expect("layout json");
    let full_node_ids: Vec<&str> = full_layout["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect();
    assert!(full_node_ids.contains(&"S3-269001"));
    assert!(full_node_ids.contains(&format!("draft:{draft_id}").as_str()));

    // Client-side node click enhancement fetches only the detail panel.
    let response = get(router, "/ui/detail?tdoc=S3-269001", Some(&auth)).await;
    assert_ok(&response, "detail fragment");
    let detail_fragment = body_text(&response.2);
    assert!(detail_fragment.contains("class=\"card stack detail-panel\""));
    assert!(detail_fragment.contains("TDoc detail for S3-269001"));
    assert!(!detail_fragment.contains("<!doctype html>"));

    let response = get(router, "/ui/lineage?view=lineage-1", Some(&auth)).await;
    assert_ok(&response, "lineage fragment");
    let lineage_fragment = body_text(&response.2);
    assert!(lineage_fragment.contains("id=\"lineageGraph\""));
    assert!(lineage_fragment.contains("id=\"mirkoNewViewTemplate\""));
    assert!(!lineage_fragment.contains("<!doctype html>"));

    // Track via the UI detail panel form.
    let response = post_form_csrf(
        router,
        "/ui/track",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("tracked", "1"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let target = location(&response.1);
    assert!(target.starts_with("/?tab=lineage"), "{target}");
    assert!(target.contains("tdoc=S3-269001"), "{target}");
    assert!(target.contains("notice=Tracked"));
    let response = get(router, &target, Some(&auth)).await;
    assert_ok(&response, "detail after track");
    let detail_html = body_text(&response.2);
    assert!(detail_html.contains("aria-label=\"TDoc detail for S3-269001\""));
    assert!(detail_html.contains("★ Tracked"));
    assert!(detail_html.contains("Fetch missing artifacts"));
    assert!(detail_html.contains("Set status"));
    assert!(detail_html.contains("Hide node"));
    assert!(detail_html.contains("Timeline"));
    assert!(detail_html.contains("/api/artifacts/"));
    assert!(detail_html.contains(&format!("/api/v1/artifacts/{draft_id}/content")));
    assert!(detail_html.contains(&format!("/api/artifacts/{draft_id}/open")));
    assert!(detail_html.contains("open (allow-list outcome)"));

    // Filter form: tracked=1 hides the untracked TDoc; include_ephemeral=0
    // hides the draft node.
    let response = get(
        router,
        "/?tab=lineage&filter=1&tracked=1&include_ephemeral=1",
        Some(&auth),
    )
    .await;
    assert_ok(&response, "tracked filter");
    let tracked_html = body_text(&response.2);
    assert!(tracked_html.contains("S3-269001"));
    assert!(
        !tracked_html.contains(&format!("?tab=lineage&tdoc={untracked_tdoc}")),
        "untracked tdoc {untracked_tdoc} should be filtered out"
    );
    assert!(tracked_html.contains("data-selected-tdoc=\"\""));
    let filtered_layout: Value = serde_json::from_str(&extract_attr(
        &tracked_html,
        "id=\"lineageGraph\"",
        "data-layout",
    ))
    .expect("filtered layout");
    for node in filtered_layout["nodes"].as_array().expect("nodes") {
        assert_eq!(node["node"]["is_tracked"], true);
    }
    let response = get(
        router,
        "/?tab=lineage&filter=1&tracked=1&include_ephemeral=0",
        Some(&auth),
    )
    .await;
    assert_ok(&response, "draft filter");
    let no_draft_html = body_text(&response.2);
    assert!(!no_draft_html.contains(&format!("href=\"/?tab=lineage&amp;draft={draft_id}\"")));
    let no_draft_layout: Value = serde_json::from_str(&extract_attr(
        &no_draft_html,
        "id=\"lineageGraph\"",
        "data-layout",
    ))
    .expect("no draft layout");
    assert!(no_draft_layout["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["node"]["node_kind"] != "draft"));

    // Address filter and clear link work.
    let response = get(
        router,
        "/?tab=lineage&filter=1&include_ephemeral=1&agenda=5.1&type=CR",
        Some(&auth),
    )
    .await;
    assert_ok(&response, "agenda/type filter");
    let mixed_html = body_text(&response.2);
    assert!(mixed_html.contains("name=\"agenda\" value=\"5.1\" checked"));
    assert!(mixed_html.contains("name=\"type\" value=\"CR\" checked"));
    assert!(mixed_html.contains("filter=1&amp;include_ephemeral=1"));

    // View selection query and named tab link.
    let response = get(router, "/?tab=lineage&view=lineage-1", Some(&auth)).await;
    assert_ok(&response, "named view");
    let view_html = body_text(&response.2);
    assert!(view_html.contains("data-view-id=\"lineage-1\""));
    // Applying filters persists them on the lineage view even when the next
    // request comes from a plain view/node link without filter query params.
    assert!(view_html.contains("name=\"agenda\" value=\"5.1\" checked"));
    assert!(view_html.contains("name=\"type\" value=\"CR\" checked"));

    // TDoc status, note add/update/delete, hidden, assertions and fetch.
    let response = post_form_csrf(
        router,
        "/ui/status",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("status", "Support"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Status%20set%20to%20Support"));
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    assert_eq!(detail["node_status"], "Support");

    let response = post_form_csrf(
        router,
        "/ui/notes",
        &auth,
        vec![
            ("action", "add"),
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("body", "First <b>note</b> & <script>alert('note')</script>"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Note"));
    let detail_html = body_text(
        &get(router, "/?tab=lineage&tdoc=S3-269001", Some(&auth))
            .await
            .2,
    );
    assert!(detail_html.contains("&lt;script&gt;alert(&#x27;note&#x27;)&lt;/script&gt;"));
    assert!(detail_html.contains("&lt;b&gt;note&lt;/b&gt;"));
    assert!(!detail_html.contains("<script>alert('note')"));
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    let note_id = detail["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|note| {
            note["body"]
                .as_str()
                .is_some_and(|body| body.contains("First"))
        })
        .and_then(|note| note["id"].as_i64())
        .expect("note id");
    let response = post_form_csrf(
        router,
        "/ui/notes",
        &auth,
        vec![
            ("action", "update"),
            ("note_id", &note_id.to_string()),
            ("body", "Updated note body"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Note"));
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    assert!(detail["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|note| note["body"] == "Updated note body"));

    // Blank note validation redirects with error notice, not a mutation.
    let response = post_form_csrf(
        router,
        "/ui/notes",
        &auth,
        vec![
            ("action", "add"),
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("body", "   "),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));

    let response = post_form_csrf(
        router,
        "/ui/notes",
        &auth,
        vec![
            ("action", "delete"),
            ("note_id", &note_id.to_string()),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Note"));

    let response = post_form_csrf(
        router,
        "/ui/hidden",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("hidden", "1"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let response = get(router, "/?tab=lineage&tdoc=S3-269001", Some(&auth)).await;
    assert_ok(&response, "hidden tdoc");
    let hidden_html = body_text(&response.2);
    assert!(hidden_html.contains("hidden"));
    assert!(hidden_html.contains("Show node"));
    let response = post_form_csrf(
        router,
        "/ui/hidden",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("hidden", "0"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);

    // Manual assertion/link form.
    let target_tdoc = untracked_tdoc.clone();
    let response = post_form_csrf(
        router,
        "/ui/assertions",
        &auth,
        vec![
            ("subject_ref", "S3-269001"),
            ("predicate", "revision_of"),
            ("object_ref", target_tdoc.as_str()),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Assertion"));
    let response = get(router, "/?tab=lineage&tdoc=S3-269001", Some(&auth)).await;
    assert_ok(&response, "tdoc with assertion");
    let assertion_html = body_text(&response.2);
    assert!(assertion_html.contains("revision_of"));
    assert!(assertion_html.contains(&target_tdoc));

    // Fetch artifacts via the UI form, then verify download/stream/open links.
    let response = post_form_csrf(
        router,
        "/ui/fetch",
        &auth,
        vec![
            ("tdoc_number", "S3-269001"),
            ("return_tab", "lineage"),
            ("return_tdoc", "S3-269001"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(
        location(&response.1).contains("notice=Fetched"),
        "{}",
        location(&response.1)
    );
    let (status, headers, body) =
        get(router, &format!("/api/artifacts/{draft_id}"), Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, DRAFT_BYTES);
    assert!(headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("draft_S3-269001-r1.docx")));
    let (status, _, body) = get(
        router,
        &format!("/api/v1/artifacts/{draft_id}/content"),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, DRAFT_BYTES);
    let (status, _, body) = get(
        router,
        &format!("/api/artifacts/{draft_id}/open"),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let open_payload = json_body(&body);
    assert_eq!(open_payload["artifact_id"], draft_id);
    assert!(open_payload["status"].is_string());

    // Draft detail panel and note mutation.
    let response = get(
        router,
        &format!("/?tab=lineage&draft={draft_id}"),
        Some(&auth),
    )
    .await;
    assert_ok(&response, "draft detail");
    let draft_html = body_text(&response.2);
    assert!(draft_html.contains("aria-label=\"Draft detail for draft_S3-269001-r1.docx\""));
    assert!(draft_html.contains("Open parent TDoc S3-269001"));
    assert!(draft_html.contains("working draft"));
    assert!(draft_html.contains(&format!("/api/artifacts/{draft_id}")));
    assert!(draft_html.contains("value=\"draft\""));
    let response = post_form_csrf(
        router,
        "/ui/notes",
        &auth,
        vec![
            ("action", "add"),
            ("target_kind", "draft"),
            ("target_ref", &draft_id.to_string()),
            ("body", "Draft review note"),
            ("return_tab", "lineage"),
            ("return_draft", &draft_id.to_string()),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let target = location(&response.1);
    assert!(target.contains(&format!("draft={draft_id}")), "{target}");
    let draft_detail = json_body(
        &get(router, &format!("/api/drafts/{draft_id}"), Some(&auth))
            .await
            .2,
    );
    assert!(draft_detail["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|note| note["body"] == "Draft review note"));
    let response = post_form_csrf(
        router,
        "/ui/status",
        &auth,
        vec![
            ("target_kind", "draft"),
            ("target_ref", &draft_id.to_string()),
            ("status", "Clarify"),
            ("return_tab", "lineage"),
            ("return_draft", &draft_id.to_string()),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let draft_html = body_text(
        &get(
            router,
            &format!("/?tab=lineage&draft={draft_id}"),
            Some(&auth),
        )
        .await
        .2,
    );
    assert!(draft_html.contains("status: Clarify"));
    assert!(draft_html.contains("Draft review note"));

    // Missing TDoc/draft/mail query items render an error notice, not a 500.
    let response = get(router, "/?tab=lineage&tdoc=S3-000000", Some(&auth)).await;
    assert_ok(&response, "missing tdoc");
    assert!(body_text(&response.2).contains("TDoc not found"));
    let response = get(router, "/?tab=lineage&draft=not-a-number", Some(&auth)).await;
    assert_ok(&response, "bad draft id");
    assert!(body_text(&response.2).contains("Invalid draft id"));
    let response = get(router, "/?tab=mail&mail=999999", Some(&auth)).await;
    assert_ok(&response, "missing mail");
    assert!(body_text(&response.2).contains("Mail not found"));
}

// ---------------------------------------------------------------------------
// 3. Conflicts, notifications, log, mail viewer, discovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn conflicts_notifications_log_mail_and_discovery_tabs() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_via_ui(router, &auth).await;
    seed_collab(&fixture);
    // Track S3-269001 through UI, then add a conflicting user decision and a
    // lineage edge so notifications are derived deterministically.
    let response = post_form_csrf(
        router,
        "/ui/track",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269001"),
            ("tracked", "1"),
            ("return_tab", "lineage"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/assertions",
        &auth,
        Some(&auth.csrf),
        Some(&json!({
            "subject_ref": "S3-269002",
            "predicate": "decision",
            "value": "Revised",
            "detail": "fictional manual read"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let add_result = json_body(&body);
    let conflict_id = add_result["conflict"]["id"].as_i64().expect("conflict id");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/assertions",
        &auth,
        Some(&auth.csrf),
        Some(&json!({
            "subject_ref": "S3-269001",
            "predicate": "revision_of",
            "object_kind": "tdoc",
            "object_ref": "S3-269999"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));

    // Conflicts tab: open list, assertions HTML vs user, resolve form fields.
    let response = get(router, "/?tab=conflicts", Some(&auth)).await;
    assert_ok(&response, "conflicts tab");
    let conflict_html = body_text(&response.2);
    assert!(conflict_html.contains("Conflicts"));
    assert!(conflict_html.contains("S3-269002"));
    assert!(conflict_html.contains("html"));
    assert!(conflict_html.contains("user"));
    assert!(conflict_html.contains(&format!("action=\"/ui/conflicts/{conflict_id}/resolve\"")));
    assert!(conflict_html.contains("value=\"accept_html\""));
    assert!(conflict_html.contains("value=\"keep_mine\""));
    assert!(conflict_html.contains("value=\"repair\""));
    assert!(conflict_html.contains("name=\"note\""));
    assert!(conflict_html.contains("name=\"detail\""));
    assert!(conflict_html.contains("name=\"object_ref\""));
    assert!(conflict_html.contains("id=\"conflict-status\""));
    assert!(conflict_html.contains("<option value=\"resolved\""));
    let response = get(router, "/?tab=conflicts&status=resolved", Some(&auth)).await;
    assert_ok(&response, "resolved conflicts tab");
    assert!(body_text(&response.2).contains("No resolved conflicts"));

    // Resolve via UI form; redirect back to conflicts tab with notice.
    let response = post_form_csrf(
        router,
        &format!("/ui/conflicts/{conflict_id}/resolve"),
        &auth,
        vec![
            ("resolution", "keep_mine"),
            ("note", "Keep the user decision"),
            ("return_tab", "conflicts"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).starts_with("/?tab=conflicts"));
    assert!(location(&response.1).contains("notice=Conflict"));
    let resolved_html = body_text(
        &get(router, "/?tab=conflicts&status=resolved", Some(&auth))
            .await
            .2,
    );
    assert!(resolved_html.contains("S3-269002"));
    assert!(resolved_html.contains("resolved"));
    assert!(resolved_html.contains("Keep the user decision"));

    // Validate conflict resolution input errors redirect with error notice.
    let response = post_form_csrf(
        router,
        &format!("/ui/conflicts/{conflict_id}/resolve"),
        &auth,
        vec![("resolution", "keep_mine"), ("return_tab", "conflicts")],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));
    let response = post_form_csrf(
        router,
        "/ui/conflicts/999999/resolve",
        &auth,
        vec![("resolution", "repair"), ("return_tab", "conflicts")],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));

    // Notifications tab: derived item visible, mark seen via bulk form.
    let api_notifications = json_body(&get(router, "/api/v1/notifications", Some(&auth)).await.2);
    let first_ref = api_notifications
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item["ref"].as_str())
        .map(str::to_owned);
    let response = get(router, "/?tab=notifications", Some(&auth)).await;
    assert_ok(&response, "notifications tab");
    let notification_html = body_text(&response.2);
    assert!(notification_html.contains("Notifications"));
    assert!(notification_html.contains("action=\"/ui/notifications/seen\""));
    if let Some(reference) = first_ref.as_deref() {
        assert!(
            notification_html.contains(reference),
            "notification ref {reference} missing"
        );
        let response = post_form_csrf(
            router,
            "/ui/notifications/seen",
            &auth,
            vec![("ref", reference), ("return_tab", "notifications")],
        )
        .await;
        assert_eq!(response.0, StatusCode::SEE_OTHER);
        assert!(location(&response.1).contains("notice=Marked"));
        let api_notifications =
            json_body(&get(router, "/api/v1/notifications", Some(&auth)).await.2);
        let item = api_notifications
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["ref"] == reference)
            .expect("marked notification");
        assert_eq!(item["seen"], true);
    }
    let response = post_form_csrf(
        router,
        "/ui/notifications/seen",
        &auth,
        vec![("return_tab", "notifications")],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));

    // Log tab: user actions and resettled labels plus operation listing.
    let response = get(router, "/?tab=log", Some(&auth)).await;
    assert_ok(&response, "log tab");
    let log_html = body_text(&response.2);
    assert!(log_html.contains("Log"));
    assert!(log_html.contains("track"));
    assert!(log_html.contains("conflict resolved"));
    assert!(log_html.contains("Recent session operations"));
    assert!(log_html.contains("S3-269001"));

    // Mail tab: search form/list, selected detail body/thread/mentions/attachments.
    let mail_list = json_body(&get(router, "/api/v1/mail", Some(&auth)).await.2);
    let mail_one = mail_list
        .as_array()
        .unwrap()
        .iter()
        .find(|mail| {
            mail["subject"]
                .as_str()
                .is_some_and(|s| s.contains("CR on fictional"))
        })
        .expect("seeded CR mail");
    let mail_one_id = mail_one["id"].as_i64().expect("mail id");
    let mail_two = mail_list
        .as_array()
        .unwrap()
        .iter()
        .find(|mail| mail["subject"] == "Agenda note without tdoc")
        .expect("agenda mail");
    let mail_two_id = mail_two["id"].as_i64().expect("mail id");
    let response = get(router, "/?tab=mail", Some(&auth)).await;
    assert_ok(&response, "mail tab");
    let mail_html = body_text(&response.2);
    assert!(mail_html.contains("CR on fictional interface"));
    assert!(mail_html.contains("Agenda note without tdoc"));
    assert!(!mail_html.contains("<script>alert('mail')"));
    assert!(mail_html.contains("&lt;script&gt;"));
    assert!(mail_html.contains("Search Mail"));

    let response = get(
        router,
        &format!("/?tab=mail&mail={mail_one_id}"),
        Some(&auth),
    )
    .await;
    assert_ok(&response, "mail detail");
    let detail_html = body_text(&response.2);
    assert!(detail_html.contains("aria-label=\"Mail detail\""));
    assert!(detail_html.contains("Please review the fictional CR."));
    assert!(detail_html.contains("&lt;script&gt;alert(&#x27;mail&#x27;)&lt;/script&gt;"));
    assert!(!detail_html.contains("<script>alert('mail')"));
    assert!(detail_html.contains("cr.pdf"));
    assert!(detail_html.contains("Thread ID"));
    assert!(detail_html.contains("&lt;root@example.invalid&gt;"));
    assert!(detail_html.contains("a href=\"/?tab=lineage&amp;tdoc=S3-269001\""));
    assert!(detail_html.contains("subject"));
    assert!(detail_html.contains("selected"));

    // Search uses FTS text and keeps no-JS form values.
    let response = get(router, "/?tab=mail&q=review", Some(&auth)).await;
    assert_ok(&response, "mail search");
    let search_html = body_text(&response.2);
    assert!(search_html.contains("CR on fictional interface"));
    assert!(!search_html.contains("Agenda note without tdoc"));
    assert!(search_html.contains("value=\"review\""));
    let response = get(router, "/?tab=mail&mail_tdoc=S3-269001", Some(&auth)).await;
    assert_ok(&response, "mail tdoc filter");
    let filtered_mail_html = body_text(&response.2);
    assert!(filtered_mail_html.contains("CR on fictional interface"));
    assert!(!filtered_mail_html.contains("Agenda note without tdoc"));

    // Discovery tab: provisional TDoc, filename hint and agenda-only mail.
    let response = get(router, "/?tab=discovery", Some(&auth)).await;
    assert_ok(&response, "discovery tab");
    let discovery_html = body_text(&response.2);
    assert!(discovery_html.contains("S3-269999"));
    assert!(discovery_html.contains("provisional_tdoc"));
    assert!(discovery_html.contains("filename_hint"));
    assert!(discovery_html.contains("agenda_mail"));
    assert!(discovery_html.contains("Agenda note without tdoc"));
    assert!(discovery_html.contains("action=\"/ui/promote\""));
    assert!(discovery_html.contains(&format!("href=\"/?tab=mail&amp;mail={mail_two_id}\"")));
    assert!(discovery_html.contains("S3-269999 (provisional)"));
    assert!(discovery_html.contains("provisional S3-269999-r1.docx"));
    let hint_assertion_id: i64 = db_conn(&fixture)
        .query_row(
            "SELECT id FROM assertion WHERE source = 'filename' AND active = 0 LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("filename hint assertion id");
    let hint_ref = hint_assertion_id.to_string();
    let response = post_form_csrf(
        router,
        "/ui/promote",
        &auth,
        vec![
            ("kind", "filename_hint"),
            ("ref", hint_ref.as_str()),
            ("assertion_id", hint_ref.as_str()),
            ("return_tab", "discovery"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(
        location(&response.1).contains("notice=Promoted"),
        "{}",
        location(&response.1)
    );
    let response = post_form_csrf(
        router,
        "/ui/track",
        &auth,
        vec![
            ("target_kind", "tdoc"),
            ("target_ref", "S3-269999"),
            ("tracked", "1"),
            ("return_tab", "discovery"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(
        location(&response.1).contains("notice=Tracked%20S3-269999"),
        "{}",
        location(&response.1)
    );
    let detail = json_body(&get(router, "/api/tdocs/S3-269999", Some(&auth)).await.2);
    assert_eq!(detail["is_tracked"], true);
}

// ---------------------------------------------------------------------------
// 4. Settings, lineage views, export preview/download, finalize, uploads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_lineage_views_export_finalize_and_excel_upload() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_via_ui(router, &auth).await;

    // Settings page is redacted and complete.
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_ok(&response, "settings tab");
    let html = body_text(&response.2);
    assert!(html.contains("Meeting settings"));
    assert!(html.contains("name=\"full_form\" value=\"1\""));
    assert!(html.contains("name=\"password_mode\""));
    assert!(html.contains("value=\"keep\" selected"));
    assert!(html.contains("value=\"set\""));
    assert!(html.contains("value=\"set_env\""));
    assert!(html.contains("value=\"clear\""));
    assert!(html.contains("literal password configured"));
    assert!(html.contains("id=\"source-password\""));
    assert!(!html.contains(FOLDER_PASSWORD));
    assert!(!html.contains(OPERATOR_TOKEN));
    assert!(!html.contains("value=\"s3cret"));
    assert!(html.contains("Upload and parse workbook"));
    assert!(html.contains("data-mirko-notifications-settings"));
    assert!(html.contains("data-mirko-notifications-toggle"));
    assert!(html.contains("data-mirko-notifications-test"));
    assert!(html.contains("Send test notification"));
    assert!(html.contains("action=\"/ui/import/excel\""));
    assert!(html.contains("enctype=\"multipart/form-data\""));
    assert!(html.contains("action=\"/ui/export\""));
    assert!(html.contains("action=\"/ui/finalize\""));
    assert!(html.contains("action=\"/ui/lineage-views\""));

    // Partial settings form post updates fields and supports password modes.
    let response = post_form_csrf(
        router,
        "/ui/settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("meeting_title", "SA3#900 UI Renamed"),
            ("meeting_timezone", "UTC"),
            ("source_host", "ui.example.invalid"),
            ("source_port", ""),
            ("source_username", ""),
            ("source_tls", "explicit"),
            ("password_mode", "set_env"),
            ("password_env", "UI_SOURCE_ENV"),
            ("meeting_tags", "SA3#900, SA3#901"),
            ("meeting_interval_s", "30"),
            ("idle_interval_s", "300"),
            ("auto_sync", "1"),
            ("lazy_drafts", "0"),
            ("default_mode", "lineage"),
            ("bar_color", "#2457c5"),
        ],
    )
    .await;
    assert_eq!(
        response.0,
        StatusCode::SEE_OTHER,
        "{}",
        body_text(&response.2)
    );
    assert!(location(&response.1).contains("notice=Settings%20saved"));
    let response = get(router, "/?tab=settings&notice=Settings+saved", Some(&auth)).await;
    assert_ok(&response, "settings after save");
    let saved_html = body_text(&response.2);
    assert!(saved_html.contains("SA3#900 UI Renamed"));
    assert!(saved_html.contains("ui.example.invalid"));
    assert!(saved_html.contains("password_env configured"));
    assert!(!saved_html.contains("UI_SOURCE_ENV"));
    assert!(!saved_html.contains("UI_SOURCE_ENV\""));
    assert!(!saved_html.contains(FOLDER_PASSWORD));
    assert!(saved_html.contains("value=\"SA3#900, SA3#901\""));
    assert!(!saved_html.contains("Mail analysis"));
    assert!(saved_html.contains("value=\"30\""));
    assert!(saved_html.contains("value=\"lineage\""));
    assert!(saved_html.contains("value=\"#2457c5\""));
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["meeting"]["title"], "SA3#900 UI Renamed");
    assert_eq!(settings["source"]["host"], "ui.example.invalid");
    assert_eq!(settings["source"]["password_configured"], false);
    assert_eq!(settings["source"]["password_env_configured"], true);
    assert_eq!(settings["sync"]["lazy_drafts"], false);
    assert_eq!(settings["poll"]["meeting_interval_s"], 30);
    assert_eq!(settings["meeting_tags"], json!(["SA3#900", "SA3#901"]));
    assert_eq!(settings["ui"]["default_mode"], "lineage");

    // Literal password set/clear never leaks into HTML or responses.
    let response = post_form_csrf(
        router,
        "/ui/settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("password_mode", "set"),
            ("password", UPDATED_PASSWORD),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(!body_text(&response.2).contains(UPDATED_PASSWORD));
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_ok(&response, "settings literal password");
    let literal_html = body_text(&response.2);
    assert!(literal_html.contains("literal password configured"));
    assert!(!literal_html.contains(UPDATED_PASSWORD));
    let response = post_form_csrf(
        router,
        "/ui/settings",
        &auth,
        vec![("return_tab", "settings"), ("password_mode", "clear")],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["source"]["credential_configured"], false);

    // Invalid settings redirect with error notice and do not change config.
    let response = post_form_csrf(
        router,
        "/ui/settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("meeting_title", "Should Not Persist"),
            ("source_host", "bad host"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let error_target = location(&response.1);
    assert!(error_target.contains("error="), "{error_target}");
    let response = get(router, &error_target, Some(&auth)).await;
    assert_ok(&response, "settings error notice");
    let error_html = body_text(&response.2);
    assert!(error_html.contains("role=\"alert\""));
    assert!(error_html.contains("source.host"));
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["meeting"]["title"], "SA3#900 UI Renamed");

    // Lineage view create/update/select/delete and duplicate error.
    let response = post_form_csrf(
        router,
        "/ui/lineage-views",
        &auth,
        vec![
            ("action", "create"),
            ("view_id", "ui-view"),
            ("label", "UI View"),
            ("agenda", "5.1"),
            ("include_ephemeral", "1"),
            ("tracked", "1"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Lineage%20views%20saved"));
    let response = get(router, "/?tab=lineage&view=ui-view", Some(&auth)).await;
    assert_ok(&response, "created view");
    let view_html = body_text(&response.2);
    assert!(view_html.contains("UI View"));
    assert!(view_html.contains("name=\"tracked\" value=\"1\" checked"));
    assert!(view_html.contains("name=\"agenda\" value=\"5.1\" checked"));
    // Duplicate create fails with notice.
    let response = post_form_csrf(
        router,
        "/ui/lineage-views",
        &auth,
        vec![
            ("action", "create"),
            ("view_id", "ui-view"),
            ("label", "Duplicate"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));
    // Update filters and label.
    let response = post_form_csrf(
        router,
        "/ui/lineage-views",
        &auth,
        vec![
            ("action", "update"),
            ("view_id", "ui-view"),
            ("label", "Renamed UI View"),
            ("state", "withdrawn"),
            ("include_ephemeral", "1"),
            ("hide_withdrawn", "1"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Lineage%20views%20saved"));
    let response = get(router, "/?tab=lineage&view=ui-view", Some(&auth)).await;
    assert_ok(&response, "updated view");
    let updated_view_html = body_text(&response.2);
    assert!(updated_view_html.contains("Renamed UI View"));
    assert!(updated_view_html.contains("name=\"state\" value=\"withdrawn\" checked"));
    assert!(updated_view_html.contains("name=\"hide_withdrawn\" value=\"1\" checked"));
    assert!(!updated_view_html.contains("name=\"tracked\" value=\"1\" checked"));
    // Select view.
    let response = post_form_csrf(
        router,
        "/ui/lineage-views",
        &auth,
        vec![
            ("action", "select"),
            ("view_id", "ui-view"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["ui"]["active_lineage_view"], "ui-view");
    // Delete view.
    let response = post_form_csrf(
        router,
        "/ui/lineage-views",
        &auth,
        vec![
            ("action", "delete"),
            ("view_id", "ui-view"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("notice=Lineage%20views%20saved"));
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_ok(&response, "settings after view delete");
    assert!(!body_text(&response.2).contains("Renamed UI View"));

    // Export preview form (POST with CSRF), page download link, direct download.
    let export_fields = vec![
        ("export_form", "1"),
        ("scope", "all"),
        ("include_lineage", "1"),
        ("include_timeline", "1"),
        ("include_artifacts", "1"),
        ("include_notes", "1"),
        ("include_meeting_notes", "1"),
        ("include_state", "1"),
        ("_csrf", auth.csrf.as_str()),
    ];
    let response = post_form(router, "/ui/export", Some(&auth), &export_fields).await;
    assert_ok(&response, "export preview");
    let preview_html = body_text(&response.2);
    assert!(preview_html.contains("Markdown export preview"));
    assert!(preview_html.contains("all TDocs"));
    assert!(preview_html.contains("S3-269001"));
    assert!(preview_html.contains("include mail=false") || !preview_html.contains("include mail"));
    let download_url = extract_href(&preview_html, "Download Markdown");
    assert!(
        download_url.starts_with("/api/export/markdown?tracked_only=0"),
        "{download_url}"
    );
    assert!(download_url.contains("include_lineage=1"));
    assert!(download_url.contains("include_mail=0"));
    let response = get(router, &download_url, Some(&auth)).await;
    assert_ok(&response, "export download link");
    assert_eq!(
        response
            .1
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/markdown; charset=utf-8")
    );
    assert!(body_text(&response.2).contains("S3-269001"));
    assert!(body_text(&response.2).contains("S3-269002"));

    // Export POST direct download attachment.
    let mut download_fields = export_fields.clone();
    download_fields.retain(|(key, _)| *key != "_csrf");
    download_fields.push(("download", "1"));
    download_fields.push(("_csrf", auth.csrf.as_str()));
    let response = post_form(router, "/ui/export", Some(&auth), &download_fields).await;
    assert_ok(&response, "export download POST");
    assert_eq!(
        response
            .1
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"mirko-export.md\"")
    );
    assert!(body_text(&response.2).contains("S3-269001"));
    // Export POST without CSRF is 403.
    let response = post_form(
        router,
        "/ui/export",
        Some(&auth),
        &[("scope", "all"), ("export_form", "1")],
    )
    .await;
    assert_eq!(response.0, StatusCode::FORBIDDEN);

    // Finalize form.
    let response = post_form_csrf(
        router,
        "/ui/finalize",
        &auth,
        vec![
            ("finalize_form", "1"),
            ("include_mail", "1"),
            ("mirror", "1"),
            ("return_tab", "settings"),
        ],
    )
    .await;
    assert_eq!(
        response.0,
        StatusCode::SEE_OTHER,
        "{}",
        body_text(&response.2)
    );
    let finalize_target = location(&response.1);
    assert!(
        finalize_target.contains("notice=Finalized"),
        "{finalize_target}"
    );
    let response = get(router, &finalize_target, Some(&auth)).await;
    assert_ok(&response, "finalized settings");
    let finalized_html = body_text(&response.2);
    assert!(finalized_html.contains("Finalized: yes"));
    assert!(finalized_html.contains("exports/mirko-"));
    let status = json_body(&get(router, "/api/v1/status", Some(&auth)).await.2);
    assert_eq!(status["finalized"], true);
    assert!(status["export_path"]
        .as_str()
        .is_some_and(|path| path.starts_with("exports/mirko-")));

    // Workbook upload (multipart) success and validation errors.
    let workbook = fs::read(fixture_path("agenda/allocation_synthetic.xlsx")).expect("workbook");
    let response = post_multipart(
        router,
        "/ui/import/excel",
        &auth,
        &[
            ("_csrf", auth.csrf.as_str()),
            ("return_tab", "settings"),
            ("force", "1"),
        ],
        Some(("file", "UI_Workbook.xlsx", &workbook)),
    )
    .await;
    assert_eq!(
        response.0,
        StatusCode::SEE_OTHER,
        "{}",
        body_text(&response.2)
    );
    let upload_target = location(&response.1);
    assert!(upload_target.contains("notice=Workbook"), "{upload_target}");
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["paths"]["excel"], "UI_Workbook.xlsx");
    assert_eq!(
        fs::read(fixture.folder_root.join("imports/UI_Workbook.xlsx")).expect("saved workbook"),
        workbook
    );
    let response = get(router, &upload_target, Some(&auth)).await;
    assert_ok(&response, "settings after workbook");
    assert!(body_text(&response.2).contains("UI_Workbook.xlsx"));

    // Missing file, bad extension, unsupported multipart content-type, CSRF.
    let response = post_multipart(
        router,
        "/ui/import/excel",
        &auth,
        &[("_csrf", auth.csrf.as_str()), ("return_tab", "settings")],
        None,
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));
    let response = post_multipart(
        router,
        "/ui/import/excel",
        &auth,
        &[("_csrf", auth.csrf.as_str()), ("return_tab", "settings")],
        Some(("file", "notes.txt", &workbook)),
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    assert!(location(&response.1).contains("error="));
    let response = post_form(
        router,
        "/ui/import/excel",
        Some(&auth),
        &[("_csrf", auth.csrf.as_str())],
    )
    .await;
    assert_eq!(response.0, StatusCode::BAD_REQUEST);
    let response = post_multipart(
        router,
        "/ui/import/excel",
        &auth,
        &[("return_tab", "settings")],
        Some(("file", "NoCsrf.xlsx", &workbook)),
    )
    .await;
    assert_eq!(response.0, StatusCode::FORBIDDEN);
}

fn extract_href(html: &str, link_text: &str) -> String {
    let text_pos = html
        .find(link_text)
        .unwrap_or_else(|| panic!("missing link text {link_text}"));
    let tag_start = html[..text_pos]
        .rfind("<a ")
        .unwrap_or_else(|| panic!("missing anchor for {link_text}"));
    let tag_end = tag_start + html[tag_start..].find('>').expect("anchor end");
    let tag = &html[tag_start..tag_end];
    let href_start = tag.find("href=\"").expect("href") + 6;
    let href_end = href_start + tag[href_start..].find('"').expect("href end");
    html_unescape(&tag[href_start..href_end])
}

// ---------------------------------------------------------------------------
// 5. Escaping of seeded hostile database content + legacy API coexistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hostile_content_escaping_and_legacy_api_still_work() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_via_ui(router, &auth).await;

    let connection = db_conn(&fixture);
    connection
        .execute(
            "UPDATE tdoc SET title = ?1, topic = ?2 WHERE tdoc_number = 'S3-269001'",
            params![
                "<script>alert('title')</script>\" onmouseover=\"alert(3)",
                "<img src=x onerror=alert('topic')>"
            ],
        )
        .expect("hostile title");
    connection
        .execute(
            "INSERT INTO note(target_kind, target_ref, body, author, source, created_at, updated_at) \
             VALUES ('tdoc', 'S3-269001', ?1, ?2, 'user', \
             '2026-10-16T12:01:00.000000Z', '2026-10-16T12:01:00.000000Z')",
            params![
                "<script>alert('note')</script>",
                "<b onmouseover=alert('author')>Mallory</b>"
            ],
        )
        .expect("hostile note");

    let response = get(router, "/?tab=lineage&tdoc=S3-269001", Some(&auth)).await;
    assert_ok(&response, "hostile detail");
    let html = body_text(&response.2);
    assert!(!html.contains("<script>alert('title')</script>"));
    assert!(html.contains("&lt;script&gt;alert(&#x27;title&#x27;)&lt;/script&gt;"));
    assert!(!html.contains("\" onmouseover=\"alert(3)"));
    assert!(html.contains("&quot; onmouseover=&quot;alert(3)"));
    assert!(!html.contains("<img src=x onerror"));
    assert!(html.contains("&lt;img src=x onerror=alert(&#x27;topic&#x27;)&gt;"));
    assert!(!html.contains("<script>alert('note')"));
    assert!(html.contains("&lt;script&gt;alert(&#x27;note&#x27;)&lt;/script&gt;"));
    assert!(!html.contains("<b onmouseover"));
    assert!(html.contains("&lt;b onmouseover=alert(&#x27;author&#x27;)&gt;Mallory&lt;/b&gt;"));
    // The layout JSON attribute remains valid JSON after escaping.
    let layout: Value =
        serde_json::from_str(&extract_attr(&html, "id=\"lineageGraph\"", "data-layout"))
            .expect("layout json with hostile title");
    let node = layout["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "S3-269001")
        .expect("node");
    assert!(node["node"]["title"]
        .as_str()
        .is_some_and(|title| title.contains("<script>")));

    // Legacy and typed APIs remain fully usable alongside the SSR UI.
    let (status, _, body) = get(router, "/api/tdocs?tracked=false", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(json_body(&body).is_array());
    let (status, _, body) = get(router, "/api/lineage?include_drafts=true", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(json_body(&body)["nodes"].is_array());
    let (status, headers, body) = get(router, "/api/v1/lineage/layout", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert!(json_body(&body)["nodes"].is_array());
    let (status, _, body) = get(router, "/api/v1/lineage-views", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["active_id"], "lineage-1");
    let (status, _, body) = get(router, "/api/v1/openapi.json", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(json_body(&body)["paths"].is_object());

    // Extra line-check: model default filter/empty-state rendering.
    let response = get(
        router,
        "/?tab=lineage&filter=1&include_ephemeral=1&state=does-not-exist",
        Some(&auth),
    )
    .await;
    assert_ok(&response, "empty filter");
    let empty_html = body_text(&response.2);
    assert!(empty_html.contains("No nodes match"));
    let empty_layout: Value =
        serde_json::from_str(&extract_attr(&empty_html, "id=\"lineageGraph\"", "data-layout"))
            .expect("empty filter layout");
    assert_eq!(empty_layout["nodes"].as_array().map(Vec::len), Some(0));
}
