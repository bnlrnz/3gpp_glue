//! Offline integration tests for session-side shared-mail settings and UI
//! (S7-22): read-only global sources, session `mail_sources` selection,
//! backfill/cursor status, central backfill trigger, auth/CSRF, prefix-aware
//! links/redirects and persistence.
//!
//! All fixtures are temporary synthetic meeting folders and a temporary
//! central mail store with a store-backed fake client; no network, real
//! services or real mail are used.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::consumer::{
    load_central_mail_state, CentralMailClient, CentralMailClientError, CentralMailCursorState,
    CentralOccurrencePage, CentralOccurrenceQuery, CENTRAL_MAIL_STATE_KEY,
};
use glue_meetings::mail::source::{MailParseOptions, MailSourceKind, RawMailMessage};
use glue_meetings::mail::sources::{
    add_source, list_sources, record_scan_result, MailSource, MailSourceInput, ScanResultInput,
};
use glue_meetings::mail::store::{
    CentralMailStore, NewCentralMessage, NewMailTag, TaggedOccurrence,
};
use glue_meetings::policy::{find_meeting_tags, TagMatchMode};
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::settings::update_mail_sources;
use glue_meetings::supervisor::credentials::{hash_password_with_params, Pbkdf2Params};
use glue_meetings::transport::LocalMeetingTransport;
use glue_web::state::AppState;
use glue_web::{build_role_app_with_session, RoleApp};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-session-mail-operator-token";
const HASH_PASSWORD: &str = "session-mail-hash-password";
const FOLDER_PASSWORD: &str = "folder-secret-never-display";
const SECRET_BODY_ALPHA: &str = "SECRET-BODY-ALPHA synthetic content";
const SECRET_BODY_BETA: &str = "SECRET-BODY-BETA synthetic content";
const SECRET_BODY_GAMMA: &str = "SECRET-BODY-GAMMA synthetic content";
const MEETING_ID: &str = "SA3#900";
const T0: &str = "2026-10-12T09:00:00Z";
const T1_SCAN: &str = "2026-10-12T09:05:00Z";
const T2_SCAN: &str = "2026-10-12T09:10:00Z";
const FIXED_NOW: &str = "2026-10-16T12:00:00Z";

// ---------------------------------------------------------------------------
// Fixture and store-backed fake central client
// ---------------------------------------------------------------------------

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FIXED_NOW)
        .expect("fixed timestamp")
        .with_timezone(&Utc)
}

fn hash_for(password: &str) -> String {
    hash_password_with_params(password, Pbkdf2Params::new(1_000).expect("iterations"))
        .expect("hash password")
        .into_string()
}

fn meeting_config(source_root: &Path, mail_sources: &[&str]) -> Value {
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
        "meeting_tags": [MEETING_ID],
        "mail_sources": mail_sources,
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
        "ui": {"default_mode": "auto", "bar_color": "#123456"},
        "custom_unknown": {"keep": true, "nested": [1, 2, 3]}
    })
}

enum AuthMode {
    Legacy,
    Generated { password: String, prefix: String },
}

struct FakeCentralClient {
    store: Arc<CentralMailStore>,
    fail_sources: AtomicBool,
    fail_occurrences: AtomicBool,
    occurrence_queries: Mutex<Vec<CentralOccurrenceQuery>>,
}

impl FakeCentralClient {
    fn new(store: Arc<CentralMailStore>) -> Self {
        Self {
            store,
            fail_sources: AtomicBool::new(false),
            fail_occurrences: AtomicBool::new(false),
            occurrence_queries: Mutex::new(Vec::new()),
        }
    }

    fn set_fail_sources(&self, fail: bool) {
        self.fail_sources.store(fail, Ordering::SeqCst);
    }

    fn set_fail_occurrences(&self, fail: bool) {
        self.fail_occurrences.store(fail, Ordering::SeqCst);
    }

    fn occurrence_queries(&self) -> Vec<CentralOccurrenceQuery> {
        self.occurrence_queries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

fn client_error(message: impl std::fmt::Display) -> CentralMailClientError {
    CentralMailClientError::Transport(message.to_string())
}

impl CentralMailClient for FakeCentralClient {
    fn list_sources(&self) -> Result<Vec<MailSource>, CentralMailClientError> {
        if self.fail_sources.load(Ordering::SeqCst) {
            return Err(CentralMailClientError::Connect(
                "synthetic supervisor mail socket unavailable".to_owned(),
            ));
        }
        list_sources(&self.store).map_err(client_error)
    }

    fn list_occurrences(
        &self,
        query: &CentralOccurrenceQuery,
    ) -> Result<CentralOccurrencePage, CentralMailClientError> {
        if self.fail_occurrences.load(Ordering::SeqCst) {
            return Err(CentralMailClientError::Transport(
                "synthetic occurrences unavailable".to_owned(),
            ));
        }
        self.occurrence_queries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(query.clone());
        let occurrences: Vec<TaggedOccurrence> = if query.first_only {
            self.store
                .list_messages_by_first_tag_after_occurrence(&query.tag, query.after, query.limit)
                .map_err(client_error)?
        } else {
            self.store
                .list_messages_by_tag_after_occurrence(&query.tag, query.after, query.limit)
                .map_err(client_error)?
        }
        .into_iter()
        .filter(|tagged| {
            query
                .source
                .as_deref()
                .is_none_or(|source| tagged.occurrence.source_name == source)
        })
        .collect();
        let count = occurrences.len();
        let next_after = occurrences
            .last()
            .map(|tagged| tagged.occurrence.seq)
            .unwrap_or(query.after);
        let has_more = count == query.limit;
        Ok(CentralOccurrencePage {
            occurrences,
            count,
            limit: query.limit,
            after: query.after,
            next_after,
            has_more,
        })
    }

    fn fetch_raw(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        self.store
            .blobs()
            .read(&message.raw_sha256)
            .map_err(client_error)
    }

    fn fetch_body(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        let Some(body_sha256) = message.body_sha256 else {
            return Err(CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message has no decoded body".to_owned(),
            });
        };
        self.store.blobs().read(&body_sha256).map_err(client_error)
    }
}

fn raw_mail(message_id: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Alice Example <alice@test.invalid>\n\
         To: Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{message_id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
    .into_bytes()
}

fn insert_central_message(
    store: &CentralMailStore,
    source_name: &str,
    file_key: &str,
    message_key: &str,
    message_id: &str,
    subject: &str,
    body: &str,
) {
    let parsed = RawMailMessage::new(
        MailSourceKind::Mbox,
        format!("/synthetic/mail/{source_name}.source"),
        file_key,
        Some(0),
        raw_mail(message_id, subject, body),
    )
    .into_parsed(&MailParseOptions::default());
    let tags = find_meeting_tags(&parsed.subject)
        .into_iter()
        .enumerate()
        .map(|(ordinal, found)| NewMailTag::new(found.raw, found.canonical, ordinal, ordinal == 0))
        .collect();
    let message = NewCentralMessage::from_parsed(
        &parsed,
        tags,
        source_name,
        file_key,
        Some(message_key.to_owned()),
        T0,
        T0,
    );
    store
        .insert_message(message)
        .expect("insert central message");
}

fn seed_central(store: &CentralMailStore) {
    add_source(
        store,
        &MailSourceInput::new("alpha", MailSourceKind::Mbox, "/synthetic/mail/alpha.mbox"),
        T0,
    )
    .expect("add alpha source");
    add_source(
        store,
        &MailSourceInput::new("beta", MailSourceKind::Eml, "/synthetic/mail/beta.eml"),
        T0,
    )
    .expect("add beta source");
    add_source(
        store,
        &MailSourceInput::new("gamma", MailSourceKind::Mbox, "/synthetic/mail/gamma.mbox")
            .with_enabled(false),
        T0,
    )
    .expect("add gamma source");
    record_scan_result(store, "alpha", &ScanResultInput::success(), T1_SCAN)
        .expect("record alpha scan");
    record_scan_result(
        store,
        "beta",
        &ScanResultInput::failure("Synthetic unreadable mailbox"),
        T2_SCAN,
    )
    .expect("record beta scan");
    insert_central_message(
        store,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@0",
        "alpha1@test.invalid",
        "[SA3#900] Alpha one",
        SECRET_BODY_ALPHA,
    );
    insert_central_message(
        store,
        "beta",
        "beta.eml",
        "beta.eml",
        "beta2@test.invalid",
        "[SA3#900] Beta two",
        SECRET_BODY_BETA,
    );
    insert_central_message(
        store,
        "gamma",
        "gamma.mbox",
        "gamma.mbox@0",
        "gamma3@test.invalid",
        "[SA3#900] Disabled gamma",
        SECRET_BODY_GAMMA,
    );
    insert_central_message(
        store,
        "alpha",
        "alpha.mbox",
        "alpha.mbox@1",
        "untagged4@test.invalid",
        "Lunch without meeting tag",
        "Untagged synthetic body",
    );
}

struct Fixture {
    _dir: TempDir,
    folder_root: PathBuf,
    client: Arc<FakeCentralClient>,
    app: RoleApp,
}

impl Fixture {
    fn new() -> Self {
        Self::build(true, &[], AuthMode::Legacy)
    }

    fn without_client() -> Self {
        Self::build(false, &[], AuthMode::Legacy)
    }

    fn build(with_client: bool, initial_mail_sources: &[&str], auth_mode: AuthMode) -> Self {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let source_root = root.join("source");
        fs::create_dir_all(&source_root).expect("source dir");
        let central =
            Arc::new(CentralMailStore::open(root.join("central")).expect("open central store"));
        seed_central(&central);
        let client = Arc::new(FakeCentralClient::new(central));

        let folder_root = root.join("SA3-900");
        let folder = MeetingFolder::create(
            &folder_root,
            meeting_config(&source_root, initial_mail_sources),
        )
        .expect("create meeting folder");
        let endpoint_id = folder.config().source.endpoint_id();
        let transport = Arc::new(
            LocalMeetingTransport::new(&source_root, &endpoint_id).expect("local transport"),
        );
        let mut runtime = SessionRuntime::from_folder_with_transport(folder, transport)
            .expect("session runtime")
            .with_now(fixed_now());
        if with_client {
            let trait_client: Arc<dyn CentralMailClient> = client.clone();
            runtime = runtime.with_central_mail_client(trait_client);
        }

        let secret_path = root.join("operator.token");
        fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
        let internal_socket = root.join("run/internal.sock");
        let mut toml = format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            folder_root.display(),
            internal_socket.display()
        );
        match auth_mode {
            AuthMode::Legacy => toml.push_str(&format!(
                "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\ncookie_name = \"glue_session\"\n",
                secret_path.display()
            )),
            AuthMode::Generated { password, prefix } => toml.push_str(&format!(
                "\n[meetings]\nsession_id = \"{MEETING_ID}\"\nsession_prefix = \"{prefix}\"\ncredential_hash = \"{}\"\n",
                hash_for(&password)
            )),
        }
        let config = Config::from_toml_str(&toml).expect("session role config");
        let app = build_role_app_with_session(config, Some(runtime)).expect("build session app");
        Self {
            _dir: dir,
            folder_root,
            client,
            app,
        }
    }

    fn router(&self) -> &Router {
        &self.app.internal
    }

    fn state(&self) -> &AppState {
        &self.app.state
    }

    fn folder(&self) -> MeetingFolder {
        MeetingFolder::open(&self.folder_root).expect("open meeting folder")
    }
}

fn session_email_count(folder: &MeetingFolder) -> i64 {
    let connection = folder.open_db_read_only().expect("open session db");
    connection
        .query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))
        .expect("count emails")
}

fn write_meta(folder: &MeetingFolder, key: &str, value: &str) {
    let database = folder.open_db().expect("open db");
    let connection = database.connect().expect("connect");
    connection
        .execute(
            "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .expect("write meeting_meta");
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn meeting_json(folder: &MeetingFolder) -> Value {
    let text = fs::read_to_string(folder.config_path()).expect("read meeting.json");
    serde_json::from_str(&text).expect("meeting.json JSON")
}

fn assert_error_envelope(body: &Value, expected_code: &str) {
    let object = body.as_object().expect("error object");
    assert_eq!(
        object.len(),
        2,
        "error body must only have error/message: {body}"
    );
    assert_eq!(body["error"], expected_code, "{body}");
    assert!(body["message"].is_string(), "{body}");
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

struct ResponseData {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl ResponseData {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{}", self.text()))
    }

    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }

    fn cookie_pair(&self) -> String {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|text| text.split(';').next())
            .map(str::trim)
            .find(|pair| pair.starts_with("glue_session="))
            .expect("session cookie")
            .to_owned()
    }
}

async fn send(router: &Router, request: Request<Body>) -> ResponseData {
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
    ResponseData {
        status,
        headers,
        body,
    }
}

#[derive(Clone, Debug)]
struct Auth {
    cookie: String,
    csrf: String,
}

async fn get(router: &Router, path: &str, auth: Option<&Auth>) -> ResponseData {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    send(router, builder.body(Body::empty()).expect("GET request")).await
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("_csrf hidden input") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

async fn login(router: &Router, password: &str) -> Auth {
    let page = get(router, "/login", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let csrf = extract_csrf(&page.text());
    let anonymous = page.cookie_pair();
    let body = format!("token={}&_csrf={csrf}", form_encode(password));
    let response = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, anonymous.as_str())
            .body(Body::from(body))
            .expect("login POST"),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "login failed: {}",
        response.text()
    );
    let cookie = response.cookie_pair();
    let session = get(
        router,
        "/api/session",
        Some(&Auth {
            cookie: cookie.clone(),
            csrf: String::new(),
        }),
    )
    .await;
    assert_eq!(session.status, StatusCode::OK, "{}", session.text());
    let csrf = session.json()["csrf_token"]
        .as_str()
        .expect("csrf token")
        .to_owned();
    Auth { cookie, csrf }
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

async fn post_form(
    router: &Router,
    path: &str,
    auth: Option<&Auth>,
    pairs: &[(&str, &str)],
) -> ResponseData {
    let body = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    send(router, builder.body(Body::from(body)).expect("form POST")).await
}

async fn post_form_csrf(
    router: &Router,
    path: &str,
    auth: &Auth,
    mut pairs: Vec<(&str, &str)>,
) -> ResponseData {
    pairs.push(("_csrf", auth.csrf.as_str()));
    post_form(router, path, Some(auth), &pairs).await
}

async fn send_json_raw(
    router: &Router,
    method: &str,
    path: &str,
    auth: Option<&Auth>,
    csrf_header: Option<&str>,
    payload: Option<&[u8]>,
) -> ResponseData {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(auth) = auth {
        builder = builder.header(header::COOKIE, auth.cookie.as_str());
    }
    if let Some(token) = csrf_header {
        builder = builder.header("x-csrf-token", token);
    }
    let body = if let Some(bytes) = payload {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        bytes.to_vec()
    } else {
        Vec::new()
    };
    send(
        router,
        builder.body(Body::from(body)).expect("JSON request"),
    )
    .await
}

async fn api_json(
    router: &Router,
    method: &str,
    path: &str,
    auth: Option<&Auth>,
    csrf_header: Option<&str>,
    payload: Option<&Value>,
) -> ResponseData {
    let bytes = payload.map(|value| value.to_string().into_bytes());
    send_json_raw(router, method, path, auth, csrf_header, bytes.as_deref()).await
}

// ---------------------------------------------------------------------------
// Tests: API GET settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_mail_settings_get_reports_sources_selection_cursor_and_unavailable() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;

    // Authentication is required and typed.
    let response = get(router, "/api/v1/mail/settings", None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&response.json(), "unauthorized");

    let response = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["client_available"], true);
    assert_eq!(settings["client_error"], Value::Null);
    assert_eq!(settings["mail_sources"], json!([]));
    assert_eq!(settings["default_all"], true);
    assert_eq!(settings["selected_sources"], json!(["alpha", "beta"]));
    assert_eq!(settings["cursor_state"], Value::Null);
    assert_eq!(settings["warnings"], json!([]));
    assert_eq!(settings["count"], 3);
    let sources = settings["sources"].as_array().expect("sources");
    let names: Vec<&str> = sources
        .iter()
        .map(|source| source["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
    let alpha = &sources[0];
    assert_eq!(alpha["kind"], "mbox");
    assert_eq!(alpha["path"], "/synthetic/mail/alpha.mbox");
    assert_eq!(alpha["enabled"], true);
    assert_eq!(alpha["healthy"], true);
    assert_eq!(alpha["last_scan_at"], T1_SCAN);
    assert_eq!(alpha["last_success_at"], T1_SCAN);
    assert_eq!(alpha["last_error"], Value::Null);
    assert_eq!(alpha["config_revision"], 1);
    let beta = &sources[1];
    assert_eq!(beta["kind"], "eml");
    assert_eq!(beta["healthy"], false);
    assert_eq!(beta["last_error"], "Synthetic unreadable mailbox");
    let gamma = &sources[2];
    assert_eq!(gamma["enabled"], false);
    assert!(!response.text().contains(SECRET_BODY_ALPHA));
    assert!(!response.text().contains(SECRET_BODY_BETA));
    assert!(!response.text().contains(FOLDER_PASSWORD));

    // Persisted cursor status is surfaced when present.
    let state = CentralMailCursorState {
        version: 1,
        fingerprint: "fp-cursor-1".to_owned(),
        mode: TagMatchMode::FirstDetected,
        explicit_selection: false,
        selection_sources: Vec::new(),
        selected_sources: vec!["alpha".to_owned(), "beta".to_owned()],
        cursors: [("SA3#900".to_owned(), 3i64)].into_iter().collect(),
        last_run_at: Some("2026-10-16T12:00:00.000000Z".to_owned()),
    };
    write_meta(
        &fixture.folder(),
        CENTRAL_MAIL_STATE_KEY,
        &serde_json::to_string(&state).expect("encode state"),
    );
    let response = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let settings = response.json();
    assert_eq!(settings["cursor_state"]["mode"], "first_detected");
    assert_eq!(settings["cursor_state"]["version"], 1);
    assert_eq!(settings["cursor_state"]["fingerprint"], "fp-cursor-1");
    assert_eq!(settings["cursor_state"]["cursors"]["SA3#900"], 3);
    assert_eq!(
        settings["cursor_state"]["last_run_at"],
        "2026-10-16T12:00:00.000000Z"
    );

    // Malformed stored state degrades with a warning rather than 500.
    write_meta(&fixture.folder(), CENTRAL_MAIL_STATE_KEY, "{not valid json");
    let response = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["cursor_state"], Value::Null);
    assert!(settings["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("malformed"))));

    // Explicit selection loads fresh from meeting.json and reports warnings for
    // missing/disabled selections.
    update_mail_sources(
        &fixture.folder(),
        &["beta".to_owned(), "gamma".to_owned(), "ghost".to_owned()],
    )
    .expect("update selection");
    let response = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let settings = response.json();
    assert_eq!(settings["mail_sources"], json!(["beta", "gamma", "ghost"]));
    assert_eq!(settings["default_all"], false);
    assert_eq!(
        settings["selected_sources"],
        json!(["beta", "gamma", "ghost"])
    );
    let warnings = settings["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().any(|warning| warning
        .as_str()
        .is_some_and(|text| text.contains("gamma") && text.contains("disabled"))));
    assert!(warnings.iter().any(|warning| warning
        .as_str()
        .is_some_and(|text| text.contains("ghost") && text.contains("unknown"))));

    // Client not attached: 200 degraded with empty sources + warning.
    let no_client = Fixture::without_client();
    let router = no_client.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let response = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["client_available"], false);
    assert_eq!(settings["sources"], json!([]));
    assert!(settings["client_error"]
        .as_str()
        .is_some_and(|text| text.contains("not configured")));
    assert!(settings["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("unavailable") || text.contains("not configured"))));

    // Attached client error: 200 degraded with error/warning.
    fixture.client.set_fail_sources(true);
    let response = get(
        router_of(&fixture),
        "/api/v1/mail/settings",
        Some(&login(router_of(&fixture), OPERATOR_TOKEN).await),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["client_available"], false);
    assert_eq!(settings["sources"], json!([]));
    assert!(settings["client_error"]
        .as_str()
        .is_some_and(|text| text.contains("unavailable")));
    fixture.client.set_fail_sources(false);
}

fn router_of(fixture: &Fixture) -> &Router {
    &fixture.app.internal
}

// ---------------------------------------------------------------------------
// Tests: API PUT selection validation, persistence, auth/CSRF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_mail_settings_put_validates_persists_and_rejects_unavailable_clients() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let folder = fixture.folder();
    let original_file = fs::read(folder.config_path()).expect("read before");

    // Auth, CSRF (header/query/body), malformed and unknown fields.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        None,
        Some(&auth.csrf),
        Some(&json!({"mail_sources": ["alpha"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&response.json(), "unauthorized");

    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        None,
        Some(&json!({"mail_sources": ["alpha"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_error_envelope(&response.json(), "csrf_failed");

    let response = send_json_raw(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(b"{not json"),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_error_envelope(&response.json(), "invalid_request");

    let response = send_json_raw(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(b"[]"),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_error_envelope(&response.json(), "invalid_request");

    for body in [
        json!({}),
        json!({"mail_sources": ["alpha"], "extra": true}),
        json!({"mail_sources": "alpha"}),
        json!({"mail_sources": ["alpha", 1]}),
        json!({"mail_sources": null}),
    ] {
        let response = api_json(
            router,
            "PUT",
            "/api/v1/mail/settings",
            Some(&auth),
            Some(&auth.csrf),
            Some(&body),
        )
        .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_error_envelope(&response.json(), "validation_failed");
    }

    let huge = format!(
        "{{\"mail_sources\":[\"{}\"]}}",
        "a".repeat(1024 * 1024 + 100)
    );
    let response = send_json_raw(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(huge.as_bytes()),
    )
    .await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error_envelope(&response.json(), "payload_too_large");

    for body in [
        json!({"mail_sources": ["unknown"]}),
        json!({"mail_sources": ["gamma"]}),
        json!({"mail_sources": ["alpha", "alpha"]}),
        json!({"mail_sources": ["bad name"]}),
        json!({"mail_sources": [""]}),
    ] {
        let response = api_json(
            router,
            "PUT",
            "/api/v1/mail/settings",
            Some(&auth),
            Some(&auth.csrf),
            Some(&body),
        )
        .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_error_envelope(&response.json(), "validation_failed");
        assert_eq!(
            fs::read(folder.config_path()).expect("read after invalid"),
            original_file,
            "invalid PUT must not modify meeting.json: {body}"
        );
    }

    // Valid explicit selection with header CSRF.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"mail_sources": ["alpha"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["mail_sources"], json!(["alpha"]));
    assert_eq!(settings["default_all"], false);
    assert_eq!(settings["selected_sources"], json!(["alpha"]));
    assert_eq!(settings["client_available"], true);
    assert!(!response.text().contains(SECRET_BODY_ALPHA));
    let persisted = meeting_json(&folder);
    assert_eq!(persisted["mail_sources"], json!(["alpha"]));
    assert_eq!(
        persisted["custom_unknown"],
        json!({"keep": true, "nested": [1, 2, 3]})
    );
    assert_eq!(persisted["meeting"]["id"], MEETING_ID);
    assert!(!persisted.to_string().contains(SECRET_BODY_ALPHA));
    assert_eq!(mode_bits(&folder.config_path()), 0o600);

    // Empty selection via body `_csrf` clears to default-all and preserves keys.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        None,
        Some(&json!({"mail_sources": [], "_csrf": auth.csrf})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let settings = response.json();
    assert_eq!(settings["mail_sources"], json!([]));
    assert_eq!(settings["default_all"], true);
    assert_eq!(settings["selected_sources"], json!(["alpha", "beta"]));
    let persisted = meeting_json(&folder);
    assert_eq!(persisted["mail_sources"], json!([]));
    assert_eq!(
        persisted["custom_unknown"],
        json!({"keep": true, "nested": [1, 2, 3]})
    );
    assert_eq!(mode_bits(&folder.config_path()), 0o600);

    // Client unavailable: 503 and config untouched.
    fixture.client.set_fail_sources(true);
    let before = fs::read(folder.config_path()).expect("read before fail");
    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"mail_sources": ["alpha"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&response.json(), "unavailable");
    assert_eq!(
        fs::read(folder.config_path()).expect("read after fail"),
        before
    );
    fixture.client.set_fail_sources(false);

    let no_client = Fixture::without_client();
    let no_client_router = no_client.router();
    let no_client_auth = login(no_client_router, OPERATOR_TOKEN).await;
    let no_client_folder = no_client.folder();
    let before = fs::read(no_client_folder.config_path()).expect("read before no client");
    let response = api_json(
        no_client_router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&no_client_auth),
        Some(&no_client_auth.csrf),
        Some(&json!({"mail_sources": ["alpha"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&response.json(), "unavailable");
    assert_eq!(
        fs::read(no_client_folder.config_path()).expect("read after no client"),
        before
    );
}

// ---------------------------------------------------------------------------
// Tests: UI settings rendering, read-only sources, selection/backfill status
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ui_settings_renders_readonly_sources_selection_warnings_and_cursor_status() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;

    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let html = response.text();
    for expected in [
        "Mail filter tags",
        "Mail check interval (seconds)",
        "Global mail sources (read-only)",
        "Hub <code>/mail</code>",
        "action=\"/ui/mail-settings\"",
        "action=\"/ui/mail-backfill\"",
        "data-confirm=\"Check for new central mail for this session?\"",
        "Synthetic unreadable mailbox",
        "/synthetic/mail/alpha.mbox",
        "No stored central-mail cursor state yet",
        "name=\"meeting_tags\"",
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }
    assert!(!html.contains("Mail analysis"), "{html}");
    assert!(html.contains("value=\"alpha\" checked"), "{html}");
    assert!(html.contains("value=\"beta\" checked"), "{html}");
    assert!(!html.contains("value=\"gamma\" checked"), "{html}");
    assert!(html.contains("no (disabled)"), "{html}");
    // Read-only: no source edit/delete controls or supervisor action URLs.
    for forbidden in [
        "/mail/sources/",
        "Edit source",
        "Delete source",
        "Action",
        SECRET_BODY_ALPHA,
        SECRET_BODY_BETA,
        SECRET_BODY_GAMMA,
        FOLDER_PASSWORD,
    ] {
        assert!(!html.contains(forbidden), "forbidden {forbidden}\n{html}");
    }

    // Explicit selection is rendered with the selected source prechecked.
    update_mail_sources(&fixture.folder(), &["alpha".to_owned()]).expect("set selection");
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let html = response.text();
    assert!(html.contains("value=\"selected\" checked"), "{html}");
    assert!(html.contains("value=\"alpha\" checked"), "{html}");
    assert!(!html.contains("value=\"beta\" checked"), "{html}");
    assert!(
        html.contains("Configured selection: <strong>alpha</strong>"),
        "{html}"
    );

    // Cursor status renders mode, selection, cursors, timestamp and fingerprint.
    let state = CentralMailCursorState {
        version: 1,
        fingerprint: "fp-ui-display".to_owned(),
        mode: TagMatchMode::FirstDetected,
        explicit_selection: true,
        selection_sources: vec!["alpha".to_owned()],
        selected_sources: vec!["alpha".to_owned()],
        cursors: [("SA3#900".to_owned(), 7i64)].into_iter().collect(),
        last_run_at: Some("2026-10-16T12:00:00.000000Z".to_owned()),
    };
    write_meta(
        &fixture.folder(),
        CENTRAL_MAIL_STATE_KEY,
        &serde_json::to_string(&state).expect("encode state"),
    );
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let html = response.text();
    for expected in [
        "first_detected",
        "fp-ui-display",
        "2026-10-16 12:00",
        "<code>SA3#900</code>",
        "Cursor selection",
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }

    // Disabled and unknown configured selections are warned about.
    update_mail_sources(
        &fixture.folder(),
        &["alpha".to_owned(), "gamma".to_owned(), "ghost".to_owned()],
    )
    .expect("set warning selection");
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let html = response.text();
    assert!(html.contains("Selection warnings"), "{html}");
    assert!(html.contains("disabled at the supervisor"), "{html}");
    assert!(html.contains("not defined by the supervisor"), "{html}");

    // No client: clear unavailable note, no active selection/backfill forms.
    let no_client = Fixture::without_client();
    let router = no_client.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let response = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(response.status, StatusCode::OK);
    let html = response.text();
    assert!(
        html.contains("Central shared mail is not configured for this session"),
        "{html}"
    );
    assert!(html.contains("disabled>Check for new mail now"), "{html}");
    assert!(!html.contains("action=\"/ui/mail-settings\""), "{html}");
    assert!(!html.contains("action=\"/ui/mail-backfill\""), "{html}");
    assert!(!html.contains(FOLDER_PASSWORD), "{html}");
}

// ---------------------------------------------------------------------------
// Tests: UI selection form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ui_mail_settings_form_saves_selection_and_validates() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let folder = fixture.folder();

    // Unauthenticated and CSRF failures.
    let response = post_form(
        router,
        "/ui/mail-settings",
        None,
        &[
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().starts_with("/login?next="),
        "{}",
        response.location()
    );
    let response = post_form(
        router,
        "/ui/mail-settings",
        Some(&auth),
        &[
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Save explicit selection.
    let response = post_form_csrf(
        router,
        "/ui/mail-settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let location = response.location();
    assert!(location.starts_with("/?tab=settings"), "{location}");
    assert!(location.contains("notice="), "{location}");
    let follow = get(router, &location, Some(&auth)).await;
    assert_eq!(follow.status, StatusCode::OK);
    assert!(
        follow.text().contains("role=\"status\""),
        "{}",
        follow.text()
    );
    let persisted = meeting_json(&folder);
    assert_eq!(persisted["mail_sources"], json!(["alpha"]));
    assert_eq!(
        persisted["custom_unknown"],
        json!({"keep": true, "nested": [1, 2, 3]})
    );
    assert_eq!(mode_bits(&folder.config_path()), 0o600);

    // Save default-all selection.
    let response = post_form_csrf(
        router,
        "/ui/mail-settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("selection_mode", "all"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().starts_with("/?tab=settings"),
        "{}",
        response.location()
    );
    assert_eq!(meeting_json(&folder)["mail_sources"], json!([]));

    // Invalid selections redirect with bounded error notice and do not persist.
    for (label, fields) in [
        (
            "unknown",
            vec![
                ("return_tab", "settings"),
                ("selection_mode", "selected"),
                ("mail_sources", "ghost"),
            ],
        ),
        (
            "disabled",
            vec![
                ("return_tab", "settings"),
                ("selection_mode", "selected"),
                ("mail_sources", "gamma"),
            ],
        ),
        (
            "duplicate",
            vec![
                ("return_tab", "settings"),
                ("selection_mode", "selected"),
                ("mail_sources", "alpha"),
                ("mail_sources", "alpha"),
            ],
        ),
    ] {
        let response = post_form_csrf(router, "/ui/mail-settings", &auth, fields).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{label}");
        let location = response.location();
        assert!(
            location.starts_with("/?tab=settings"),
            "{label}: {location}"
        );
        assert!(location.contains("error="), "{label}: {location}");
        let follow = get(router, &location, Some(&auth)).await;
        assert_eq!(follow.status, StatusCode::OK);
        let error_html = follow.text();
        assert!(
            error_html.contains("role=\"alert\""),
            "{label}: {error_html}"
        );
        assert_eq!(
            meeting_json(&folder)["mail_sources"],
            json!([]),
            "{label} must not persist"
        );
    }

    // No client: form refuses to change selection.
    let no_client = Fixture::without_client();
    let router = no_client.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let no_client_folder = no_client.folder();
    let before = fs::read(no_client_folder.config_path()).expect("read before");
    let response = post_form_csrf(
        router,
        "/ui/mail-settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().contains("error="),
        "{}",
        response.location()
    );
    assert_eq!(
        fs::read(no_client_folder.config_path()).expect("read after"),
        before
    );
}

// ---------------------------------------------------------------------------
// Tests: backfill API/UI, cursor status, idempotency, error mapping
// ---------------------------------------------------------------------------

#[tokio::test]
async fn backfill_api_and_ui_trigger_ingest_update_cursor_and_are_idempotent() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let folder = fixture.folder();

    // Auth, CSRF, invalid body and unknown field handling.
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        None,
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&response.json(), "unauthorized");

    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        None,
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_error_envelope(&response.json(), "csrf_failed");

    let response = send_json_raw(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        Some(b"{bad"),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_error_envelope(&response.json(), "invalid_request");

    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"dry_run": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_envelope(&response.json(), "validation_failed");

    // Trigger backfill (empty body, header CSRF).
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let payload = response.json();
    assert!(payload["operation_id"].as_i64().is_some_and(|id| id > 0));
    let report = &payload["report"];
    assert_eq!(report["backfill"], true);
    assert_eq!(report["new_messages"], 2);
    assert_eq!(report["examined"], 3);
    assert_eq!(report["occurrences_processed"], 2);
    assert_eq!(report["occurrences_skipped_source"], 1);
    assert_eq!(report["messages_fetched"], 2);
    assert_eq!(report["mode"], "first_detected");
    assert_eq!(report["explicit_selection"], false);
    assert_eq!(report["selected_sources"], json!(["alpha", "beta"]));
    assert_eq!(report["cursor_state"]["mode"], "first_detected");
    assert_eq!(report["cursor_state"]["cursors"]["SA3#900"], 3);
    assert_eq!(report["cursor_state"]["selection_sources"], json!([]));
    assert_eq!(
        report["cursor_state"]["selected_sources"],
        json!(["alpha", "beta"])
    );
    assert!(report["cursor_state"]["last_run_at"].is_string());
    assert_eq!(report["errors"], json!([]));
    let response_text = response.text();
    assert!(!response_text.contains(SECRET_BODY_ALPHA));
    assert!(!response_text.contains(SECRET_BODY_BETA));
    assert!(!response_text.contains(FOLDER_PASSWORD));

    assert_eq!(session_email_count(&folder), 2);
    let stored = load_central_mail_state(&folder)
        .expect("load cursor state")
        .expect("cursor state present");
    assert_eq!(stored.cursors["SA3#900"], 3);
    assert_eq!(stored.selected_sources, vec!["alpha", "beta"]);

    // GET settings and UI show updated cursor status.
    let settings = get(router, "/api/v1/mail/settings", Some(&auth)).await;
    assert_eq!(settings.status, StatusCode::OK);
    let settings_json = settings.json();
    assert_eq!(settings_json["cursor_state"]["cursors"]["SA3#900"], 3);
    assert_eq!(
        settings_json["cursor_state"]["selected_sources"],
        json!(["alpha", "beta"])
    );
    let page = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(page.status, StatusCode::OK);
    let html = page.text();
    assert!(html.contains("first_detected"), "{html}");
    assert!(html.contains("<code>SA3#900</code>"), "{html}");
    assert!(html.contains("<td>3</td>"), "{html}");
    assert!(!html.contains(SECRET_BODY_ALPHA));
    assert!(!html.contains(SECRET_BODY_BETA));

    // Second trigger is idempotent (body `_csrf` token, no header).
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        None,
        Some(&json!({"_csrf": auth.csrf})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let payload = response.json();
    assert_eq!(payload["report"]["backfill"], false);
    assert_eq!(payload["report"]["new_messages"], 0);
    assert_eq!(session_email_count(&folder), 2);

    // Changing the selection resets cursors for a backfill without rescanning;
    // already ingested email is skipped idempotently.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/mail/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"mail_sources": ["beta"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let payload = response.json();
    assert_eq!(payload["report"]["backfill"], true);
    assert_eq!(payload["report"]["explicit_selection"], true);
    assert_eq!(payload["report"]["selected_sources"], json!(["beta"]));
    assert_eq!(
        payload["report"]["cursor_state"]["selection_sources"],
        json!(["beta"])
    );
    assert_eq!(payload["report"]["occurrences_processed"], 1);
    assert_eq!(payload["report"]["messages_skipped"], 1);
    assert_eq!(payload["report"]["new_messages"], 0);
    assert_eq!(session_email_count(&folder), 2);
    let queries = fixture.client.occurrence_queries();
    assert!(queries
        .last()
        .is_some_and(|query| query.tag == "SA3#900" && query.source.is_none()));

    // UI backfill form (CSRF) triggers run and redirects to settings notice.
    let response = post_form(
        router,
        "/ui/mail-backfill",
        Some(&auth),
        &[("return_tab", "settings")],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = post_form_csrf(
        router,
        "/ui/mail-backfill",
        &auth,
        vec![("return_tab", "settings")],
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        response.text()
    );
    let location = response.location();
    assert!(location.starts_with("/?tab=settings"), "{location}");
    assert!(location.contains("notice=Central%20mail"), "{location}");
    let follow = get(router, &location, Some(&auth)).await;
    assert_eq!(follow.status, StatusCode::OK);
    assert!(
        follow.text().contains("role=\"status\""),
        "{}",
        follow.text()
    );
    assert_eq!(session_email_count(&folder), 2);

    // Error mapping: client failure during backfill -> 503 typed envelope and
    // UI redirect error; no new emails.
    fixture.client.set_fail_occurrences(true);
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        response.text()
    );
    assert_error_envelope(&response.json(), "unavailable");
    let response = post_form_csrf(
        router,
        "/ui/mail-backfill",
        &auth,
        vec![("return_tab", "settings")],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().contains("error="),
        "{}",
        response.location()
    );
    let follow = get(router, &response.location(), Some(&auth)).await;
    assert_eq!(follow.status, StatusCode::OK);
    assert!(
        follow.text().contains("role=\"alert\""),
        "{}",
        follow.text()
    );
    fixture.client.set_fail_occurrences(false);

    // Client unavailable: API 503, UI redirects error and leaves emails intact.
    let no_client = Fixture::without_client();
    let no_client_router = no_client.router();
    let no_client_auth = login(no_client_router, OPERATOR_TOKEN).await;
    let response = api_json(
        no_client_router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&no_client_auth),
        Some(&no_client_auth.csrf),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&response.json(), "unavailable");
    let response = post_form_csrf(
        no_client_router,
        "/ui/mail-backfill",
        &no_client_auth,
        vec![("return_tab", "settings")],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().contains("error="),
        "{}",
        response.location()
    );
    assert_eq!(session_email_count(&no_client.folder()), 0);
}

// ---------------------------------------------------------------------------
// Tests: editable mail-filter tags
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_update_changes_mail_filter_tags_and_syncs_central_mail() {
    let fixture = Fixture::new();
    let router = fixture.router();
    let auth = login(router, OPERATOR_TOKEN).await;
    let folder = fixture.folder();

    // Initial backfill imports the two SA3#900 messages.
    let response = api_json(
        router,
        "POST",
        "/api/v1/mail/backfill",
        Some(&auth),
        Some(&auth.csrf),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(session_email_count(&folder), 2);

    // API settings update changes tags and immediately consumes central mail:
    // removed tags are pruned and the new tag starts from occurrence 0.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"meeting_tags": ["SA3#901"]})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["meeting_tags"], json!(["SA3#901"]));
    assert_eq!(meeting_json(&folder)["meeting_tags"], json!(["SA3#901"]));
    assert_eq!(session_email_count(&folder), 0);
    let state = load_central_mail_state(&folder)
        .expect("load cursor state")
        .expect("cursor state present");
    assert_eq!(
        state.cursors,
        [("SA3#901".to_owned(), 0i64)].into_iter().collect()
    );
    assert!(fixture
        .client
        .occurrence_queries()
        .iter()
        .any(|query| query.tag == "SA3#901"));

    // UI mail-settings form updates tags back to SA3#900 and triggers backfill.
    let response = post_form_csrf(
        router,
        "/ui/settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("meeting_tags", "SA3#900"),
            ("mail_interval_s", "120"),
        ],
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        response.text()
    );
    let location = response.location();
    assert!(location.starts_with("/?tab=settings"), "{location}");
    assert!(location.contains("notice=Settings%20saved"), "{location}");
    assert!(location.contains("mail%20tags%20updated"), "{location}");
    assert_eq!(meeting_json(&folder)["meeting_tags"], json!(["SA3#900"]));
    assert_eq!(session_email_count(&folder), 2);
    assert_eq!(
        get(router, "/api/v1/settings", Some(&auth)).await.json()["meeting_tags"],
        json!(["SA3#900"])
    );

    // Empty tags fall back to the meeting id default.
    let response = api_json(
        router,
        "PUT",
        "/api/v1/settings",
        Some(&auth),
        Some(&auth.csrf),
        Some(&json!({"meeting_tags": []})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["meeting_tags"], json!([MEETING_ID]));
}

// ---------------------------------------------------------------------------
// Tests: prefix-aware links/redirects and legacy no-prefix behavior
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shared_mail_ui_is_prefix_aware_and_legacy_remains_root_relative() {
    let fixture = Fixture::build(
        true,
        &[],
        AuthMode::Generated {
            password: HASH_PASSWORD.to_owned(),
            prefix: "/sa3-900".to_owned(),
        },
    );
    assert_eq!(fixture.state().public_prefix(), "/sa3-900");
    let router = fixture.router();

    // Anonymous page redirect is prefixed.
    let response = get(router, "/?tab=settings", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().starts_with("/sa3-900/login?next="),
        "{}",
        response.location()
    );

    let auth = login(router, HASH_PASSWORD).await;
    let page = get(router, "/?tab=settings", Some(&auth)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let html = page.text();
    for expected in [
        "action=\"/sa3-900/ui/mail-settings\"",
        "action=\"/sa3-900/ui/mail-backfill\"",
        "href=\"/sa3-900/?tab=settings\"",
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }
    for forbidden in [
        "action=\"/ui/mail-settings\"",
        "action=\"/ui/mail-backfill\"",
        "href=\"/?tab=settings\"",
    ] {
        assert!(
            !html.contains(forbidden),
            "unprefixed leak {forbidden}\n{html}"
        );
    }

    // Selection save redirects under the prefix with an allow-listed notice.
    let response = post_form_csrf(
        router,
        "/ui/mail-settings",
        &auth,
        vec![
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "alpha"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let location = response.location();
    assert!(location.starts_with("/sa3-900/?tab=settings"), "{location}");
    assert!(location.contains("notice="), "{location}");
    assert_eq!(
        meeting_json(&fixture.folder())["mail_sources"],
        json!(["alpha"])
    );

    // Backfill trigger redirect is also prefixed.
    let response = post_form_csrf(
        router,
        "/ui/mail-backfill",
        &auth,
        vec![("return_tab", "settings")],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let location = response.location();
    assert!(location.starts_with("/sa3-900/?tab=settings"), "{location}");
    assert!(location.contains("notice="), "{location}");

    // Legacy legacy-auth session without prefix keeps root-relative URLs.
    let legacy = Fixture::new();
    assert_eq!(legacy.state().public_prefix(), "");
    let legacy_router = legacy.router();
    let legacy_auth = login(legacy_router, OPERATOR_TOKEN).await;
    let page = get(legacy_router, "/?tab=settings", Some(&legacy_auth)).await;
    assert_eq!(page.status, StatusCode::OK);
    let html = page.text();
    assert!(html.contains("action=\"/ui/mail-settings\""), "{html}");
    assert!(html.contains("action=\"/ui/mail-backfill\""), "{html}");
    assert!(!html.contains("/sa3-900/"), "{html}");
    let response = post_form_csrf(
        legacy_router,
        "/ui/mail-settings",
        &legacy_auth,
        vec![
            ("return_tab", "settings"),
            ("selection_mode", "selected"),
            ("mail_sources", "beta"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(
        response.location().starts_with("/?tab=settings"),
        "{}",
        response.location()
    );
}
