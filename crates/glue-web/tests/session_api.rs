//! Offline integration tests for the typed Mirko session `/api/v1` API and
//! deterministic OpenAPI document (S6-30).
//!
//! Every test builds temporary synthetic portable meeting folders, a synthetic
//! local source tree and injected runtime/auth (no network, no real data).
//! Covers auth/CSRF, every read/mutation route, typed errors, lineage filters
//! and layout, artifact metadata/stream/range/open, SSE envelopes, OpenAPI
//! determinism/schema assertions and legacy `/api/...` compatibility.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::{Config, ListenerSpec};
use glue_core::lock::ResourceLock;
use glue_meetings::blobs::BlobStore;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::transport::LocalMeetingTransport;
use glue_web::listener::bind_listener;
use glue_web::{build_role_app_with_session, RoleApp};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-session-test-operator-token";
const FOLDER_PASSWORD: &str = "s3cret-meeting-folder-password";
const UPDATED_PASSWORD: &str = "updated-session-source-secret";
const MEETING_ID: &str = "SA3#900";
const FIXED_NOW: &str = "2026-10-16T12:00:00Z";
const DRAFT_269001: &str = "Inbox/Drafts/draft_S3-269001-r1.docx";
const DRAFT_BYTES: &[u8] = b"synthetic draft bytes for S6-30";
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
    root: PathBuf,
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
        "ui": {"bar_color": "#123456"},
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
    Fixture {
        _dir: dir,
        root,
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

async fn api_json(
    router: &Router,
    method: &str,
    path: &str,
    auth: Option<&Auth>,
    csrf_header: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    if let Some(token) = csrf_header {
        builder = builder.header("x-csrf-token", token);
    }
    let payload = if let Some(value) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        value.to_string().into_bytes()
    } else {
        Vec::new()
    };
    let request = builder.body(Body::from(payload)).expect("JSON request");
    send(router, request).await
}

async fn api_raw(
    router: &Router,
    method: &str,
    path: &str,
    auth: Option<&Auth>,
    csrf_header: Option<&str>,
    content_type: &str,
    payload: &[u8],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, content_type);
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    if let Some(token) = csrf_header {
        builder = builder.header("x-csrf-token", token);
    }
    send(
        router,
        builder
            .body(Body::from(payload.to_vec()))
            .expect("raw request"),
    )
    .await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{}", String::from_utf8_lossy(body)))
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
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

fn only_set_cookie(headers: &HeaderMap) -> String {
    let cookies: Vec<String> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().expect("ascii cookie").to_owned())
        .collect();
    assert_eq!(cookies.len(), 1, "expected one Set-Cookie, got {cookies:?}");
    cookies.into_iter().next().expect("cookie")
}

async fn login(router: &Router) -> Auth {
    let (status, headers, body) = send(router, get_request("/login", None)).await;
    assert_eq!(status, StatusCode::OK, "GET /login: {}", body_text(&body));
    let html = body_text(&body);
    let csrf = extract_csrf(&html);
    let anonymous_cookie = extract_cookie(&headers).expect("anonymous session cookie");
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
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

async fn sync_v1(router: &Router, auth: &Auth) -> Value {
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/sync",
        Some(auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "v1 sync failed: {}",
        body_text(&body)
    );
    json_body(&body)
}

fn assert_typed_error(status: StatusCode, body: &[u8], expected_status: StatusCode, code: &str) {
    assert_eq!(status, expected_status, "{}", body_text(body));
    let payload = json_body(body);
    assert_eq!(payload["error"], code, "{}", body_text(body));
    assert!(payload["message"].is_string(), "{}", body_text(body));
    assert!(payload.get("detail").is_none(), "{}", body_text(body));
}

fn seed_collab(fixture: &Fixture) {
    let folder = fixture.folder();
    let body_hash = {
        let blobs = BlobStore::new(folder.blobs_dir());
        let info = blobs
            .add_bytes(b"Please review the fictional CR.")
            .expect("add blob");
        info.hash
    };
    let connection = folder
        .open_db()
        .expect("open db")
        .connect()
        .expect("connect");
    connection
        .execute(
            "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
            params![body_hash, b"Please review the fictional CR.".len() as i64],
        )
        .expect("insert blob row");
    connection
        .execute(
            "UPDATE tdoc SET is_tracked = 1 WHERE tdoc_number = 'S3-269001'",
            [],
        )
        .expect("track fixture tdoc");
    connection
        .execute(
            "INSERT INTO email(message_id, subject, from_addr, to_addrs, date_utc, \
             agenda_item, meeting_id, ingested_at, body_blob_hash) \
             VALUES ('mail-1@example.invalid', '[SA3#900][S3-269001] CR on fictional interface', \
             'Alice <alice@example.invalid>', 'SA3 <sa3@example.invalid>', \
             '2026-10-16T11:00:00.000000Z', '5.1', 'SA3#900', \
             '2026-10-16T11:00:00.000000Z', ?1)",
            params![body_hash],
        )
        .expect("insert email");
    let email_id = connection.last_insert_rowid();
    connection
        .execute(
            "INSERT INTO email_fts(message_id, body) VALUES (?1, ?2)",
            params!["mail-1@example.invalid", "Please review the fictional CR."],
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
    connection
        .execute(
            "INSERT INTO conflict(predicate, subject_ref, assertion_ids, status, created_at) \
             VALUES ('decision', 'S3-269001', '[]', 'open', '2026-10-16T11:30:00.000000Z')",
            [],
        )
        .expect("insert conflict");
}

#[allow(clippy::too_many_arguments)]
fn insert_artifact_row(
    folder: &MeetingFolder,
    id: i64,
    kind: &str,
    logical_path: &str,
    filename: &str,
    tdoc_number: Option<&str>,
    blob_hash: Option<&str>,
    status: &str,
) {
    let connection = folder
        .open_db()
        .expect("open db")
        .connect()
        .expect("connect");
    connection
        .execute(
            "INSERT INTO artifact(id, kind, logical_path, filename, tdoc_number, blob_hash, \
             remote_size, remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id, \
             is_ephemeral, status, raw_meta) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, '2026-10-16T10:00:00.000000Z', \
             '2026-10-16T12:00:00.000000Z', 'local', 'local', 0, ?7, NULL)",
            params![
                id,
                kind,
                logical_path,
                filename,
                tdoc_number,
                blob_hash,
                status
            ],
        )
        .expect("insert artifact");
}

async fn fetch_draft(router: &Router, auth: &Auth) -> (Value, i64) {
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/tdocs/S3-269001/fetch?lineage=false",
        Some(auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let fetched = json_body(&body);
    assert_eq!(fetched["outcome"]["fetched"][0], DRAFT_269001);
    let detail = json_body(&get(router, "/api/v1/tdocs/S3-269001", Some(auth)).await.2);
    let artifact_id = detail["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["logical_path"] == DRAFT_269001)
        .and_then(|item| item["id"].as_i64())
        .expect("draft artifact id");
    (fetched, artifact_id)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_route_separation_and_legacy_compatibility() {
    let fixture = fixture();
    assert!(
        fixture.app.public.is_none(),
        "session has no public listener"
    );
    let router = fixture.router();

    for path in [
        "/api/v1/status",
        "/api/v1/meeting",
        "/api/v1/openapi.json",
        "/api/v1/events",
        "/api/v1/tdocs",
        "/api/v1/artifacts",
    ] {
        let (status, headers, body) = get(router, path, None).await;
        assert_typed_error(status, &body, StatusCode::UNAUTHORIZED, "unauthorized");
        assert!(headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json")));
        assert!(!body_text(&body).contains(OPERATOR_TOKEN));
    }
    let (status, _, body) = api_json(router, "POST", "/api/v1/sync", None, None, None).await;
    assert_typed_error(status, &body, StatusCode::UNAUTHORIZED, "unauthorized");

    let auth = fixture.login().await;

    // Session routes exist only on the internal router (public router absent).
    let (status, _, body) = get(router, "/api/v1/status", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(fixture.app.public.is_none());

    // Legacy routes keep their shapes and `{detail}` errors.
    let (status, _, body) = get(router, "/api/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], MEETING_ID);
    let (status, _, body) = get(router, "/api/tdocs?tracked=maybe", Some(&auth)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(json_body(&body)["detail"].is_string());
    // Legacy sync still works and uses header CSRF.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/sync",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let legacy_sync = json_body(&body);
    assert_eq!(legacy_sync["status"], "ok");
    assert_eq!(legacy_sync["health"], "ok");
    let (status, _, body) = get(router, "/api/tdocs", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["tdoc_number"] == "S3-269001"));

    // Global body limit/wiring errors stay controlled; auth for /login remains.
    let (status, _, _) = get(router, "/login", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn typed_reads_validation_and_redaction() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    let sync = sync_v1(router, &auth).await;
    assert!(sync["operation_id"].as_i64().is_some_and(|id| id > 0));
    assert_eq!(sync["outcome"]["status"], "ok");
    assert_eq!(sync["outcome"]["health"], "ok");
    assert_eq!(sync["outcome"]["fetched"], 2);
    assert_eq!(sync["outcome"]["deferred"], 1);
    seed_collab(&fixture);

    // Status manifest is flattened MeetingStatus plus session id/meeting.
    let (status, _, body) = get(router, "/api/v1/status", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let status_value = json_body(&body);
    assert_eq!(status_value["session_id"], MEETING_ID);
    assert_eq!(status_value["role"], "session");
    assert_eq!(status_value["meeting"]["id"], MEETING_ID);
    assert_eq!(status_value["meeting"]["hours"]["start"], "09:00");
    assert_eq!(status_value["meeting_id"], MEETING_ID);
    assert_eq!(status_value["status"], "ok");
    assert_eq!(status_value["health"]["ok"], true);
    assert_eq!(status_value["finalized"], false);
    assert!(status_value["counts"]["tdocs"].as_u64().unwrap() >= 3);
    assert!(status_value["capabilities"].is_array());
    assert!(!body_text(&body).contains(FOLDER_PASSWORD));

    // Meeting response includes public meeting summary, redacted settings and
    // session info, never literal credentials.
    let (status, _, body) = get(router, "/api/v1/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let meeting = json_body(&body);
    assert_eq!(meeting["meeting"]["id"], MEETING_ID);
    assert_eq!(meeting["meeting"]["source_kind"], "local");
    assert_eq!(meeting["meeting"]["bar_color"], "#123456");
    assert_eq!(meeting["session"]["session_id"], MEETING_ID);
    assert_eq!(meeting["session"]["role"], "session");
    assert_eq!(meeting["session"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(meeting["finalized"], false);
    assert_eq!(meeting["settings"]["source"]["credential_configured"], true);
    let meeting_text = body_text(&body);
    assert!(!meeting_text.contains(FOLDER_PASSWORD));
    assert!(!meeting_text.contains("\"password\":"));
    assert!(!meeting_text.contains("\"password_env\":"));

    // Settings DTO matches the legacy redacted SettingsView shape exactly.
    let (status, _, body) = get(router, "/api/v1/settings", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let settings = json_body(&body);
    let legacy_settings = json_body(&get(router, "/api/settings", Some(&auth)).await.2);
    assert_eq!(settings, legacy_settings);
    assert_eq!(settings["source"]["password_configured"], true);
    assert_eq!(settings["source"]["password_env_configured"], false);
    assert_eq!(settings["paths"]["excel"], EXCEL_FILENAME);
    assert_eq!(settings["poll"]["meeting_interval_s"], 45);
    assert!(!body_text(&body).contains(FOLDER_PASSWORD));

    // TDoc list/filter/validation and detail/404.
    let (status, _, body) = get(router, "/api/v1/tdocs?agenda=5.2", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["agenda_item"] == "5.2"));
    let tracked = json_body(
        &get(router, "/api/v1/tdocs?tracked=true", Some(&auth))
            .await
            .2,
    );
    assert_eq!(tracked.as_array().unwrap().len(), 1);
    assert_eq!(tracked[0]["tdoc_number"], "S3-269001");
    let (status, _, body) = get(router, "/api/v1/tdocs?tracked=maybe", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(router, "/api/v1/tdocs/S3-269001", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let detail = json_body(&body);
    assert_eq!(detail["tdoc_number"], "S3-269001");
    assert_eq!(detail["has_conflict"], true);
    assert_eq!(
        detail["emails"][0]["subject"],
        "[SA3#900][S3-269001] CR on fictional interface"
    );
    let (status, _, body) = get(router, "/api/v1/tdocs/S3-999999", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = get(router, "/api/v1/tdocs/S3-269001/timeline", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let timeline = json_body(&body);
    assert!(timeline.as_array().unwrap().len() >= 2);
    assert_eq!(timeline[0]["sequence"], 0);
    let (status, _, body) = get(router, "/api/v1/tdocs/S3-999999/timeline", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");

    // Mail list/search/detail/bounds.
    let (status, _, body) = get(router, "/api/v1/mail?tdoc=S3-269001", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let mail = json_body(&body);
    assert_eq!(mail.as_array().unwrap().len(), 1);
    let email_id = mail[0]["id"].as_i64().expect("email id");
    let (status, _, body) = get(router, &format!("/api/v1/mail/{email_id}"), Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["body"], "Please review the fictional CR.");
    let searched = json_body(&get(router, "/api/v1/mail?q=review", Some(&auth)).await.2);
    assert_eq!(searched.as_array().unwrap().len(), 1);
    let (status, _, body) = get(router, "/api/v1/mail?limit=0", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(router, "/api/v1/mail/not-an-id", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_request");
    let (status, _, body) = get(router, "/api/v1/mail/999999", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");

    // Discovery filters/validation.
    let (status, _, body) = get(router, "/api/v1/discovery", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let discovery_items = json_body(&body);
    let kinds: Vec<&str> = discovery_items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"provisional_tdoc"));
    assert!(kinds.contains(&"agenda_mail"));
    let hints = json_body(
        &get(router, "/api/v1/discovery?kind=filename_hint", Some(&auth))
            .await
            .2,
    );
    assert!(hints
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["kind"] == "filename_hint"));
    let (status, _, body) = get(router, "/api/v1/discovery?kind=nope", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");

    // Conflicts default open plus status filters.
    let (status, _, body) = get(router, "/api/v1/conflicts", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let open = json_body(&body);
    assert!(open
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["status"] == "open" && item["subject_ref"] == "S3-269001"));
    let resolved = json_body(
        &get(router, "/api/v1/conflicts?status=resolved", Some(&auth))
            .await
            .2,
    );
    assert_eq!(resolved.as_array().unwrap().len(), 0);
    let all = json_body(
        &get(router, "/api/v1/conflicts?status=all", Some(&auth))
            .await
            .2,
    );
    assert_eq!(
        all.as_array().unwrap().len(),
        open.as_array().unwrap().len()
    );

    // Log, notifications and sync status typed reads.
    let (status, _, body) = get(
        router,
        "/api/v1/log?limit=10&order=oldest_first",
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body).is_array());
    let (status, _, body) = get(router, "/api/v1/log?limit=0", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(router, "/api/v1/log?order=sideways", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(
        router,
        "/api/v1/notifications?limit=10&only_unseen=true",
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(json_body(&body).is_array());
    let (status, _, body) = get(
        router,
        "/api/v1/notifications?only_unseen=maybe",
        Some(&auth),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(router, "/api/v1/sync/status", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let sync_status = json_body(&body);
    assert_eq!(sync_status["interval_s"], 45);
    assert_eq!(sync_status["mode"], "meeting");
    assert_eq!(sync_status["health"], "ok");
    assert_eq!(sync_status["counts"]["emails"], 2);

    // Draft endpoint 404 for unknown and invalid path id.
    let (status, _, body) = get(router, "/api/v1/drafts/999999", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = get(router, "/api/v1/drafts/nope", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_request");
}

#[tokio::test]
async fn lineage_filtered_layout_and_views() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_v1(router, &auth).await;
    seed_collab(&fixture);
    let _ = fetch_draft(router, &auth).await;

    // Unfiltered/filtered LineageResponse.
    let (status, _, body) = get(router, "/api/v1/lineage", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let lineage = json_body(&body);
    assert!(lineage["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["tdoc_number"] == "S3-269001"));
    assert!(lineage["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["node_kind"] != "draft"));
    let lineage_with_drafts = json_body(
        &get(router, "/api/v1/lineage?include_drafts=true", Some(&auth))
            .await
            .2,
    );
    assert!(lineage_with_drafts["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["node_kind"] == "draft"));
    assert!(lineage["edges"].is_array());

    let with_agenda = json_body(
        &get(router, "/api/v1/lineage?agenda=5.2", Some(&auth))
            .await
            .2,
    );
    assert!(with_agenda["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["agenda_item"] == "5.2"));
    let tracked = json_body(
        &get(router, "/api/v1/lineage?tracked=true", Some(&auth))
            .await
            .2,
    );
    assert!(tracked["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["tdoc_number"] == "S3-269001"));
    let (status, _, body) = get(
        router,
        "/api/v1/lineage?include_inactive=maybe",
        Some(&auth),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");

    // Deterministic layout response (filter + chain + layout computed in Rust).
    let (status, _, layout_bytes) = get(router, "/api/v1/lineage/layout", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&layout_bytes));
    let layout = json_body(&layout_bytes);
    for key in [
        "nodes",
        "edges",
        "agenda_groups",
        "bands",
        "width",
        "height",
        "base_width",
    ] {
        assert!(layout.get(key).is_some(), "layout missing {key}");
    }
    assert!(!layout["nodes"].as_array().unwrap().is_empty());
    assert!(layout["width"].as_f64().unwrap() >= 320.0);
    assert!(layout["height"].as_f64().unwrap() >= 180.0);
    let first_node = &layout["nodes"][0];
    assert!(first_node["x"].is_number());
    assert!(first_node["y"].is_number());
    assert!(first_node["depth"].is_number());
    assert!(first_node["lane"].is_number());
    assert!(first_node["node"]["tdoc_number"].is_string());
    let repeated = get(router, "/api/v1/lineage/layout", Some(&auth)).await.2;
    assert_eq!(layout_bytes, repeated, "layout must be byte-deterministic");

    let drafts_layout = json_body(
        &get(
            router,
            "/api/v1/lineage/layout?include_drafts=true&include_ephemeral=true",
            Some(&auth),
        )
        .await
        .2,
    );
    assert!(drafts_layout["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["node_kind"] == "draft"));
    let no_drafts_layout = json_body(
        &get(
            router,
            "/api/v1/lineage/layout?include_drafts=true&include_ephemeral=false",
            Some(&auth),
        )
        .await
        .2,
    );
    assert!(no_drafts_layout["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|node| node["node_kind"] != "draft"));
    let scaled = json_body(
        &get(
            router,
            "/api/v1/lineage/layout?label_scale=2.0",
            Some(&auth),
        )
        .await
        .2,
    );
    assert!(scaled["width"].as_f64().unwrap() >= layout["width"].as_f64().unwrap());
    let (status, _, body) = get(router, "/api/v1/lineage/layout?label_scale=0", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");

    // Lineage views GET/PUT typed round trip and validation.
    assert_eq!(
        json_body(&get(router, "/api/v1/lineage-views", Some(&auth)).await.2),
        json!({"views": [], "active_id": null})
    );
    let payload = json!({
        "views": [
            {
                "id": "agenda-5-1",
                "label": "Agenda 5.1",
                "filters": {
                    "agenda": ["5.1"],
                    "include_ephemeral": false,
                    "hide_unknown": true
                }
            },
            {"id": "tracked", "label": "Tracked only", "filters": {"tracked": true}}
        ],
        "active_id": "tracked"
    });
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/lineage-views",
        Some(&auth),
        Some(&auth.csrf),
        Some(&payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let saved = json_body(&body);
    assert_eq!(saved["active_id"], "tracked");
    assert_eq!(saved["views"].as_array().unwrap().len(), 2);
    assert_eq!(
        json_body(&get(router, "/api/v1/lineage-views", Some(&auth)).await.2),
        saved
    );
    let bad = json!({"views": [{"id": "x", "label": "Bad"}], "active_id": "missing"});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/lineage-views",
        Some(&auth),
        Some(&auth.csrf),
        Some(&bad),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );
    let unknown = json!({"views": [], "unknown": 1});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/lineage-views",
        Some(&auth),
        Some(&auth.csrf),
        Some(&unknown),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/lineage-views",
        Some(&auth),
        None,
        Some(&payload),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "csrf_failed");
}

#[tokio::test]
async fn mutations_operations_csrf_and_errors() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;

    // CSRF failures are typed 403; header/query/body tokens all work.
    for (method, path, body) in [
        ("POST", "/api/v1/sync", None),
        (
            "PUT",
            "/api/v1/settings",
            Some(json!({"ui": {"bar_color": "#101010"}})),
        ),
        (
            "POST",
            "/api/v1/notes",
            Some(json!({"target_kind": "tdoc", "target_ref": "S3-269001", "body": "x"})),
        ),
        ("POST", "/api/v1/finalize", None),
    ] {
        let (status, _, error_body) =
            api_json(router, method, path, Some(&auth), None, body.as_ref()).await;
        assert_typed_error(status, &error_body, StatusCode::FORBIDDEN, "csrf_failed");
    }
    // Invalid JSON body is a typed 400 after auth.
    let (status, _, body) = api_raw(
        router,
        "PUT",
        "/api/v1/settings",
        Some(&auth),
        Some(&auth.csrf),
        "application/json",
        b"{not json",
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_request");
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/settings?_csrf=",
        Some(&auth),
        None,
        Some(&json!({"ui": {"bar_color": "#101010"}})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "csrf_failed");

    // Held resource lock returns typed 409 without creating an operation.
    let lock_dir = fixture.folder_root.join("logs/locks");
    let held = ResourceLock::try_acquire(&lock_dir, "session")
        .expect("acquire test lock")
        .expect("lock available");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/sync",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::CONFLICT, "conflict");
    drop(held);

    // Sync operation returns operation_id + typed CycleReport.
    let sync = sync_v1(router, &auth).await;
    let first_operation = sync["operation_id"].as_i64().expect("operation id");
    assert!(first_operation > 0);
    assert_eq!(sync["outcome"]["status"], "ok");
    assert!(sync["outcome"]["excel"].is_string());
    assert!(sync["outcome"]["agenda"].is_string());
    seed_collab(&fixture);

    // Track/untrack typed TrackResult.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/tdocs/S3-269002/track",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let tracked = json_body(&body);
    assert_eq!(tracked["tdoc_number"], "S3-269002");
    assert_eq!(tracked["is_tracked"], true);
    assert!(tracked["affected_tdocs"].is_array());
    let (status, _, body) = api_json(
        router,
        "DELETE",
        "/api/v1/tdocs/S3-269002/track",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["is_tracked"], false);
    for method in ["POST", "DELETE"] {
        let (status, _, body) = api_json(
            router,
            method,
            "/api/v1/tdocs/S3-999999/track",
            Some(&auth),
            Some(&auth.csrf),
            None,
        )
        .await;
        assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    }

    // Fetch operation + draft read.
    let (fetched, draft_id) = fetch_draft(router, &auth).await;
    assert!(fetched["operation_id"].as_i64().unwrap() > first_operation);
    assert_eq!(fetched["tdoc_number"], "S3-269001");
    assert_eq!(fetched["outcome"]["counts"]["fetched"], 1);
    assert_eq!(fetched["outcome"]["failures"], json!([]));
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/tdocs/S3-999999/fetch",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/tdocs/S3-269001/fetch?lineage=maybe",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = get(router, &format!("/api/v1/drafts/{draft_id}"), Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let draft = json_body(&body);
    assert_eq!(draft["id"], draft_id);
    assert_eq!(draft["tdoc_number"], "S3-269001");
    assert_eq!(draft["logical_path"], DRAFT_269001);

    // Notes CRUD on TDoc and draft, validation and audit effects.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({
            "_csrf": auth.csrf,
            "target_kind": "tdoc",
            "target_ref": "S3-269001",
            "body": "Support this fictional CR."
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let note = json_body(&body);
    let note_id = note["id"].as_i64().expect("note id");
    assert_eq!(note["body"], "Support this fictional CR.");
    assert_eq!(note["source"], "user");
    let (status, _, body) = api_json(
        router,
        "PATCH",
        &format!("/api/v1/notes/{note_id}"),
        Some(&auth),
        None,
        Some(&json!({"_csrf": auth.csrf, "body": "Edited note."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["body"], "Edited note.");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "draft", "target_ref": draft_id.to_string(), "body": "Check draft title."})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    assert_eq!(json_body(&body)["target_kind"], "draft");
    for (payload, expected, label) in [
        (
            json!({"target_kind": "tdoc", "target_ref": "S3-269001", "body": "   "}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "blank body",
        ),
        (
            json!({"target_kind": "tdoc", "target_ref": "S3-999999", "body": "x"}),
            StatusCode::NOT_FOUND,
            "missing target",
        ),
        (
            json!({"target_kind": "draft", "target_ref": "not-an-id", "body": "x"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad draft ref",
        ),
    ] {
        let (status, _, body) = api_json(
            router,
            "POST",
            "/api/v1/notes",
            Some(&auth),
            Some(&auth.csrf),
            Some(&payload),
        )
        .await;
        assert_eq!(status, expected, "{label}: {}", body_text(&body));
        let json = json_body(&body);
        assert!(json["error"].is_string(), "{label}");
        assert!(json["message"].is_string(), "{label}");
    }
    let (status, _, body) = api_json(
        router,
        "DELETE",
        &format!("/api/v1/notes/{note_id}?_csrf={}", auth.csrf),
        Some(&auth),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{}", body_text(&body));
    let (status, _, body) = api_json(
        router,
        "DELETE",
        &format!("/api/v1/notes/{note_id}"),
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let draft = json_body(
        &get(router, &format!("/api/v1/drafts/{draft_id}"), Some(&auth))
            .await
            .2,
    );
    assert!(draft["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["body"] == "Check draft title."));

    // Node status and hidden flags.
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Support"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        json_body(&body),
        json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Support"})
    );
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)["status"].is_null());
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Nope"})),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "tdoc", "target_ref": "S3-999999", "status": "Support"})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/hidden",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"target_kind": "tdoc", "target_ref": "S3-269001", "hidden": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["hidden"], true);
    let detail = json_body(&get(router, "/api/v1/tdocs/S3-269001", Some(&auth)).await.2);
    assert_eq!(detail["is_hidden"], true);
    assert_eq!(detail["node_status"], Value::Null);

    // Assertions/conflicts lifecycle.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/assertions",
        Some(&auth),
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
    assert_eq!(add_result["created"], true);
    assert_eq!(add_result["assertion"]["source"], "user");
    assert_eq!(add_result["conflict"]["status"], "open");
    let assertion_id = add_result["assertion"]["id"]
        .as_i64()
        .expect("assertion id");
    let conflict_id = add_result["conflict"]["id"].as_i64().expect("conflict id");
    let (status, _, body) = api_json(
        router,
        "PATCH",
        &format!("/api/v1/assertions/{assertion_id}"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"muted": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["muted"], true);
    let (status, _, body) = api_json(
        router,
        "PATCH",
        "/api/v1/assertions/999999",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"active": false})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/assertions",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"subject_ref": "S3-269002", "predicate": "nope", "value": "x"})),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );
    let (status, _, body) = api_json(
        router,
        "POST",
        &format!("/api/v1/conflicts/{conflict_id}/resolve"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"resolution": "keep_mine", "note": "SA3 agreed to revise"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let resolved = json_body(&body);
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["resolution"], "SA3 agreed to revise");
    let (status, _, body) = api_json(
        router,
        "POST",
        &format!("/api/v1/conflicts/{conflict_id}/resolve"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"resolution": "keep_mine"})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::CONFLICT, "conflict");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/conflicts/999999/resolve",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"resolution": "repair"})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/conflicts/999999/resolve",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"resolution": "unknown"})),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );

    // Notifications seen.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/notifications/seen",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"refs": ["ref-a", "ref-b", "ref-a", " "]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body), json!({"marked": 2}));
    let too_many = (0..501).map(|i| format!("ref-{i}")).collect::<Vec<_>>();
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/notifications/seen",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"refs": too_many})),
    )
    .await;
    assert_typed_error(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_failed",
    );

    // Settings patch: query CSRF, body CSRF, redaction, validation and persistence.
    let patch = json!({
        "meeting": {"title": "SA3#900 Renamed Fictional"},
        "source": {"host": "ftps.example.invalid", "password": {"set": UPDATED_PASSWORD}},
        "poll": {"meeting_interval_s": 30, "auto_sync": false},
        "sync": {"lazy_drafts": false},
        "ui": {"bar_color": "#2457c5"}
    });
    let (status, _, body) = api_json(
        router,
        "PUT",
        &format!("/api/v1/settings?_csrf={}", auth.csrf),
        Some(&auth),
        None,
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let updated = json_body(&body);
    assert_eq!(updated["meeting"]["title"], "SA3#900 Renamed Fictional");
    assert_eq!(updated["source"]["host"], "ftps.example.invalid");
    assert_eq!(updated["source"]["password_configured"], true);
    assert_eq!(updated["poll"]["meeting_interval_s"], 30);
    assert_eq!(updated["poll"]["auto_sync"], false);
    assert_eq!(updated["ui"]["bar_color"], "#2457c5");
    assert!(!body_text(&body).contains(UPDATED_PASSWORD));
    assert!(!body_text(&body).contains(FOLDER_PASSWORD));
    for (payload, expected, label) in [
        (
            json!({"source": {"host": "bad host"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid host",
        ),
        (
            json!({"meeting": {"id": "SA3#999"}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "immutable id",
        ),
        (
            json!({"unknown": true}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown field",
        ),
    ] {
        let (status, _, body) = api_json(
            router,
            "PUT",
            "/api/v1/settings",
            Some(&auth),
            Some(&auth.csrf),
            Some(&payload),
        )
        .await;
        assert_eq!(status, expected, "{label}: {}", body_text(&body));
        assert!(json_body(&body)["error"].is_string(), "{label}");
    }
    let clear = json!({"_csrf": auth.csrf, "source": {"password": "clear"}});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/v1/settings",
        Some(&auth),
        None,
        Some(&clear),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["source"]["password_configured"], false);

    // Excel import: raw bounded bytes, query CSRF, validation and config update.
    let workbook = fs::read(fixture_path("agenda/allocation_synthetic.xlsx")).expect("workbook");
    let upload_path = format!(
        "/api/v1/import/excel?filename=TDoc_List_Meeting_SA3%23900.xlsx&_csrf={}",
        auth.csrf
    );
    let (status, _, body) = api_raw(
        router,
        "POST",
        &upload_path,
        Some(&auth),
        None,
        "application/octet-stream",
        &workbook,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let uploaded = json_body(&body);
    assert!(uploaded["operation_id"].as_i64().unwrap() > 0);
    assert_eq!(uploaded["status"], "ingested");
    assert_eq!(uploaded["path"], "TDoc_List_Meeting_SA3#900.xlsx");
    assert!(uploaded["row_count"].as_u64().unwrap() > 0);
    assert!(uploaded["content_hash"].is_string());
    assert_eq!(
        fs::read(
            fixture
                .folder_root
                .join("imports/TDoc_List_Meeting_SA3#900.xlsx")
        )
        .expect("saved import"),
        workbook
    );
    let settings = json_body(&get(router, "/api/v1/settings", Some(&auth)).await.2);
    assert_eq!(settings["paths"]["excel"], "TDoc_List_Meeting_SA3#900.xlsx");
    for (query, payload, expected, label) in [
        (
            format!("filename=../evil.xlsx&_csrf={}", auth.csrf),
            workbook.as_slice(),
            StatusCode::BAD_REQUEST,
            "traversal filename",
        ),
        (
            format!("filename=bad.txt&_csrf={}", auth.csrf),
            workbook.as_slice(),
            StatusCode::BAD_REQUEST,
            "bad extension",
        ),
        (
            format!("filename=empty.xlsx&_csrf={}", auth.csrf),
            b"".as_slice(),
            StatusCode::BAD_REQUEST,
            "empty body",
        ),
        (
            format!("filename=broken.xlsx&_csrf={}", auth.csrf),
            b"not a zip workbook".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "parse error",
        ),
    ] {
        let (status, _, body) = api_raw(
            router,
            "POST",
            &format!("/api/v1/import/excel?{query}"),
            Some(&auth),
            None,
            "application/octet-stream",
            payload,
        )
        .await;
        assert_eq!(status, expected, "{label}: {}", body_text(&body));
        let json = json_body(&body);
        assert!(json["error"].is_string(), "{label}");
        assert!(json["message"].is_string(), "{label}");
    }
    let (status, _, body) = api_raw(
        router,
        "POST",
        "/api/v1/import/excel?filename=x.xlsx",
        Some(&auth),
        None,
        "application/octet-stream",
        &workbook[..4],
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "csrf_failed");

    // Finalize with empty body + header CSRF and with typed JSON body.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/finalize",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let finalized = json_body(&body);
    assert!(finalized["operation_id"].as_i64().unwrap() > first_operation);
    assert_eq!(finalized["outcome"]["status"], "finalized");
    assert!(finalized["outcome"]["export_path"]
        .as_str()
        .is_some_and(|path| path.starts_with("exports/mirko-")));
    assert!(finalized["outcome"]["mirror_links"].is_u64());
    assert_eq!(
        json_body(&get(router, "/api/v1/status", Some(&auth)).await.2)["finalized"],
        true
    );
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/finalize",
        Some(&auth),
        None,
        Some(&json!({"_csrf": auth.csrf, "include_mail": true, "mirror": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["outcome"]["status"], "finalized");

    // Export Markdown GET query options and POST typed options.
    let (status, headers, body) = get(router, "/api/v1/export/markdown", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/markdown; charset=utf-8")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"mirko-export.md\"")
    );
    assert!(body_text(&body).contains("S3-269001"));
    let untracked = get(
        router,
        "/api/v1/export/markdown?tracked_only=false",
        Some(&auth),
    )
    .await;
    assert_eq!(untracked.0, StatusCode::OK);
    assert!(body_text(&untracked.2).contains("S3-269002"));
    let (status, _, body) = get(
        router,
        "/api/v1/export/markdown?include_mail=maybe",
        Some(&auth),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/export/markdown",
        Some(&auth),
        None,
        Some(&json!({"_csrf": auth.csrf, "tracked_only": false, "include_mail": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert!(body_text(&body).contains("S3-269002"));
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/export/markdown",
        Some(&auth),
        None,
        Some(&json!({"tracked_only": false})),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "csrf_failed");

    // Audit log reflects v1 mutations.
    let log = json_body(&get(router, "/api/v1/log?limit=50", Some(&auth)).await.2);
    let actions: Vec<&str> = log
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["action"].as_str())
        .collect();
    for expected in [
        "note_created",
        "note_updated",
        "note_deleted",
        "status_set",
        "status_cleared",
        "node_hidden",
        "assertion_created",
        "assertion_updated",
        "conflict_resolved",
    ] {
        assert!(
            actions.contains(&expected),
            "missing audit action {expected}: {actions:?}"
        );
    }
}

#[tokio::test]
async fn artifacts_metadata_content_range_and_open() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_v1(router, &auth).await;
    let (_fetched, artifact_id) = fetch_draft(router, &auth).await;

    // Metadata list and filters.
    let (status, _, body) = get(
        router,
        "/api/v1/artifacts?tdoc_number=S3-269001",
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let artifacts = json_body(&body);
    assert!(artifacts
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == artifact_id && item["logical_path"] == DRAFT_269001));
    let only_drafts = json_body(
        &get(router, "/api/v1/artifacts?draft=true", Some(&auth))
            .await
            .2,
    );
    assert!(!only_drafts.as_array().unwrap().is_empty());
    assert!(only_drafts
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["kind"] == "working_draft"));
    let prefix = json_body(
        &get(
            router,
            "/api/v1/artifacts?logical_path_prefix=Inbox/Drafts/",
            Some(&auth),
        )
        .await
        .2,
    );
    assert!(prefix
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["logical_path"]
            .as_str()
            .is_some_and(|path| path.starts_with("Inbox/Drafts/"))));
    let (status, _, body) = get(router, "/api/v1/artifacts?draft=maybe", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");

    // Metadata by id and typed errors.
    let (status, _, body) = get(
        router,
        &format!("/api/v1/artifacts/{artifact_id}"),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let metadata = json_body(&body);
    assert_eq!(metadata["id"], artifact_id);
    assert_eq!(metadata["filename"], "draft_S3-269001-r1.docx");
    assert_eq!(
        metadata["media_type"],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(metadata["availability"], "available");
    assert_eq!(metadata["blob_verified"], true);
    let (status, _, body) = get(router, "/api/v1/artifacts/999999", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, _, body) = get(router, "/api/v1/artifacts/nope", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_request");

    // Full streamed content.
    let content_path = format!("/api/v1/artifacts/{artifact_id}/content");
    let (status, headers, body) = get(router, &content_path, Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(body, DRAFT_BYTES);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(DRAFT_BYTES.len().to_string().as_str())
    );
    assert_eq!(
        headers
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    let disposition = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .expect("disposition");
    assert!(
        disposition.contains("draft_S3-269001-r1.docx"),
        "{disposition}"
    );
    assert_eq!(
        get(router, &content_path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(router, "/api/v1/artifacts/999999/content", Some(&auth))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Byte range requests.
    let request = Request::builder()
        .method("GET")
        .uri(&content_path)
        .header(header::COOKIE, auth.cookie.as_str())
        .header(header::RANGE, "bytes=0-6")
        .body(Body::empty())
        .expect("range request");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &DRAFT_BYTES[..7]);
    assert_eq!(
        headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 0-6/{}", DRAFT_BYTES.len()).as_str())
    );
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("7")
    );
    let request = Request::builder()
        .method("GET")
        .uri(&content_path)
        .header(header::COOKIE, auth.cookie.as_str())
        .header(header::RANGE, "bytes=-5")
        .body(Body::empty())
        .expect("suffix range request");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &DRAFT_BYTES[DRAFT_BYTES.len() - 5..]);
    assert_eq!(
        headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(
            format!(
                "bytes {}-{}/{}",
                DRAFT_BYTES.len() - 5,
                DRAFT_BYTES.len() - 1,
                DRAFT_BYTES.len()
            )
            .as_str()
        )
    );
    let request = Request::builder()
        .method("GET")
        .uri(&content_path)
        .header(header::COOKIE, auth.cookie.as_str())
        .header(header::RANGE, "bytes=99999-")
        .body(Body::empty())
        .expect("bad range request");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes */{}", DRAFT_BYTES.len()).as_str())
    );
    assert_typed_error(
        status,
        &body,
        StatusCode::RANGE_NOT_SATISFIABLE,
        "range_not_satisfiable",
    );

    // Allow-listed open outcome (headless unavailable), CSRF and denied rows.
    let (status, _, body) = api_json(
        router,
        "POST",
        &format!("/api/v1/artifacts/{artifact_id}/open"),
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        json_body(&body),
        json!({
            "status": "unavailable",
            "artifact_id": artifact_id,
            "relative_path": null,
            "reason": "headless"
        })
    );
    let (status, _, body) = api_json(
        router,
        "POST",
        &format!("/api/v1/artifacts/{artifact_id}/open"),
        Some(&auth),
        None,
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "csrf_failed");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/artifacts/999999/open",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    let folder = fixture.folder();
    insert_artifact_row(
        &folder,
        901,
        "working_draft",
        "Inbox/Drafts/script.sh",
        "script.sh",
        Some("S3-269001"),
        None,
        "present",
    );
    insert_artifact_row(
        &folder,
        902,
        "inbox_document",
        "Inbox/missing.pdf",
        "missing.pdf",
        Some("S3-269001"),
        None,
        "remote",
    );
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/v1/artifacts/901/open",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_typed_error(status, &body, StatusCode::FORBIDDEN, "forbidden");
    let (status, _, body) = get(router, "/api/v1/artifacts/902/content", Some(&auth)).await;
    assert_typed_error(status, &body, StatusCode::NOT_FOUND, "not_found");
    // Metadata still lists a remote artifact without reading its blob.
    let (status, _, body) = get(router, "/api/v1/artifacts/902", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["availability"], "remote");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_typed_event_envelope_and_resume() {
    let fixture = fixture();
    let auth = fixture.login().await;
    let socket_path = fixture.root.join("run/sse.sock");
    let bound = bind_listener(&ListenerSpec::Unix(socket_path.clone()))
        .await
        .expect("bind SSE socket");
    let router = fixture.router().clone();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        bound
            .serve(router, async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // Unauthenticated SSE request is a typed JSON 401, not an event stream.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut unauthorized = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect");
        unauthorized
            .write_all(
                b"GET /api/v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write unauth SSE");
        let mut raw = Vec::new();
        unauthorized.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 401"), "{text}");
        assert!(text.contains("\"error\":\"unauthorized\""), "{text}");
    }

    // Connect SSE, read initial ready frame, then trigger synced events.
    let mut stream = raw_sse_request(&socket_path, "/api/v1/events", &auth.cookie).await;
    let mut raw = Vec::new();
    let frames = read_sse_frames(&mut stream, &mut raw, 1).await;
    assert_eq!(frames[0], json!({}));
    let header_text = String::from_utf8_lossy(&raw[..raw.len().min(1024)]).to_ascii_lowercase();
    assert!(header_text.starts_with("http/1.1 200"), "{header_text}");
    assert!(
        header_text.contains("content-type: text/event-stream"),
        "{header_text}"
    );
    assert!(
        header_text.contains("cache-control: no-cache"),
        "{header_text}"
    );
    assert!(String::from_utf8_lossy(&raw).contains("event: ready"));

    let sync = sync_v1(&fixture.app.internal, &auth).await;
    let operation_id = sync["operation_id"].as_i64().expect("sync operation id");
    let frames = read_sse_frames(&mut stream, &mut raw, 2).await;
    let envelope = &frames[1];
    assert_eq!(envelope["id"], 1);
    assert!(envelope["kind"].is_string());
    assert!(envelope["payload"].is_object());
    assert!(envelope["created_at"].is_string());
    assert_eq!(envelope["operation_id"], operation_id);
    let raw_text = String::from_utf8_lossy(&raw);
    assert!(raw_text.contains("id: 1\nevent: change"), "{raw_text}");
    assert!(!raw_text.contains("detail"));
    drop(stream);

    // Resume with Last-Event-ID skips existing event and receives new one.
    use tokio::io::AsyncWriteExt;
    let mut resumed = tokio::net::UnixStream::connect(&socket_path)
        .await
        .expect("connect resumed SSE");
    let request = format!(
        "GET /api/v1/events?after=0 HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nCookie: {}\r\nLast-Event-ID: 1\r\n\r\n",
        auth.cookie
    );
    resumed
        .write_all(request.as_bytes())
        .await
        .expect("write resumed SSE");
    let mut raw_resumed = Vec::new();
    let frames = read_sse_frames(&mut resumed, &mut raw_resumed, 1).await;
    assert_eq!(frames[0], json!({}));
    let (status, _, _) = api_json(
        &fixture.app.internal,
        "POST",
        "/api/v1/finalize",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = read_sse_frames(&mut resumed, &mut raw_resumed, 2).await;
    let second = &frames[1];
    assert_eq!(second["id"], 2);
    assert!(second["operation_id"].as_i64().is_some_and(|id| id > 0));
    assert_eq!(second["payload"]["kind"], "meeting.finalize");
    drop(resumed);

    // Invalid after query returns a typed 400 before streaming.
    let (status, _, body) = get(
        &fixture.app.internal,
        "/api/v1/events?after=bad",
        Some(&auth),
    )
    .await;
    assert_typed_error(status, &body, StatusCode::BAD_REQUEST, "invalid_query");

    let _ = shutdown_tx.send(());
    match tokio::time::timeout(Duration::from_secs(2), &mut server).await {
        Ok(joined) => joined.expect("join server").expect("serve"),
        Err(_) => {
            server.abort();
            let _ = server.await;
        }
    }
    assert!(!socket_path.exists(), "SSE socket cleaned up");
}

async fn raw_sse_request(socket: &Path, path: &str, cookie: &str) -> tokio::net::UnixStream {
    use tokio::io::AsyncWriteExt;
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("connect SSE socket");
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nCookie: {cookie}\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write SSE request");
    stream
}

async fn read_sse_frames(
    stream: &mut tokio::net::UnixStream,
    raw: &mut Vec<u8>,
    min_frames: usize,
) -> Vec<Value> {
    let mut buffer = [0_u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let text = String::from_utf8_lossy(raw);
        let frames: Vec<Value> = text
            .lines()
            .filter_map(|line| line.trim_end_matches('\r').strip_prefix("data: "))
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .collect();
        if frames.len() >= min_frames {
            return frames;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "SSE read timed out: {text}");
        let read = tokio::time::timeout(
            remaining,
            tokio::io::AsyncReadExt::read(stream, &mut buffer),
        )
        .await;
        match read {
            Ok(Ok(0)) => panic!("SSE stream ended early: {text}"),
            Ok(Ok(count)) => raw.extend_from_slice(&buffer[..count]),
            Ok(Err(error)) => panic!("SSE read failed: {error}"),
            Err(_) => panic!("SSE read timed out: {text}"),
        }
    }
}

#[tokio::test]
async fn openapi_document_is_deterministic_and_complete() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;

    let (status, headers, first) = get(router, "/api/v1/openapi.json", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&first));
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let (status, _, second) = get(router, "/api/v1/openapi.json", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first, second, "OpenAPI bytes must be stable across calls");
    let doc = json_body(&first);

    assert_eq!(doc["openapi"], "3.0.3");
    assert_eq!(doc["info"]["title"], "Glue Mirko Session API");
    assert_eq!(doc["servers"], json!([{ "url": "/" }]));
    assert_eq!(doc["security"], json!([{ "sessionCookie": [] }]));
    assert!(doc["x-legacy-api"]["basePath"].is_string());
    assert_eq!(doc["x-gateway-prefix"]["prefix"], "");
    assert_eq!(doc["x-gateway-prefix"]["serverUrl"], "/");
    assert_eq!(doc["x-gateway-prefix"]["publicBasePath"], "/api/v1");
    assert_eq!(doc["x-gateway-prefix"]["internalBasePath"], "/api/v1");
    assert_eq!(doc["x-gateway-prefix"]["cookiePath"], "/");
    assert!(doc["x-gateway-prefix"]["note"]
        .as_str()
        .is_some_and(|note| note.contains("servers[0].url") && note.contains("/api/v1")));
    assert_eq!(doc["x-session-auth"]["cookieName"], "glue_session");
    assert_eq!(doc["x-session-auth"]["cookiePath"], "/");
    assert_eq!(doc["x-session-auth"]["loginPath"], "/login");
    assert_eq!(doc["x-session-auth"]["logoutPath"], "/logout");
    assert_eq!(doc["x-session-auth"]["sessionPath"], "/api/session");
    assert_eq!(
        doc["components"]["securitySchemes"]["sessionCookie"]["name"],
        "glue_session"
    );
    assert!(
        doc["components"]["securitySchemes"]["sessionCookie"]["description"]
            .as_str()
            .is_some_and(
                |description| description.contains("glue_session") && description.contains("`/`")
            )
    );
    assert!(doc["components"]["securitySchemes"]["csrf"].is_object());
    assert_eq!(
        glue_web::openapi::resolve_document_path(&doc, "/api/v1/mail/settings").unwrap(),
        "/api/v1/mail/settings"
    );
    assert_eq!(
        glue_web::openapi::resolve_document_path(&doc, "/api/v1/mail/backfill").unwrap(),
        "/api/v1/mail/backfill"
    );
    let info_description = doc["info"]["description"].as_str().expect("description");
    for expected in [
        "servers[0].url",
        "/api/v1/mail/settings",
        "/api/v1/mail/backfill",
        "CSRF",
        "session_prefix",
    ] {
        assert!(
            info_description.contains(expected),
            "info.description missing {expected}: {info_description}"
        );
    }
    assert!(!body_text(&first).contains("http://"));
    assert!(!body_text(&first).contains("https://"));
    assert!(!body_text(&first).contains(&fixture.root.display().to_string()));
    assert!(!body_text(&first).contains(OPERATOR_TOKEN));
    assert!(!body_text(&first).contains(FOLDER_PASSWORD));

    let expected_paths: Vec<(&str, Vec<&str>)> = vec![
        ("/api/v1/status", vec!["get", "put"]),
        ("/api/v1/meeting", vec!["get"]),
        ("/api/v1/tdocs", vec!["get"]),
        ("/api/v1/tdocs/{tdoc}", vec!["get"]),
        ("/api/v1/tdocs/{tdoc}/timeline", vec!["get"]),
        ("/api/v1/tdocs/{tdoc}/fetch", vec!["post"]),
        ("/api/v1/tdocs/{tdoc}/track", vec!["post", "delete"]),
        ("/api/v1/drafts/{id}", vec!["get"]),
        ("/api/v1/lineage", vec!["get"]),
        ("/api/v1/lineage/layout", vec!["get"]),
        ("/api/v1/lineage-views", vec!["get", "put"]),
        ("/api/v1/mail/settings", vec!["get", "put"]),
        ("/api/v1/mail/backfill", vec!["post"]),
        ("/api/v1/mail", vec!["get"]),
        ("/api/v1/mail/{id}", vec!["get"]),
        ("/api/v1/discovery", vec!["get"]),
        ("/api/v1/conflicts", vec!["get"]),
        ("/api/v1/conflicts/{id}/resolve", vec!["post"]),
        ("/api/v1/log", vec!["get"]),
        ("/api/v1/notifications", vec!["get"]),
        ("/api/v1/notifications/seen", vec!["post"]),
        ("/api/v1/sync/status", vec!["get"]),
        ("/api/v1/sync", vec!["post"]),
        ("/api/v1/settings", vec!["get", "put"]),
        ("/api/v1/assertions", vec!["post"]),
        ("/api/v1/assertions/{id}", vec!["patch"]),
        ("/api/v1/notes", vec!["post"]),
        ("/api/v1/notes/{id}", vec!["patch", "delete"]),
        ("/api/v1/hidden", vec!["put"]),
        ("/api/v1/import/excel", vec!["post"]),
        ("/api/v1/finalize", vec!["post"]),
        ("/api/v1/artifacts", vec!["get"]),
        ("/api/v1/artifacts/{id}", vec!["get"]),
        ("/api/v1/artifacts/{id}/content", vec!["get"]),
        ("/api/v1/artifacts/{id}/open", vec!["post"]),
        ("/api/v1/export/markdown", vec!["get", "post"]),
        ("/api/v1/events", vec!["get"]),
        ("/api/v1/openapi.json", vec!["get"]),
    ];
    let paths = doc["paths"].as_object().expect("paths object");
    assert_eq!(paths.len(), expected_paths.len());
    let mut operation_ids = std::collections::BTreeSet::new();
    for (path, methods) in &expected_paths {
        let item = paths
            .get(*path)
            .unwrap_or_else(|| panic!("missing OpenAPI path {path}"));
        let item_obj = item.as_object().expect("path item");
        let actual_methods: std::collections::BTreeSet<&str> =
            item_obj.keys().map(String::as_str).collect();
        let expected_methods: std::collections::BTreeSet<&str> = methods.iter().copied().collect();
        assert_eq!(actual_methods, expected_methods, "methods for {path}");
        for method in methods {
            let op = &item[*method];
            let id = op["operationId"]
                .as_str()
                .unwrap_or_else(|| panic!("operationId for {method} {path}"));
            assert!(
                operation_ids.insert(id.to_owned()),
                "duplicate operationId {id}"
            );
            assert!(op["summary"].is_string(), "summary for {method} {path}");
            let responses = op["responses"].as_object().expect("responses");
            assert!(!responses.is_empty(), "responses for {method} {path}");
            assert!(
                responses.keys().any(|code| code.starts_with('2')),
                "2xx response for {method} {path}"
            );
        }
        // Every mutation operation requires session + CSRF.
        for (method, op) in item_obj {
            let is_mutation = matches!(method.as_str(), "put" | "post" | "patch" | "delete")
                && *path != "/api/v1/export/markdown"
                || (method == "post" && *path == "/api/v1/export/markdown");
            if is_mutation {
                assert_eq!(
                    op["security"],
                    json!([{ "sessionCookie": [], "csrf": [] }]),
                    "mutation security for {method} {path}"
                );
            }
        }
    }

    let schemas = doc["components"]["schemas"].as_object().expect("schemas");
    for name in [
        "ErrorResponse",
        "MeetingResponse",
        "SessionStatusResponse",
        "MeetingInfoResponse",
        "SettingsResponse",
        "SettingsPatch",
        "LineageFilters",
        "LineageView",
        "LineageViewsResponse",
        "LineageLayout",
        "LineageResponse",
        "TdocSummary",
        "TdocDetail",
        "DraftDetail",
        "TimelineEvent",
        "MailSummary",
        "MailDetail",
        "MailSourceSummary",
        "CentralMailCursorState",
        "MailSettingsResponse",
        "MailSettingsUpdateRequest",
        "MailPruneSummary",
        "CentralMailConsumeReport",
        "MailBackfillRequest",
        "MailBackfillResponse",
        "DiscoveryItem",
        "Conflict",
        "Assertion",
        "AddAssertionResult",
        "TrackResult",
        "SyncStatus",
        "SyncResponse",
        "FetchResponse",
        "ExcelImportResponse",
        "FinalizeResponse",
        "FinalizeOptions",
        "ExportOptions",
        "ArtifactMetadata",
        "ArtifactOpenOutcome",
        "SessionEventEnvelope",
        "NoteRequest",
        "NotePatch",
        "NodeStatusRequest",
        "NodeHiddenRequest",
        "NotificationSeenRequest",
        "NewAssertion",
        "ResolveConflictRequest",
    ] {
        assert!(schemas.contains_key(name), "missing schema {name}");
    }
    assert_eq!(
        doc["components"]["schemas"]["ErrorResponse"]["required"],
        json!(["error", "message"])
    );
    assert_eq!(
        doc["components"]["schemas"]["ErrorResponse"]["additionalProperties"],
        json!(false)
    );
    let settings_get = &doc["paths"]["/api/v1/settings"]["get"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    assert_eq!(
        settings_get["$ref"],
        "#/components/schemas/SettingsResponse"
    );
    let layout_get = &doc["paths"]["/api/v1/lineage/layout"]["get"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    assert_eq!(layout_get["$ref"], "#/components/schemas/LineageLayout");
    let events_schema =
        &doc["paths"]["/api/v1/events"]["get"]["responses"]["200"]["x-event-data-schema"];
    assert_eq!(
        events_schema["$ref"],
        "#/components/schemas/SessionEventEnvelope"
    );

    // S7-22 shared mail settings and backfill routes are fully documented.
    let mail_settings = &doc["paths"]["/api/v1/mail/settings"];
    assert_eq!(
        mail_settings["get"]["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MailSettingsResponse"
    );
    assert_eq!(
        mail_settings["put"]["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MailSettingsUpdateRequest"
    );
    for code in ["200", "400", "401", "403", "413", "422", "500", "503"] {
        assert!(
            mail_settings["put"]["responses"].get(code).is_some(),
            "PUT mail/settings missing {code}"
        );
    }
    let backfill = &doc["paths"]["/api/v1/mail/backfill"]["post"];
    assert_eq!(
        backfill["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MailBackfillResponse"
    );
    assert_eq!(
        backfill["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MailBackfillRequest"
    );
    assert_eq!(backfill["requestBody"]["required"], false);
    for code in [
        "200", "400", "401", "403", "409", "413", "422", "500", "502", "503",
    ] {
        assert!(
            backfill["responses"].get(code).is_some(),
            "POST mail/backfill missing {code}"
        );
    }
    let mail_settings_response = &doc["components"]["schemas"]["MailSettingsResponse"];
    for field in [
        "sources",
        "count",
        "mail_sources",
        "default_all",
        "selected_sources",
        "client_available",
        "client_error",
        "cursor_state",
        "warnings",
    ] {
        assert!(
            mail_settings_response["properties"].get(field).is_some(),
            "MailSettingsResponse missing {field}"
        );
    }
    let report_fields = [
        "mode",
        "new_messages",
        "examined",
        "backfill",
        "cursor_state",
        "pruned",
    ];
    for field in report_fields {
        assert!(
            doc["components"]["schemas"]["CentralMailConsumeReport"]["properties"]
                .get(field)
                .is_some(),
            "CentralMailConsumeReport missing {field}"
        );
    }
    assert_eq!(
        doc["components"]["schemas"]["MailBackfillResponse"]["required"],
        json!(["operation_id", "report"])
    );
    assert_eq!(
        doc["components"]["schemas"]["MailSourceSummary"]["additionalProperties"],
        json!(false)
    );

    // Shared structural validator refuses malformed documents and accepts this one.
    glue_web::openapi::validate_openapi_document(&doc).expect("valid session OpenAPI");
    glue_web::openapi::validate_no_forbidden_substrings(
        &doc,
        &["http://", "https://", OPERATOR_TOKEN, FOLDER_PASSWORD],
    )
    .expect("no secrets or external URLs");
    let mut invalid = doc.clone();
    invalid["paths"]["/api/v1/mail/backfill"]["post"]["operationId"] = json!("listMail");
    assert!(glue_web::openapi::validate_openapi_document(&invalid).is_err());

    // Normalized golden fixture comparison (info.version normalized).
    let fixture_bytes = fs::read(fixture_path("goldens/session_openapi.json"))
        .expect("session OpenAPI golden fixture");
    let mut fixture_doc = json_body(&fixture_bytes);
    let mut normalized = doc.clone();
    normalized["info"]["version"] = json!("normalized");
    fixture_doc["info"]["version"] = json!("normalized");
    assert_eq!(
        fixture_doc, normalized,
        "OpenAPI document differs from golden"
    );
}

#[tokio::test]
#[ignore]
async fn regenerate_openapi_golden() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    let (status, _, body) = get(router, "/api/v1/openapi.json", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let doc = json_body(&body);
    let compact = serde_json::to_vec(&doc).expect("serialize golden");
    let path = fixture_path("goldens/session_openapi.json");
    fs::write(&path, [compact.as_slice(), b"\n"].concat()).expect("write golden");
}
