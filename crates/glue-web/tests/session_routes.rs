//! Offline integration tests for the Mirko session HTTP router (S6-29).
//!
//! Every test builds temporary portable meeting folders with synthetic
//! fictional data and a synthetic local source tree (no network, no real
//! meeting data, no external commands). Tests cover session app wiring and
//! fail-closed auth, login/logout/CSRF/cookie behavior, legacy `/api/...`
//! reads/writes, artifact streaming/open, live SSE and secret redaction.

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
use glue_web::{build_role_app, build_role_app_with_session, RoleApp, WebError};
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
const DRAFT_BYTES: &[u8] = b"synthetic draft bytes for S6-29";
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
    source_root: PathBuf,
    secret_path: PathBuf,
    internal_socket: PathBuf,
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

fn role_config(
    folder_root: &Path,
    internal_socket: &Path,
    secret_path: &Path,
    secure_cookie: bool,
) -> String {
    format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = {secure_cookie}\ncookie_name = \"glue_session\"\n",
        folder_root.display(),
        internal_socket.display(),
        secret_path.display()
    )
}

fn fixture_with_source(secure_cookie: bool) -> Fixture {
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
    let config = Config::from_toml_str(&role_config(
        &folder_root,
        &internal_socket,
        &secret_path,
        secure_cookie,
    ))
    .expect("session role config");
    let app = build_role_app_with_session(config, Some(runtime)).expect("build session app");
    Fixture {
        _dir: dir,
        root,
        folder_root,
        source_root,
        secret_path,
        internal_socket,
        app,
    }
}

fn fixture() -> Fixture {
    fixture_with_source(false)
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
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");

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
    assert_eq!(
        headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/")
    );
    let cookie = extract_cookie(&headers).expect("rotated session cookie");
    assert_ne!(cookie, anonymous_cookie, "login must rotate session id");
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("Max-Age=43200"), "{set_cookie}");

    let auth = Auth {
        cookie,
        csrf: String::new(),
    };
    let (status, _, body) = get(router, "/api/session", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK, "/api/session: {}", body_text(&body));
    let session = json_body(&body);
    let csrf_token = session["csrf_token"]
        .as_str()
        .expect("csrf token")
        .to_owned();
    assert!(!csrf_token.is_empty());
    Auth {
        cookie: auth.cookie,
        csrf: csrf_token,
    }
}

async fn sync_ok(router: &Router, auth: &Auth) -> Value {
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/sync",
        Some(auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync failed: {}", body_text(&body));
    json_body(&body)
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

#[tokio::test]
async fn wiring_auth_fail_closed_and_route_separation() {
    let fixture = fixture();
    assert!(fixture.app.public.is_none(), "session has no public router");

    // Generic internal role routes stay available and public role routes stay absent.
    let (status, _, body) = get(fixture.router(), "/internal/v1/health", None).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "session");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["session_id"], MEETING_ID);
    assert_eq!(health["healthy"], true);
    assert_eq!(health["process_healthy"], true);

    let (status, _, body) = get(fixture.router(), "/internal/v1/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["role"], "session");
    assert!(manifest["health"]["ok"].as_bool().unwrap());
    assert_eq!(manifest["links"]["status"], "/api/status");

    let (status, _, body) = get(
        fixture.router(),
        "/internal/v1/events?after=0&limit=10",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);

    for path in ["/healthz", "/api/status", "/api/unknown"] {
        let (status, _, _) = get(fixture.router(), path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} must be 404");
    }

    // API reads and mutations require authentication and never reveal state.
    for path in [
        "/api/meeting",
        "/api/health",
        "/api/tdocs",
        "/api/session",
        "/api/settings",
        "/api/events",
        "/api/artifacts/1",
    ] {
        let (status, headers, body) = get(fixture.router(), path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json")));
        let payload = json_body(&body);
        assert_eq!(payload["error"], "operator authentication required");
        assert!(!body_text(&body).contains(OPERATOR_TOKEN));
        assert!(!body_text(&body).contains(FOLDER_PASSWORD));
    }
    let (status, _, _) = api_json(fixture.router(), "POST", "/api/sync", None, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Typed /api/v1 API is also mounted internally and requires auth.
    for path in ["/api/v1/meeting", "/api/v1/openapi.json"] {
        let (status, headers, body) = get(fixture.router(), path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json")));
        let payload = json_body(&body);
        assert_eq!(payload["error"], "unauthorized");
        assert!(payload["message"].is_string());
        assert!(!body_text(&body).contains(OPERATOR_TOKEN));
    }

    // Missing [auth] fails closed for role session.
    let missing_auth_toml = format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        fixture.folder_root.display(),
        fixture.internal_socket.display()
    );
    let config = Config::from_toml_str(&missing_auth_toml).expect("valid config without auth");
    let error = build_role_app(config)
        .err()
        .expect("session without auth must fail");
    assert!(matches!(error, WebError::MissingAuth(_)), "{error}");
    assert!(error.to_string().contains("session"));

    // Missing and empty credentials fail closed.
    let missing_secret = fixture.root.join("missing.token");
    let config = Config::from_toml_str(&role_config(
        &fixture.folder_root,
        &fixture.internal_socket,
        &missing_secret,
        false,
    ))
    .expect("config");
    let error = build_role_app(config).err().expect("missing secret fails");
    assert!(matches!(error, WebError::Credential { .. }), "{error}");
    let empty_secret = fixture.root.join("empty.token");
    fs::write(&empty_secret, "\n").expect("write empty secret");
    let config = Config::from_toml_str(&role_config(
        &fixture.folder_root,
        &fixture.internal_socket,
        &empty_secret,
        false,
    ))
    .expect("config");
    let error = build_role_app(config).err().expect("empty secret fails");
    assert!(matches!(error, WebError::Credential { .. }), "{error}");

    // Missing meeting folder fails runtime construction.
    let missing_folder = fixture.root.join("missing-folder");
    let config = Config::from_toml_str(&role_config(
        &missing_folder,
        &fixture.internal_socket,
        &fixture.secret_path,
        false,
    ))
    .expect("config");
    let error = build_role_app(config).err().expect("missing folder fails");
    assert!(matches!(error, WebError::SessionRuntime(_)), "{error}");

    // Injecting a session runtime for another role is rejected.
    let other_root = tempfile::tempdir().expect("tempdir");
    let source = other_root.path().join("source");
    fs::create_dir_all(&source).expect("source dir");
    let folder = MeetingFolder::create(other_root.path().join("folder"), meeting_config(&source))
        .expect("folder");
    let runtime = SessionRuntime::from_folder(folder).expect("runtime");
    let hub_config = format!(
        "role = \"hub\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\n",
        other_root.path().join("hub-state").display(),
        other_root.path().join("hub-public.sock").display(),
        other_root.path().join("hub-internal.sock").display(),
        fixture.secret_path.display()
    );
    let config = Config::from_toml_str(&hub_config).expect("hub config");
    let error = build_role_app_with_session(config, Some(runtime))
        .err()
        .expect("session runtime for hub rejected");
    assert!(matches!(error, WebError::InvalidConfig(_)), "{error}");

    // A healthy folder works with the default builder too (no injected runtime).
    let secret_path = fixture.secret_path.clone();
    let config = Config::from_toml_str(&role_config(
        &fixture.folder_root,
        &fixture.internal_socket,
        &secret_path,
        true,
    ))
    .expect("config");
    let default_app = build_role_app(config).expect("default session app");
    assert!(default_app.state.session_runtime().is_some());
    assert!(default_app.state.meeting_runtime().is_some());
    let (status, headers, _) = get(&default_app.internal, "/login", None).await;
    assert_eq!(status, StatusCode::OK);
    let set_cookie = only_set_cookie(&headers);
    assert!(
        set_cookie.contains("; Secure"),
        "secure cookie flag: {set_cookie}"
    );
    assert!(set_cookie.contains("Path=/"));
}

#[tokio::test]
async fn session_internal_health_reports_configured_id_and_health_flag() {
    let fixture = fixture();
    let config = Config::from_toml_str(&format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[meetings]\nsession_id = \"SA3_999\"\nsession_slug = \"sa3-999\"\nsession_prefix = \"/sa3-999\"\ncredential_hash = \"test-hash-value\"\nsupervisor_socket = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
        fixture.folder_root.display(),
        fixture.internal_socket.display(),
        fixture.root.join("supervisor.sock").display(),
        fixture.secret_path.display()
    ))
    .expect("session config with meetings section");
    let app = build_role_app(config).expect("build session app");
    // Remove the runtime lock directory so the session status is degraded.
    fs::remove_dir_all(fixture.folder_root.join("logs/locks")).expect("remove lock directory");
    let (status, _, body) = get(&app.internal, "/internal/v1/health", None).await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(&body);
    assert!(!text.contains("test-hash-value"), "{text}");
    let health = json_body(&body);
    assert_eq!(health["role"], "session");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["session_id"], "SA3_999");
    assert_eq!(health["healthy"], false);
    assert_eq!(health["process_healthy"], true);
    assert_eq!(health["status"], "degraded");
}

#[tokio::test]
async fn login_logout_csrf_and_session_endpoint() {
    let fixture = fixture();
    let router = fixture.router();

    // Unauthenticated root redirects to login; API returns JSON 401.
    let (status, headers, _) = get(router, "/", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/login?next=%2F")
    );
    assert_eq!(
        get(router, "/api/meeting", None).await.0,
        StatusCode::UNAUTHORIZED
    );

    // Login page issues an anonymous HttpOnly session with CSRF.
    let (status, headers, body) = send(router, get_request("/login", None)).await;
    assert_eq!(status, StatusCode::OK);
    let html = body_text(&body);
    assert!(html.contains("type=\"password\""));
    assert!(html.contains("name=\"token\""));
    let csrf = extract_csrf(&html);
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Max-Age=43200"));
    assert!(!set_cookie.contains("Secure"));
    let anonymous_cookie = extract_cookie(&headers).expect("anonymous cookie");

    // Missing or wrong CSRF on login is rejected without rotation.
    for form in [
        format!("token={OPERATOR_TOKEN}&_csrf=wrong"),
        format!("token={OPERATOR_TOKEN}"),
    ] {
        let request = Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, anonymous_cookie.as_str())
            .body(Body::from(form))
            .expect("login form");
        let (status, headers, _) = send(router, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(headers.get_all(header::SET_COOKIE).iter().next().is_none());
    }

    // Wrong token: 401, error rendered, session stays anonymous.
    let request = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, anonymous_cookie.as_str())
        .body(Body::from(format!("token=wrong&_csrf={csrf}")))
        .expect("login form");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let html = body_text(&body);
    assert!(html.contains("Invalid operator token."));
    assert!(!html.contains("action=\"/logout\""));
    assert!(headers.get_all(header::SET_COOKIE).iter().next().is_none());

    // Successful login rotates the session cookie and redirects.
    let request = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, anonymous_cookie.as_str())
        .body(Body::from(format!("token={OPERATOR_TOKEN}&_csrf={csrf}")))
        .expect("login form");
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let rotated_cookie = extract_cookie(&headers).expect("rotated cookie");
    assert_ne!(rotated_cookie, anonymous_cookie);
    let mut auth = Auth {
        cookie: rotated_cookie,
        csrf: String::new(),
    };

    // Authenticated root renders shell/logout; /api/session exposes CSRF.
    let (status, _, body) = get(router, "/", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let home_html = body_text(&body);
    assert!(home_html.contains("action=\"/logout\""));
    assert!(home_html.contains(">operator<"));
    let (status, _, body) = get(router, "/api/session", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let session = json_body(&body);
    assert_eq!(session["authenticated"], true);
    assert_eq!(session["role"], "session");
    assert_eq!(session["meeting_id"], MEETING_ID);
    assert_eq!(session["finalized"], false);
    assert!(session["health"].is_object());
    assert!(session["sync"].is_object());
    auth.csrf = session["csrf_token"].as_str().expect("csrf").to_owned();
    assert!(!body_text(&body).contains(FOLDER_PASSWORD));
    assert!(!body_text(&body).contains(OPERATOR_TOKEN));

    // Authenticated read succeeds.
    let (status, _, body) = get(router, "/api/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], MEETING_ID);

    // Mutations require CSRF: missing/wrong reject 403; header/query/body work.
    let patch = json!({"ui": {"bar_color": "#101010"}});
    let (status, _, _) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        None,
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        Some("wrong"),
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["ui"]["bar_color"], "#101010");

    // `_csrf` query parameter is accepted.
    let query = format!("/api/settings?_csrf={}", auth.csrf);
    let patch = json!({"ui": {"bar_color": "#202020"}});
    let (status, _, body) = api_json(router, "PUT", &query, Some(&auth), None, Some(&patch)).await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["ui"]["bar_color"], "#202020");

    // JSON body `_csrf` is accepted and stripped before typed validation.
    let patch = json!({"_csrf": auth.csrf, "ui": {"bar_color": "#303030"}});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        None,
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["ui"]["bar_color"], "#303030");

    // Logout requires CSRF, clears the cookie and invalidates the session.
    let request = Request::builder()
        .method("POST")
        .uri("/logout")
        .header(header::COOKIE, auth.cookie.as_str())
        .body(Body::empty())
        .expect("logout request");
    let (status, _, _) = send(router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        get(router, "/api/meeting", Some(&auth)).await.0,
        StatusCode::OK
    );
    let request = Request::builder()
        .method("POST")
        .uri("/logout")
        .header(header::COOKIE, auth.cookie.as_str())
        .header("x-csrf-token", auth.csrf.as_str())
        .body(Body::empty())
        .expect("logout request");
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cleared = only_set_cookie(&headers);
    assert!(cleared.contains("glue_session=;"), "{cleared}");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(
        get(router, "/api/meeting", Some(&auth)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, headers, _) = get(router, "/", Some(&auth)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/login?next=%2F")
    );
}

#[tokio::test]
async fn legacy_read_routes_and_redaction() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;

    let sync = sync_ok(router, &auth).await;
    assert_eq!(sync["status"], "ok");
    assert_eq!(sync["health"], "ok");
    assert!(sync["errors"].as_array().is_some_and(Vec::is_empty));

    // Internal session status reflects live runtime counts and freshness.
    let internal_status = json_body(&get(router, "/internal/v1/status", None).await.2);
    assert_eq!(internal_status["role"], "session");
    assert_eq!(internal_status["health"]["ok"], true);
    assert!(internal_status["data"]["counts"]["tdocs"].as_u64().unwrap() >= 3);
    assert!(
        internal_status["data"]["counts"]["artifacts"]
            .as_u64()
            .unwrap()
            >= 3
    );
    assert!(internal_status["data"]["updated_at"].is_string());
    assert!(!internal_status["capabilities"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(sync["fetched"], 2);
    assert_eq!(sync["deferred"], 1);
    assert_eq!(sync["agenda"], "ingested");
    assert_eq!(sync["excel"], "ingested");

    // Synthetic read-model extras: tracked flag, mail, agenda mail, provisional
    // discovery item, filename hint and an open conflict row.
    let folder = fixture.folder();
    let body_hash = {
        let blobs = BlobStore::new(folder.blobs_dir());
        let info = blobs
            .add_bytes(b"Please review the fictional CR.")
            .expect("add blob");
        info.hash
    };
    {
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

    // Legacy /api/meeting shape and no secret exposure.
    let (status, headers, body) = get(router, "/api/meeting", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let meeting = json_body(&body);
    assert_eq!(
        meeting,
        json!({
            "schema_version": 1,
            "id": MEETING_ID,
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "hours": {"start": "09:00", "end": "18:00"},
            "tdoc_series_prefix": "S3-26",
            "source_kind": "local",
            "endpoint": format!("ftp://local.invalid:21{}", fixture.source_root.display()),
            "bar_color": "#123456"
        })
    );
    assert!(!body_text(&body).contains(FOLDER_PASSWORD));
    assert!(!body_text(&body).contains("password"));
    assert!(headers.get("x-content-type-options").is_some());

    // Legacy /api/health shape.
    let (status, _, body) = get(router, "/api/health", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({
            "status": "ok",
            "meeting_id": MEETING_ID,
            "schema_version": 1,
            "database": "ok"
        })
    );

    // TDoc list and filters.
    let (status, _, body) = get(router, "/api/tdocs", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let tdocs = json_body(&body);
    let numbers: Vec<&str> = tdocs
        .as_array()
        .expect("tdoc array")
        .iter()
        .filter_map(|item| item["tdoc_number"].as_str())
        .collect();
    assert!(numbers.contains(&"S3-269001"));
    assert!(numbers.contains(&"S3-269002"));
    assert!(numbers.contains(&"S3-269999"));

    let tracked = json_body(&get(router, "/api/tdocs?tracked=true", Some(&auth)).await.2);
    assert_eq!(tracked.as_array().unwrap().len(), 1);
    assert_eq!(tracked[0]["tdoc_number"], "S3-269001");
    let untracked = json_body(&get(router, "/api/tdocs?tracked=false", Some(&auth)).await.2);
    assert!(untracked
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["tdoc_number"] != "S3-269001"));
    let agenda = json_body(&get(router, "/api/tdocs?agenda=5.2", Some(&auth)).await.2);
    assert!(agenda
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["agenda_item"] == "5.2"));
    let agreed = json_body(&get(router, "/api/tdocs?state=agreed", Some(&auth)).await.2);
    assert!(!agreed.as_array().unwrap().is_empty());
    let bad_bool = get(router, "/api/tdocs?tracked=maybe", Some(&auth)).await;
    assert_eq!(bad_bool.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(json_body(&bad_bool.2)["detail"].is_string());

    // TDoc detail + timeline + 404s.
    let (status, _, body) = get(router, "/api/tdocs/S3-269001", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let detail = json_body(&body);
    assert_eq!(detail["tdoc_number"], "S3-269001");
    assert_eq!(detail["is_tracked"], true);
    assert_eq!(detail["has_conflict"], true);
    assert!(detail["artifacts"].is_array());
    assert!(detail["emails"].is_array());
    assert_eq!(
        detail["emails"][0]["subject"],
        "[SA3#900][S3-269001] CR on fictional interface"
    );
    assert!(detail["assertions"].is_array());
    assert_eq!(
        get(router, "/api/tdocs/S3-999999", Some(&auth)).await.0,
        StatusCode::NOT_FOUND
    );

    let (status, _, body) = get(router, "/api/tdocs/S3-269001/timeline", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let timeline = json_body(&body);
    let timeline = timeline.as_array().expect("timeline array");
    assert!(!timeline.is_empty());
    assert_eq!(timeline[0]["sequence"], 0);
    assert_eq!(
        get(router, "/api/tdocs/S3-999999/timeline", Some(&auth))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Draft detail 404 before/after fetch is checked in mutation tests too.
    assert_eq!(
        get(router, "/api/drafts/999999", Some(&auth)).await.0,
        StatusCode::NOT_FOUND
    );

    // Lineage defaults/filters.
    let (status, _, body) = get(router, "/api/lineage?tracked=true", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let lineage = json_body(&body);
    assert!(lineage["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["tdoc_number"] == "S3-269001"));
    assert!(lineage["edges"].is_array());
    let with_drafts = json_body(
        &get(router, "/api/lineage?include_drafts=true", Some(&auth))
            .await
            .2,
    );
    assert!(with_drafts["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["node_kind"] == "draft"));
    assert_eq!(
        get(router, "/api/lineage?include_inactive=bad", Some(&auth))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Lineage views empty list.
    let (status, _, body) = get(router, "/api/lineage-views", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"views": [], "active_id": null}));

    // Mail list/search/detail and 404.
    let (status, _, body) = get(router, "/api/mail?tdoc=S3-269001", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let mail = json_body(&body);
    assert_eq!(mail.as_array().unwrap().len(), 1);
    assert_eq!(mail[0]["message_id"], "mail-1@example.invalid");
    let email_id = mail[0]["id"].as_i64().expect("email id");
    let detail = json_body(
        &get(router, &format!("/api/mail/{email_id}"), Some(&auth))
            .await
            .2,
    );
    assert_eq!(detail["body"], "Please review the fictional CR.");
    let searched = json_body(&get(router, "/api/mail?q=review", Some(&auth)).await.2);
    assert_eq!(searched.as_array().unwrap().len(), 1);
    let by_agenda = json_body(&get(router, "/api/mail?agenda=5.1", Some(&auth)).await.2);
    assert_eq!(by_agenda.as_array().unwrap().len(), 2);
    assert_eq!(
        get(router, "/api/mail/999999", Some(&auth)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(router, "/api/mail?limit=0", Some(&auth)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(router, "/api/mail?limit=not-a-number", Some(&auth))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Discovery includes provisional, filename hint and agenda mail evidence.
    let discovery = json_body(&get(router, "/api/discovery", Some(&auth)).await.2);
    let kinds: Vec<&str> = discovery
        .as_array()
        .expect("discovery array")
        .iter()
        .filter_map(|item| item["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"provisional_tdoc"), "{kinds:?}");
    assert!(kinds.contains(&"filename_hint"), "{kinds:?}");
    assert!(kinds.contains(&"agenda_mail"), "{kinds:?}");

    // Conflicts default open and explicit filters.
    let conflicts = json_body(&get(router, "/api/conflicts", Some(&auth)).await.2);
    let open_conflicts = conflicts.as_array().expect("conflict array");
    assert!(open_conflicts.iter().any(|item| {
        item["status"] == "open"
            && item["subject_ref"] == "S3-269001"
            && item["predicate"] == "decision"
    }));
    let resolved = json_body(
        &get(router, "/api/conflicts?status=resolved", Some(&auth))
            .await
            .2,
    );
    assert_eq!(resolved.as_array().unwrap().len(), 0);
    let all = json_body(
        &get(router, "/api/conflicts?status=all", Some(&auth))
            .await
            .2,
    );
    assert_eq!(all.as_array().unwrap().len(), open_conflicts.len());

    // Log, notifications and sync status.
    let log = json_body(&get(router, "/api/log?limit=10", Some(&auth)).await.2);
    assert!(log.is_array());
    let notifications = json_body(
        &get(router, "/api/notifications?limit=10", Some(&auth))
            .await
            .2,
    );
    assert!(notifications.is_array());
    assert_eq!(
        get(router, "/api/notifications?limit=0", Some(&auth))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let sync_status = json_body(&get(router, "/api/sync/status", Some(&auth)).await.2);
    assert_eq!(
        sync_status["endpoint"],
        format!("ftp://local.invalid:21{}", fixture.source_root.display())
    );
    assert_eq!(sync_status["interval_s"], 45);
    assert_eq!(sync_status["mode"], "meeting");
    assert_eq!(sync_status["health"], "ok");
    assert_eq!(sync_status["counts"]["emails"], 2);
    assert!(sync_status["counts"]["open_conflicts"].as_i64().unwrap() >= 1);
    assert!(sync_status["refresh"]["agenda"].is_string());

    // Export Markdown response shape.
    let (status, headers, body) = get(router, "/api/export/markdown", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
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
    let markdown = body_text(&body);
    assert!(markdown.contains("S3-269001"));
    let untracked_md = get(
        router,
        "/api/export/markdown?tracked_only=false",
        Some(&auth),
    )
    .await;
    assert_eq!(untracked_md.0, StatusCode::OK);
    assert!(body_text(&untracked_md.2).contains("S3-269002"));
    assert_eq!(
        get(
            router,
            "/api/export/markdown?include_mail=maybe",
            Some(&auth)
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Settings view is redacted and exposes configured flags only.
    let (status, _, body) = get(router, "/api/settings", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let settings = json_body(&body);
    assert_eq!(settings["meeting"]["id"], MEETING_ID);
    assert_eq!(settings["source"]["kind"], "local");
    assert_eq!(settings["source"]["password_configured"], true);
    assert_eq!(settings["source"]["credential_configured"], true);
    assert_eq!(settings["source"]["tls"], "none");
    assert_eq!(settings["paths"]["excel"], EXCEL_FILENAME);
    assert_eq!(settings["poll"]["meeting_interval_s"], 45);
    assert_eq!(settings["ui"]["bar_color"], "#123456");
    let settings_text = body_text(&body);
    assert!(!settings_text.contains(FOLDER_PASSWORD));
    assert!(!settings_text.contains("\"password\""));
    assert!(!settings_text.contains("\"password_env\""));
}

#[tokio::test]
async fn mutations_write_routes_and_error_statuses() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;

    // Holding the session resource lock returns 409 without creating work.
    let lock_dir = fixture.folder_root.join("logs/locks");
    let held = ResourceLock::try_acquire(&lock_dir, "session")
        .expect("acquire test lock")
        .expect("lock available");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/sync",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{}", body_text(&body));
    let locked = json_body(&body);
    assert_eq!(locked["error"], "locked");
    assert_eq!(locked["resource"], "session");
    drop(held);

    // Sync then track/untrack.
    let sync = sync_ok(router, &auth).await;
    assert_eq!(sync["status"], "ok");
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/tdocs/S3-269001/track",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        json_body(&body),
        json!({"tdoc_number": "S3-269001", "is_tracked": true})
    );
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    assert_eq!(detail["is_tracked"], true);
    let (status, _, body) = api_json(
        router,
        "DELETE",
        "/api/tdocs/S3-269001/track",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        json_body(&body),
        json!({"tdoc_number": "S3-269001", "is_tracked": false})
    );
    for method in ["POST", "DELETE"] {
        let (status, _, _) = api_json(
            router,
            method,
            "/api/tdocs/S3-999999/track",
            Some(&auth),
            Some(&auth.csrf),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // Notes CRUD on a TDoc, blank/invalid errors and audit log.
    let note_body = json!({"target_kind": "tdoc", "target_ref": "S3-269001", "body": "Support this fictional CR."});
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&note_body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let note = json_body(&body);
    let note_id = note["id"].as_i64().expect("note id");
    assert_eq!(note["body"], "Support this fictional CR.");
    assert_eq!(note["source"], "user");
    assert!(note["author"].is_null());
    assert_eq!(
        json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2)["notes_count"],
        1
    );
    let (status, _, body) = api_json(
        router,
        "PATCH",
        &format!("/api/notes/{note_id}"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"body": "Edited note."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["body"], "Edited note.");
    let log = json_body(&get(router, "/api/log", Some(&auth)).await.2);
    let actions: Vec<&str> = log
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["action"].as_str())
        .collect();
    assert_eq!(actions.first(), Some(&"note_updated"));
    assert!(actions.contains(&"note_created"));
    assert!(actions.contains(&"track"));
    assert!(actions.contains(&"untrack"));
    let blank = json!({"target_kind": "tdoc", "target_ref": "S3-269001", "body": "   "});
    let (status, _, _) = api_json(
        router,
        "POST",
        "/api/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&blank),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let missing = json!({"target_kind": "tdoc", "target_ref": "S3-999999", "body": "x"});
    let (status, _, _) = api_json(
        router,
        "POST",
        "/api/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&missing),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let bad_draft_ref = json!({"target_kind": "draft", "target_ref": "not-an-id", "body": "x"});
    let (status, _, _) = api_json(
        router,
        "POST",
        "/api/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&bad_draft_ref),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _, _) = api_json(
        router,
        "DELETE",
        &format!("/api/notes/{note_id}"),
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = api_json(
        router,
        "DELETE",
        &format!("/api/notes/{note_id}"),
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2)["notes_count"],
        0
    );

    // Node status and hidden flags.
    let status_body =
        json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Support"});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&status_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(
        json_body(&body),
        json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Support"})
    );
    assert_eq!(
        json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2)["node_status"],
        "Support"
    );
    let clear_body = json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": null});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&clear_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json_body(&body)["status"].is_null());
    let invalid_status =
        json!({"target_kind": "tdoc", "target_ref": "S3-269001", "status": "Nope"});
    let (status, _, _) = api_json(
        router,
        "PUT",
        "/api/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&invalid_status),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let missing_status =
        json!({"target_kind": "tdoc", "target_ref": "S3-999999", "status": "Support"});
    let (status, _, _) = api_json(
        router,
        "PUT",
        "/api/status",
        Some(&auth),
        Some(&auth.csrf),
        Some(&missing_status),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let hidden_body = json!({"target_kind": "tdoc", "target_ref": "S3-269001", "hidden": true});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/hidden",
        Some(&auth),
        Some(&auth.csrf),
        Some(&hidden_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["hidden"], true);
    assert_eq!(
        json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2)["is_hidden"],
        true
    );
    let shown_body = json!({"target_kind": "tdoc", "target_ref": "S3-269001", "hidden": false});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/hidden",
        Some(&auth),
        Some(&auth.csrf),
        Some(&shown_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["hidden"], false);

    // Conflict/assertion lifecycle.
    let assertion_body = json!({
        "subject_ref": "S3-269002",
        "predicate": "decision",
        "value": "Revised",
        "detail": "fictional manual read"
    });
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/assertions",
        Some(&auth),
        Some(&auth.csrf),
        Some(&assertion_body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let assertion = json_body(&body);
    let assertion_id = assertion["id"].as_i64().expect("assertion id");
    assert_eq!(assertion["source"], "user");
    // HTML decision on S3-269002 is Agreed -> open decision conflict.
    let conflicts = json_body(&get(router, "/api/conflicts", Some(&auth)).await.2);
    let conflict = conflicts
        .as_array()
        .expect("conflicts")
        .iter()
        .find(|item| item["subject_ref"] == "S3-269002")
        .expect("decision conflict")
        .clone();
    let conflict_id = conflict["id"].as_i64().expect("conflict id");

    let (status, _, body) = api_json(
        router,
        "PATCH",
        &format!("/api/assertions/{assertion_id}"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"muted": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["muted"], true);
    assert_eq!(
        api_json(
            router,
            "PATCH",
            "/api/assertions/999999",
            Some(&auth),
            Some(&auth.csrf),
            Some(&json!({"active": false})),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let invalid_assertion = json!({
        "subject_ref": "S3-269002",
        "predicate": "not-a-predicate",
        "value": "x"
    });
    assert_eq!(
        api_json(
            router,
            "POST",
            "/api/assertions",
            Some(&auth),
            Some(&auth.csrf),
            Some(&invalid_assertion),
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let invalid_confidence = json!({
        "subject_ref": "S3-269002",
        "predicate": "decision",
        "value": "x",
        "confidence": 2.0
    });
    assert_eq!(
        api_json(
            router,
            "POST",
            "/api/assertions",
            Some(&auth),
            Some(&auth.csrf),
            Some(&invalid_confidence),
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let resolve_body = json!({"resolution": "keep_mine", "note": "SA3 agreed to revise"});
    let (status, _, body) = api_json(
        router,
        "POST",
        &format!("/api/conflicts/{conflict_id}/resolve"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&resolve_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let resolved = json_body(&body);
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["resolution"], "SA3 agreed to revise");
    assert!(resolved["resolved_at"].is_string());
    let (status, _, _) = api_json(
        router,
        "POST",
        &format!("/api/conflicts/{conflict_id}/resolve"),
        Some(&auth),
        Some(&auth.csrf),
        Some(&resolve_body),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _, _) = api_json(
        router,
        "POST",
        "/api/conflicts/999999/resolve",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"resolution": "repair"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Notifications seen accepts refs and reports unique non-empty count.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/notifications/seen",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"refs": ["ref-a", "ref-b", "ref-a", " "]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body), json!({"marked": 2}));

    // Fetch deferred draft, then read draft detail and add a draft note.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/tdocs/S3-269001/fetch?lineage=false",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let fetched = json_body(&body);
    assert_eq!(fetched["tdoc_number"], "S3-269001");
    assert_eq!(fetched["fetched"], 1);
    assert_eq!(fetched["artifacts"][0], DRAFT_269001);
    assert_eq!(fetched["failures"], json!([]));
    assert_eq!(
        api_json(
            router,
            "POST",
            "/api/tdocs/S3-999999/fetch",
            Some(&auth),
            Some(&auth.csrf),
            None,
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    let draft_artifact = detail["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["logical_path"] == DRAFT_269001)
        .expect("draft artifact");
    let draft_id = draft_artifact["id"].as_i64().expect("draft id");
    assert!(draft_artifact["blob_hash"].is_string());
    let (status, _, body) = get(router, &format!("/api/drafts/{draft_id}"), Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let draft = json_body(&body);
    assert_eq!(draft["tdoc_number"], "S3-269001");
    assert_eq!(draft["logical_path"], DRAFT_269001);
    let draft_note = json!({"target_kind": "draft", "target_ref": draft_id.to_string(), "body": "Check draft title."});
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/notes",
        Some(&auth),
        Some(&auth.csrf),
        Some(&draft_note),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json_body(&body)["target_kind"], "draft");
    let draft = json_body(
        &get(router, &format!("/api/drafts/{draft_id}"), Some(&auth))
            .await
            .2,
    );
    assert_eq!(draft["notes"][0]["body"], "Check draft title.");

    // Settings patch: editable fields, write-only password, no secret leak,
    // unknown/immutable/validation errors and raw unknown key preservation.
    let patch = json!({
        "meeting": {"title": "SA3#900 Renamed Fictional"},
        "source": {"host": "ftps.example.invalid", "password": {"set": UPDATED_PASSWORD}},
        "poll": {"meeting_interval_s": 30, "idle_interval_s": 120, "auto_sync": false},
        "sync": {"lazy_drafts": false},
        "ui": {"bar_color": "#2457c5"}
    });
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&patch),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let updated = json_body(&body);
    assert_eq!(updated["meeting"]["title"], "SA3#900 Renamed Fictional");
    assert_eq!(updated["source"]["host"], "ftps.example.invalid");
    assert_eq!(updated["source"]["password_configured"], true);
    assert_eq!(updated["poll"]["meeting_interval_s"], 30);
    assert_eq!(updated["poll"]["idle_interval_s"], 120);
    assert_eq!(updated["poll"]["auto_sync"], false);
    assert_eq!(updated["sync"]["lazy_drafts"], false);
    assert_eq!(updated["ui"]["bar_color"], "#2457c5");
    let updated_text = body_text(&body);
    assert!(!updated_text.contains(UPDATED_PASSWORD));
    assert!(!updated_text.contains(FOLDER_PASSWORD));
    // Reads load the fresh persisted config.
    assert_eq!(
        json_body(&get(router, "/api/meeting", Some(&auth)).await.2)["title"],
        "SA3#900 Renamed Fictional"
    );
    let raw_config: Value = serde_json::from_str(
        &fs::read_to_string(fixture.folder_root.join("meeting.json")).unwrap(),
    )
    .expect("meeting.json");
    assert_eq!(raw_config["custom"], json!({"keep": true}));
    assert_eq!(raw_config["source"]["password"], UPDATED_PASSWORD);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(fixture.folder_root.join("meeting.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Clear password; response still redacted.
    let clear = json!({"source": {"password": "clear"}});
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&clear),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cleared = json_body(&body);
    assert_eq!(cleared["source"]["password_configured"], false);
    assert_eq!(cleared["source"]["credential_configured"], false);
    assert!(!body_text(&body).contains(UPDATED_PASSWORD));

    for (payload, label) in [
        (json!({"source": {"host": "bad host"}}), "invalid host"),
        (
            json!({"meeting": {"id": "SA3#999"}}),
            "immutable meeting.id",
        ),
        (json!({"unknown": true}), "unknown field"),
        (
            json!({"source": {"password": "literal"}}),
            "invalid password form",
        ),
    ] {
        let (status, _, body) = api_json(
            router,
            "PUT",
            "/api/settings",
            Some(&auth),
            Some(&auth.csrf),
            Some(&payload),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{label}: {}",
            body_text(&body)
        );
        assert!(json_body(&body)["detail"].is_string(), "{label}");
        assert!(!body_text(&body).contains(FOLDER_PASSWORD), "{label}");
        assert!(!body_text(&body).contains(UPDATED_PASSWORD), "{label}");
    }

    // Lineage views replacement, validation and persistence.
    let views_payload = json!({
        "views": [
            {
                "id": "lineage-1",
                "label": "Agenda 5.1",
                "filters": {
                    "agenda": ["5.1"],
                    "type": ["CR"],
                    "state": ["Agreed"],
                    "source": ["Firma Alpha"],
                    "tracked": true,
                    "include_ephemeral": false,
                    "hide_withdrawn": true,
                    "hide_not_treated": true,
                    "hide_unknown": true,
                    "show_hidden": true
                }
            },
            {"id": "tracked", "label": "Tracked only", "filters": {"tracked": true}}
        ],
        "active_id": "tracked"
    });
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/lineage-views",
        Some(&auth),
        Some(&auth.csrf),
        Some(&views_payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let saved_views = json_body(&body);
    assert_eq!(saved_views["active_id"], "tracked");
    assert_eq!(saved_views["views"].as_array().unwrap().len(), 2);
    assert_eq!(
        json_body(&get(router, "/api/lineage-views", Some(&auth)).await.2),
        saved_views
    );
    let bad_views = json!({
        "views": [{"id": "lineage-1", "label": "Bad"}],
        "active_id": "missing"
    });
    let (status, _, body) = api_json(
        router,
        "PUT",
        "/api/lineage-views",
        Some(&auth),
        Some(&auth.csrf),
        Some(&bad_views),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body_text(&body).contains("ui.active_lineage_view"));
    let unknown_views = json!({"views": [], "unknown": 1});
    assert_eq!(
        api_json(
            router,
            "PUT",
            "/api/lineage-views",
            Some(&auth),
            Some(&auth.csrf),
            Some(&unknown_views),
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Excel upload: raw body, filename validation, empty/parse errors and config update.
    let workbook = fs::read(fixture_path("agenda/allocation_synthetic.xlsx")).expect("workbook");
    let upload_path = "/api/import/excel?filename=TDoc_List_Meeting_SA3%23900.xlsx";
    let (status, _, body) = api_raw(
        router,
        "POST",
        upload_path,
        Some(&auth),
        Some(&auth.csrf),
        "application/octet-stream",
        &workbook,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let uploaded = json_body(&body);
    assert_eq!(uploaded["status"], "ingested");
    assert_eq!(uploaded["path"], "TDoc_List_Meeting_SA3#900.xlsx");
    assert!(uploaded["row_count"].as_u64().unwrap() > 0);
    assert_eq!(
        fs::read(
            fixture
                .folder_root
                .join("imports/TDoc_List_Meeting_SA3#900.xlsx")
        )
        .expect("saved import"),
        workbook
    );
    assert_eq!(
        json_body(&get(router, "/api/settings", Some(&auth)).await.2)["paths"]["excel"],
        "TDoc_List_Meeting_SA3#900.xlsx"
    );
    for (path, payload, expected) in [
        (
            "/api/import/excel?filename=../evil.xlsx",
            workbook.as_slice(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/import/excel?filename=bad.txt",
            workbook.as_slice(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/import/excel?filename=empty.xlsx",
            b"".as_slice(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/import/excel?filename=broken.xlsx",
            b"not a zip workbook".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, _, body) = api_raw(
            router,
            "POST",
            path,
            Some(&auth),
            Some(&auth.csrf),
            "application/octet-stream",
            payload,
        )
        .await;
        assert_eq!(status, expected, "{path}: {}", body_text(&body));
    }

    // Finalize and export Markdown.
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/finalize",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let finalized = json_body(&body);
    assert_eq!(finalized["status"], "finalized");
    assert!(finalized["export_path"]
        .as_str()
        .is_some_and(|path| path.starts_with("exports/mirko-")));
    assert!(finalized["mirror_links"].as_u64().is_some());
    assert!(finalized["finalized_at"].is_string());
    assert_eq!(
        json_body(&get(router, "/api/session", Some(&auth)).await.2)["finalized"],
        true
    );
    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/finalize?include_mail=true",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"include_mail": false, "mirror": false, "_csrf": auth.csrf})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    assert_eq!(json_body(&body)["status"], "finalized");

    let (status, _, body) = get(router, "/api/export/markdown", Some(&auth)).await;
    assert_eq!(status, StatusCode::OK);
    let markdown = body_text(&body);
    assert!(markdown.contains("SA3#900 Renamed Fictional"));
    assert!(markdown.contains("S3-269001"));
}

#[tokio::test]
async fn artifact_stream_range_and_allowlisted_open() {
    let fixture = fixture();
    let router = fixture.router();
    let auth = fixture.login().await;
    sync_ok(router, &auth).await;

    let (status, _, body) = api_json(
        router,
        "POST",
        "/api/tdocs/S3-269001/fetch?lineage=false",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));

    let detail = json_body(&get(router, "/api/tdocs/S3-269001", Some(&auth)).await.2);
    let artifact = detail["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["logical_path"] == DRAFT_269001)
        .expect("draft artifact")
        .clone();
    let artifact_id = artifact["id"].as_i64().expect("artifact id");

    // Full blob streamed with content type and content disposition.
    let (status, headers, body) = get(
        router,
        &format!("/api/artifacts/{artifact_id}"),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, DRAFT_BYTES);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    );
    let disposition = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .expect("content disposition");
    assert!(
        disposition.starts_with("attachment; filename=\""),
        "{disposition}"
    );
    assert!(
        disposition.contains("draft_S3-269001-r1.docx"),
        "{disposition}"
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

    // Byte range requests use the S6-28 bounded range reader.
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/artifacts/{artifact_id}"))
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
        .uri(format!("/api/artifacts/{artifact_id}"))
        .header(header::COOKIE, auth.cookie.as_str())
        .header(header::RANGE, "bytes=7-")
        .body(Body::empty())
        .expect("range request");
    let (status, _, body) = send(router, request).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &DRAFT_BYTES[7..]);
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/artifacts/{artifact_id}"))
        .header(header::COOKIE, auth.cookie.as_str())
        .header(header::RANGE, "bytes=99999-")
        .body(Body::empty())
        .expect("range request");
    let (status, headers, body) = send(router, request).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes */{}", DRAFT_BYTES.len()).as_str())
    );
    assert!(json_body(&body)["detail"].is_string());

    // Unknown or non-authenticated artifacts.
    assert_eq!(
        get(router, "/api/artifacts/999999", Some(&auth)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(router, &format!("/api/artifacts/{artifact_id}"), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    // Allow-listed open is headless/unavailable without shelling out.
    let (status, _, body) = get(
        router,
        &format!("/api/artifacts/{artifact_id}/open"),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({
            "status": "unavailable",
            "artifact_id": artifact_id,
            "relative_path": null,
            "reason": "headless"
        })
    );
    assert_eq!(
        get(router, "/api/artifacts/999999/open", Some(&auth))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Non-allow-listed kind/extension and missing blob are rejected.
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
    assert_eq!(
        get(router, "/api/artifacts/901/open", Some(&auth)).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, _, body) = get(router, "/api/artifacts/902", Some(&auth)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{}", body_text(&body));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_live_stream_resume_and_disconnect() {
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

    // Unauthorized SSE request is a JSON 401, not an event stream.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut unauthorized = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect");
        unauthorized
            .write_all(b"GET /api/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write unauth SSE");
        let mut raw = Vec::new();
        unauthorized.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 401"), "{text}");
        assert!(text.contains("operator authentication required"));
    }

    // Connect SSE, read the initial ready event, then trigger a live operation.
    let mut stream = raw_sse_request(&socket_path, "/api/events", &auth.cookie).await;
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

    let (status, _, body) = api_json(
        fixture.router(),
        "POST",
        "/api/finalize",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let frames = read_sse_frames(&mut stream, &mut raw, 2).await;
    let event = &frames[1];
    assert_eq!(event["kind"], "meeting.finalize");
    assert_eq!(event["source"], "meeting");
    assert_eq!(event["severity"], "info");
    assert!(event["id"].as_i64().is_some());
    let event_id = event["id"].as_i64().expect("event id");
    let raw_text = String::from_utf8_lossy(&raw);
    assert!(
        raw_text.contains(&format!("id: {event_id}\nevent: change")),
        "{raw_text}"
    );
    drop(stream);

    // Resume with Last-Event-ID: existing finalized event is not replayed, and
    // a new operation is delivered live.
    use tokio::io::AsyncWriteExt;
    let mut resumed = tokio::net::UnixStream::connect(&socket_path)
        .await
        .expect("connect resumed SSE");
    let request = format!(
        "GET /api/events?after=0 HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nCookie: {}\r\nLast-Event-ID: {event_id}\r\n\r\n",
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
        fixture.router(),
        "POST",
        "/api/finalize?mirror=false",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = read_sse_frames(&mut resumed, &mut raw_resumed, 2).await;
    let second_id = frames[1]["id"].as_i64().expect("second event id");
    assert!(
        second_id > event_id,
        "expected only newer event: {frames:?}"
    );
    assert_eq!(frames[1]["kind"], "meeting.finalize");
    drop(resumed);

    // Dropping connections cleanly shuts the listener down and removes the socket.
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
