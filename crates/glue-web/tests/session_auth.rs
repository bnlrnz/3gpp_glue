//! Offline integration tests for per-session authentication, path-scoped
//! cookies and prefix-aware session UI/redirects (S7-12).
//!
//! All tests use temporary synthetic meeting folders and low-iteration PBKDF2
//! hashes; no network, real meeting data or external commands are used.

use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::supervisor::credentials::{hash_password_with_params, Pbkdf2Params};
use glue_web::{build_role_app, RoleApp, WebError};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "legacy-session-operator-token";
const HASH_PASSWORD: &str = "session-hash-password-1";
const NEW_HASH_PASSWORD: &str = "session-hash-password-2";
const MEETING_ID: &str = "SA3#900";

fn hash_for(password: &str) -> String {
    hash_password_with_params(password, Pbkdf2Params::new(1_000).expect("iterations"))
        .expect("hash password")
        .into_string()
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
            "username": "anonymous"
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
        "ui": {"bar_color": "#123456"}
    })
}

struct Env {
    _dir: TempDir,
    folder_root: PathBuf,
    internal_socket: PathBuf,
    secret_path: PathBuf,
}

impl Env {
    fn new(label: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let source_root = root.join("source");
        fs::create_dir_all(&source_root).expect("create source dir");
        let folder_root = root.join(format!("folder-{label}"));
        MeetingFolder::create(&folder_root, meeting_config(&source_root))
            .expect("create portable meeting folder");
        let secret_path = root.join("operator.token");
        fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
        let internal_socket = root.join("run/internal.sock");
        Self {
            _dir: dir,
            folder_root,
            internal_socket,
            secret_path,
        }
    }

    fn config_toml(&self, meetings: &str, include_auth: bool, secure_cookie: bool) -> String {
        let mut text = format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
            self.folder_root.display(),
            self.internal_socket.display()
        );
        if !meetings.is_empty() {
            text.push_str("\n[meetings]\n");
            text.push_str(meetings);
        }
        if include_auth {
            text.push_str(&format!(
                "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = {secure_cookie}\ncookie_name = \"glue_session\"\n",
                self.secret_path.display()
            ));
        }
        text
    }

    fn build_hash(
        &self,
        hash: &str,
        prefix: Option<&str>,
        include_auth: bool,
        secure_cookie: bool,
    ) -> RoleApp {
        let mut meetings = String::from("session_id = \"SA3#900\"\n");
        if let Some(prefix) = prefix {
            meetings.push_str(&format!("session_prefix = \"{prefix}\"\n"));
        }
        if !hash.is_empty() {
            meetings.push_str(&format!("credential_hash = \"{hash}\"\n"));
        }
        let config =
            Config::from_toml_str(&self.config_toml(&meetings, include_auth, secure_cookie))
                .expect("session role config");
        build_role_app(config).expect("build session app")
    }

    fn build_generated(&self, password: &str, prefix: &str) -> RoleApp {
        self.build_hash(&hash_for(password), Some(prefix), false, true)
    }

    fn build_legacy(&self) -> RoleApp {
        let config = Config::from_toml_str(&self.config_toml("", true, false))
            .expect("legacy session role config");
        build_role_app(config).expect("build legacy session app")
    }
}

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

    fn set_cookies(&self) -> Vec<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_owned)
            .collect()
    }

    fn only_set_cookie(&self) -> String {
        let cookies = self.set_cookies();
        assert_eq!(cookies.len(), 1, "expected one Set-Cookie, got {cookies:?}");
        cookies.into_iter().next().expect("cookie")
    }

    fn cookie_pair(&self) -> String {
        self.only_set_cookie()
            .split(';')
            .next()
            .expect("cookie pair")
            .trim()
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

async fn get(router: &Router, path: &str, cookie: Option<&str>) -> ResponseData {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(router, builder.body(Body::empty()).expect("GET request")).await
}

fn form_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::new();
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

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("_csrf hidden input") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

async fn post_login(
    router: &Router,
    cookie: Option<&str>,
    password: &str,
    csrf: Option<&str>,
    next: Option<&str>,
) -> ResponseData {
    let mut pairs = vec![format!("token={}", form_encode(password))];
    if let Some(csrf) = csrf {
        pairs.push(format!("_csrf={}", form_encode(csrf)));
    }
    if let Some(next) = next {
        pairs.push(format!("next={}", form_encode(next)));
    }
    let mut builder = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(
        router,
        builder
            .body(Body::from(pairs.join("&")))
            .expect("login POST"),
    )
    .await
}

struct Auth {
    cookie: String,
    csrf: String,
}

async fn login(router: &Router, password: &str) -> Auth {
    let page = get(router, "/login", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let csrf = extract_csrf(&page.text());
    let anonymous = page.cookie_pair();
    let response = post_login(router, Some(&anonymous), password, Some(&csrf), None).await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "login failed: {}",
        response.text()
    );
    let cookie = response.cookie_pair();
    assert_ne!(cookie, anonymous, "login must rotate the session id");
    let session = get(router, "/api/session", Some(&cookie)).await;
    assert_eq!(session.status, StatusCode::OK, "{}", session.text());
    let csrf = session.json()["csrf_token"]
        .as_str()
        .expect("csrf token")
        .to_owned();
    Auth { cookie, csrf }
}

async fn post_form(
    router: &Router,
    path: &str,
    auth: &Auth,
    fields: &[(&str, &str)],
) -> ResponseData {
    let mut pairs = vec![format!("_csrf={}", form_encode(&auth.csrf))];
    pairs.extend(
        fields
            .iter()
            .map(|(key, value)| format!("{key}={}", form_encode(value))),
    );
    send(
        router,
        Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, auth.cookie.as_str())
            .body(Body::from(pairs.join("&")))
            .expect("form POST"),
    )
    .await
}

fn seed_tdoc_and_artifact(env: &Env) -> i64 {
    let folder = MeetingFolder::open(&env.folder_root).expect("open folder");
    let connection = folder
        .open_db()
        .expect("open db")
        .connect()
        .expect("connect");
    connection
        .execute(
            "INSERT INTO tdoc(tdoc_number, title, agenda_item, is_provisional, \
             first_seen_at, last_seen_at) \
             VALUES ('S3-269001', 'Synthetic tdoc', '5.1', 0, \
             '2026-10-16T09:00:00.000000Z', '2026-10-16T09:00:00.000000Z')",
            [],
        )
        .expect("insert tdoc");
    connection
        .execute(
            "INSERT INTO artifact(kind, logical_path, filename, tdoc_number, status, \
             first_seen_at, last_seen_at, source_kind, endpoint_id) \
             VALUES ('agenda', 'Docs/agenda_S3-269001.docx', 'agenda_S3-269001.docx', \
             'S3-269001', 'present', '2026-10-16T09:00:00.000000Z', \
             '2026-10-16T09:00:00.000000Z', 'local', 'local')",
            [],
        )
        .expect("insert artifact");
    connection.last_insert_rowid()
}

#[tokio::test]
async fn generated_session_hash_auth_prefix_cookies_and_ui() {
    let env = Env::new("generated");
    let hash = hash_for(HASH_PASSWORD);
    let app = env.build_generated(HASH_PASSWORD, "/sa3-900");
    let router = &app.internal;
    assert_eq!(app.state.public_prefix(), "/sa3-900");
    assert!(app.state.auth_enabled());
    assert!(app.state.has_operator_credential());
    assert!(app.state.auth_config().is_none());

    // Anonymous page redirects to the prefixed login URL with prefixed next.
    let response = get(router, "/", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/sa3-900/login?next=%2Fsa3-900%2F");

    // Login page renders prefixed shell/form and scopes the cookie to /sa3-900.
    let page = get(router, "/login", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let html = page.text();
    assert!(html.contains("type=\"password\""));
    assert!(html.contains("action=\"/sa3-900/login\""), "{html}");
    assert!(html.contains("href=\"/sa3-900/static/app.css\""), "{html}");
    assert!(!html.contains("action=\"/login\""));
    assert!(!html.contains("href=\"/static/"));
    let set_cookie = page.only_set_cookie();
    assert!(set_cookie.starts_with("glue_session="), "{set_cookie}");
    assert!(set_cookie.contains("Path=/sa3-900"), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Lax"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=43200"), "{set_cookie}");
    assert!(set_cookie.contains("; Secure"), "{set_cookie}");
    let anonymous = page.cookie_pair();
    let csrf = extract_csrf(&html);

    // Missing/wrong CSRF is rejected without rotation or Set-Cookie.
    let bad_csrf = post_login(router, Some(&anonymous), HASH_PASSWORD, Some("wrong"), None).await;
    assert_eq!(bad_csrf.status, StatusCode::FORBIDDEN);
    assert!(bad_csrf.set_cookies().is_empty());

    // Wrong and empty passwords fail generically without leaking secrets.
    for candidate in ["wrong-password", ""] {
        let failed = post_login(router, Some(&anonymous), candidate, Some(&csrf), None).await;
        assert_eq!(failed.status, StatusCode::UNAUTHORIZED);
        let body = failed.text();
        assert!(body.contains("Invalid operator token."), "{body}");
        assert!(!body.contains(HASH_PASSWORD));
        assert!(!body.contains(&hash));
        assert!(!body.contains(OPERATOR_TOKEN));
        assert!(failed.set_cookies().is_empty());
    }
    // The anonymous session stayed unauthenticated after failures.
    assert_eq!(
        get(router, "/api/meeting", Some(&anonymous)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Correct password succeeds, rotates the cookie and redirects to prefixed root.
    let success = post_login(router, Some(&anonymous), HASH_PASSWORD, Some(&csrf), None).await;
    assert_eq!(success.status, StatusCode::SEE_OTHER, "{}", success.text());
    assert_eq!(success.location(), "/sa3-900/");
    let rotated_cookie = success.cookie_pair();
    assert_ne!(rotated_cookie, anonymous);
    let rotated_set_cookie = success.only_set_cookie();
    assert!(
        rotated_set_cookie.contains("Path=/sa3-900"),
        "{rotated_set_cookie}"
    );
    assert!(
        rotated_set_cookie.contains("; Secure"),
        "{rotated_set_cookie}"
    );

    // Internal API remains reachable at the root path through the stripped gateway.
    let api = get(router, "/api/meeting", Some(&rotated_cookie)).await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.text());
    assert_eq!(api.json()["id"], MEETING_ID);
    let session = get(router, "/api/session", Some(&rotated_cookie)).await;
    assert_eq!(session.status, StatusCode::OK, "{}", session.text());
    let auth = Auth {
        cookie: rotated_cookie,
        csrf: session.json()["csrf_token"]
            .as_str()
            .expect("csrf")
            .to_owned(),
    };

    // Authenticated SSR page emits only prefixed browser-facing links/actions.
    let home = get(router, "/", Some(&auth.cookie)).await;
    assert_eq!(home.status, StatusCode::OK, "{}", home.text());
    let html = home.text();
    for expected in [
        "href=\"/sa3-900/static/app.css\"",
        "src=\"/sa3-900/static/app.js\"",
        "class=\"brand\" href=\"/sa3-900/\"",
        "href=\"/sa3-900/\" aria-current=\"page\"",
        "action=\"/sa3-900/logout\"",
        "action=\"/sa3-900/ui/sync\"",
        "href=\"/sa3-900/?tab=settings\"",
        "href=\"/sa3-900/?tab=lineage\" aria-current=\"page\"",
        "data-layout-api=\"/sa3-900/api/v1/lineage/layout\"",
        "data-tabs-api=\"/sa3-900/api/v1/lineage-views\"",
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }
    for forbidden in [
        "href=\"/static/",
        "src=\"/static/",
        "action=\"/ui/",
        "href=\"/?tab=",
        "action=\"/logout\"",
        "action=\"/login\"",
        "data-layout-api=\"/api",
        "data-tabs-api=\"/api",
    ] {
        assert!(
            !html.contains(forbidden),
            "unprefixed leak {forbidden}\n{html}"
        );
    }

    let settings = get(router, "/?tab=settings", Some(&auth.cookie)).await;
    assert_eq!(settings.status, StatusCode::OK, "{}", settings.text());
    let settings_html = settings.text();
    for expected in [
        "action=\"/sa3-900/ui/settings\"",
        "action=\"/sa3-900/ui/import/excel\"",
        "action=\"/sa3-900/ui/export\"",
        "action=\"/sa3-900/ui/finalize\"",
        "action=\"/sa3-900/ui/lineage-views\"",
    ] {
        assert!(
            settings_html.contains(expected),
            "missing {expected}\n{settings_html}"
        );
    }
    assert!(!settings_html.contains("action=\"/ui/"));

    // Export preview emits prefixed download and back links.
    let preview = get(router, "/ui/export", Some(&auth.cookie)).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text());
    let preview_html = preview.text();
    assert!(
        preview_html.contains("/sa3-900/api/export/markdown?"),
        "{preview_html}"
    );
    assert!(
        preview_html.contains("href=\"/sa3-900/?tab=settings\""),
        "{preview_html}"
    );
    assert!(!preview_html.contains("href=\"/api/export/markdown"));
    assert!(!preview_html.contains("href=\"/?tab=settings\""));

    // Logout requires CSRF, clears the same path and redirects to prefixed root.
    let no_csrf = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/logout")
            .header(header::COOKIE, auth.cookie.as_str())
            .body(Body::empty())
            .expect("logout"),
    )
    .await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    let logout = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/logout")
            .header(header::COOKIE, auth.cookie.as_str())
            .header("x-csrf-token", auth.csrf.as_str())
            .body(Body::empty())
            .expect("logout"),
    )
    .await;
    assert_eq!(logout.status, StatusCode::SEE_OTHER);
    assert_eq!(logout.location(), "/sa3-900/");
    let cleared = logout.only_set_cookie();
    assert!(cleared.starts_with("glue_session=;"), "{cleared}");
    assert!(cleared.contains("Path=/sa3-900"), "{cleared}");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(
        get(router, "/api/meeting", Some(&auth.cookie)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn legacy_auth_hash_precedence_malformed_hash_and_missing_auth() {
    // Legacy [auth] session without a prefix keeps root-relative paths.
    let env = Env::new("legacy");
    let app = env.build_legacy();
    let router = &app.internal;
    assert_eq!(app.state.public_prefix(), "");
    let response = get(router, "/", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/login?next=%2F");
    let page = get(router, "/login", None).await;
    let set_cookie = page.only_set_cookie();
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    assert!(!set_cookie.contains("Secure"), "{set_cookie}");
    let auth = login(router, OPERATOR_TOKEN).await;
    let home = get(router, "/", Some(&auth.cookie)).await;
    assert_eq!(home.status, StatusCode::OK);
    let html = home.text();
    assert!(html.contains("href=\"/static/app.css\""), "{html}");
    assert!(html.contains("action=\"/ui/sync\""), "{html}");
    assert!(html.contains("href=\"/?tab=settings\""), "{html}");
    assert!(html.contains("action=\"/logout\""), "{html}");
    assert!(
        html.contains("data-layout-api=\"/api/v1/lineage/layout\""),
        "{html}"
    );
    assert!(!html.contains("/sa3-900"), "{html}");

    // Neither credential_hash nor [auth] fails closed.
    let no_auth_toml = env.config_toml("", false, true);
    let config = Config::from_toml_str(&no_auth_toml).expect("valid config without auth");
    let error = build_role_app(config).err().expect("must fail closed");
    assert!(matches!(error, WebError::MissingAuth(_)), "{error}");

    // Unsafe session prefixes are rejected by config validation.
    for bad_prefix in ["/../evil", "/a/b", "/a b", "sa3"] {
        let toml = env.config_toml(
            &format!(
                "session_prefix = \"{bad_prefix}\"\ncredential_hash = \"{}\"\n",
                hash_for(HASH_PASSWORD)
            ),
            false,
            true,
        );
        assert!(
            Config::from_toml_str(&toml).is_err(),
            "prefix should be rejected: {bad_prefix}"
        );
    }

    // When both are configured, credential_hash takes precedence.
    let both = env.build_hash(&hash_for(HASH_PASSWORD), Some("/sa3-both"), true, false);
    let router = &both.internal;
    let page = get(router, "/login", None).await;
    let csrf = extract_csrf(&page.text());
    let anonymous = page.cookie_pair();
    let legacy_attempt =
        post_login(router, Some(&anonymous), OPERATOR_TOKEN, Some(&csrf), None).await;
    assert_eq!(legacy_attempt.status, StatusCode::UNAUTHORIZED);
    let hash_attempt = post_login(router, Some(&anonymous), HASH_PASSWORD, Some(&csrf), None).await;
    assert_eq!(hash_attempt.status, StatusCode::SEE_OTHER);

    // Malformed stored hash builds but never authenticates or leaks the hash.
    let malformed_hash = "not-a-pbkdf2-hash-value";
    let malformed = env.build_hash(malformed_hash, Some("/sa3-bad"), false, true);
    assert!(malformed.state.has_operator_credential());
    assert!(!malformed.state.verify_operator_token("anything"));
    assert!(
        !malformed
            .state
            .verify_operator_token_async("anything")
            .await
    );
    let router = &malformed.internal;
    let page = get(router, "/login", None).await;
    let csrf = extract_csrf(&page.text());
    let anonymous = page.cookie_pair();
    let failed = post_login(router, Some(&anonymous), "anything", Some(&csrf), None).await;
    assert_eq!(failed.status, StatusCode::UNAUTHORIZED);
    let body = failed.text();
    assert!(body.contains("Invalid operator token."));
    assert!(!body.contains(malformed_hash));
    let debug = format!("{:?}", malformed.state.config());
    assert!(!debug.contains(malformed_hash), "{debug}");
}

#[tokio::test]
async fn path_scoped_cookies_isolate_two_sessions() {
    let env_a = Env::new("a");
    let env_b = Env::new("b");
    let app_a = env_a.build_generated("password-a", "/sa3-a");
    let app_b = env_b.build_generated("password-b", "/sa3-b");
    let router_a = &app_a.internal;
    let router_b = &app_b.internal;

    let page_a = get(router_a, "/login", None).await;
    let page_b = get(router_b, "/login", None).await;
    let cookie_a = page_a.only_set_cookie();
    let cookie_b = page_b.only_set_cookie();
    assert!(cookie_a.contains("Path=/sa3-a"), "{cookie_a}");
    assert!(cookie_b.contains("Path=/sa3-b"), "{cookie_b}");
    assert_ne!(cookie_a, cookie_b);

    let auth_a = login(router_a, "password-a").await;
    let auth_b = login(router_b, "password-b").await;
    assert_eq!(
        get(router_a, "/api/meeting", Some(&auth_a.cookie))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        get(router_b, "/api/meeting", Some(&auth_b.cookie))
            .await
            .status,
        StatusCode::OK
    );
    // Cookies are process/session isolated: a cookie from one session never
    // authenticates another even when manually presented.
    assert_eq!(
        get(router_b, "/api/meeting", Some(&auth_a.cookie))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(router_a, "/api/meeting", Some(&auth_b.cookie))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // A login failure with no existing cookie issues an anonymous session
    // cookie on the same scoped path; logout clears the same path.
    let no_cookie_failure = post_login(router_a, None, "wrong", None, None).await;
    assert_eq!(no_cookie_failure.status, StatusCode::FORBIDDEN);
    let failure_cookie = no_cookie_failure.only_set_cookie();
    assert!(failure_cookie.contains("Path=/sa3-a"), "{failure_cookie}");

    let logout = send(
        router_a,
        Request::builder()
            .method("POST")
            .uri("/logout")
            .header(header::COOKIE, auth_a.cookie.as_str())
            .header("x-csrf-token", auth_a.csrf.as_str())
            .body(Body::empty())
            .expect("logout"),
    )
    .await;
    assert_eq!(logout.status, StatusCode::SEE_OTHER);
    assert_eq!(logout.location(), "/sa3-a/");
    let cleared = logout.only_set_cookie();
    assert!(cleared.contains("Path=/sa3-a"), "{cleared}");
}

#[tokio::test]
async fn prefix_links_open_redirects_and_export_artifacts() {
    let env = Env::new("prefix");
    let artifact_id = seed_tdoc_and_artifact(&env);
    let app = env.build_generated(HASH_PASSWORD, "/sa3-900");
    let router = &app.internal;

    // Unauthenticated redirects keep the requested internal path under the prefix.
    let response = get(router, "/?tab=conflicts", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(
        response.location(),
        "/sa3-900/login?next=%2Fsa3-900%2F%3Ftab%3Dconflicts"
    );
    let post_redirect = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/ui/sync")
            .body(Body::empty())
            .expect("POST"),
    )
    .await;
    assert_eq!(post_redirect.status, StatusCode::SEE_OTHER);
    assert_eq!(
        post_redirect.location(),
        "/sa3-900/login?next=%2Fsa3-900%2F"
    );

    // Login page sanitizes external next values to the prefixed root.
    let page = get(router, "/login?next=https%3A%2F%2Fevil.example%2Fx", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text().contains("name=\"next\" value=\"/sa3-900/\""),
        "{}",
        page.text()
    );

    // Post-login redirects stay local and under the session prefix.
    for (next, expected) in [
        ("https://evil.example/", "/sa3-900/"),
        ("//evil.example/", "/sa3-900/"),
        ("/\\evil.example", "/sa3-900/"),
        ("/?tab=lineage", "/sa3-900/?tab=lineage"),
        ("/sa3-900/?tab=mail", "/sa3-900/?tab=mail"),
        ("/sa3-900/../sa3-other/", "/sa3-900/"),
        ("/%2e%2e/sa3-other/", "/sa3-900/"),
        ("/sa3-other/", "/sa3-900/sa3-other/"),
    ] {
        let page = get(router, "/login", None).await;
        let csrf = extract_csrf(&page.text());
        let anonymous = page.cookie_pair();
        let result = post_login(
            router,
            Some(&anonymous),
            HASH_PASSWORD,
            Some(&csrf),
            Some(next),
        )
        .await;
        assert_eq!(result.status, StatusCode::SEE_OTHER, "next={next}");
        assert_eq!(result.location(), expected, "next={next}");
    }

    // Artifact links in the TDoc detail view are prefixed.
    let auth = login(router, HASH_PASSWORD).await;
    let detail = get(router, "/?tab=lineage&tdoc=S3-269001", Some(&auth.cookie)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    let html = detail.text();
    for expected in [
        format!("/sa3-900/api/artifacts/{artifact_id}"),
        format!("/sa3-900/api/v1/artifacts/{artifact_id}/content"),
        format!("/sa3-900/api/artifacts/{artifact_id}/open"),
        "href=\"/sa3-900/?tab=lineage&amp;tdoc=S3-269001\"".to_owned(),
    ] {
        assert!(html.contains(&expected), "missing {expected}\n{html}");
    }
    assert!(!html.contains("href=\"/api/artifacts/"), "{html}");
    assert!(!html.contains("href=\"/api/v1/artifacts/"), "{html}");

    // POST form 303 redirects are prefixed.
    let sync = post_form(router, "/ui/sync", &auth, &[("return_tab", "lineage")]).await;
    assert_eq!(sync.status, StatusCode::SEE_OTHER, "{}", sync.text());
    let location = sync.location();
    assert!(location.starts_with("/sa3-900/?tab=lineage"), "{location}");
    assert!(location.contains("notice=Sync"), "{location}");

    // Export preview download URL is prefixed.
    let preview = get(router, "/ui/export", Some(&auth.cookie)).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text());
    assert!(preview
        .text()
        .contains("/sa3-900/api/export/markdown?tracked_only="));
}

#[tokio::test]
async fn credential_reset_invalidates_old_password_and_cookies() {
    let env = Env::new("reset");
    let old_hash = hash_for(HASH_PASSWORD);
    let new_hash = hash_for(NEW_HASH_PASSWORD);
    let old_app = env.build_hash(&old_hash, Some("/sa3-reset"), false, true);
    let old_auth = login(&old_app.internal, HASH_PASSWORD).await;
    assert_eq!(
        get(&old_app.internal, "/api/meeting", Some(&old_auth.cookie))
            .await
            .status,
        StatusCode::OK
    );
    let debug = format!("{:?}", old_app.state.config());
    assert!(!debug.contains(&old_hash), "{debug}");
    assert!(!debug.contains(HASH_PASSWORD), "{debug}");

    // A reset credential is delivered to a restarted session process with a
    // new state, new credential generation and empty in-memory session store.
    let new_app = env.build_hash(&new_hash, Some("/sa3-reset"), false, true);
    let router = &new_app.internal;

    // Old cookie is not accepted by the new state.
    assert_eq!(
        get(router, "/api/meeting", Some(&old_auth.cookie))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // Old password is rejected; new password succeeds.
    let page = get(router, "/login", None).await;
    let csrf = extract_csrf(&page.text());
    let anonymous = page.cookie_pair();
    let old_attempt = post_login(router, Some(&anonymous), HASH_PASSWORD, Some(&csrf), None).await;
    assert_eq!(old_attempt.status, StatusCode::UNAUTHORIZED);
    let new_attempt = post_login(
        router,
        Some(&anonymous),
        NEW_HASH_PASSWORD,
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(new_attempt.status, StatusCode::SEE_OTHER);
    let new_cookie = new_attempt.cookie_pair();
    assert_eq!(
        get(router, "/api/meeting", Some(&new_cookie)).await.status,
        StatusCode::OK
    );
    assert!(!new_attempt.text().contains(&new_hash));
    assert!(!new_attempt.text().contains(NEW_HASH_PASSWORD));

    // Both the old state's hash and the new state's hash are independently
    // verifiable and never echoed.
    assert!(old_app.state.verify_operator_token(HASH_PASSWORD));
    assert!(!old_app.state.verify_operator_token(NEW_HASH_PASSWORD));
    assert!(new_app.state.verify_operator_token(NEW_HASH_PASSWORD));
    assert!(!new_app.state.verify_operator_token(HASH_PASSWORD));
}
