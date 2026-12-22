//! Offline tests for prefix-aware Mirko session OpenAPI metadata and caching
//! (S7-25): gateway prefix resolution, cookie name/path metadata, mail
//! settings/backfill route documentation, auth and deterministic bytes.
//!
//! Fixtures are temporary synthetic meeting folders and role configs; no
//! network, real services or real user data are used.

use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::supervisor::credentials::{hash_password_with_params, Pbkdf2Params};
use glue_web::openapi;
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const MEETING_ID: &str = "SA3#900";
const OPERATOR_TOKEN: &str = "s7-25-openapi-prefix-operator-token";
const HASH_PASSWORD: &str = "s7-25-openapi-prefix-password";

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

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    folder_root: PathBuf,
    app: RoleApp,
}

impl Fixture {
    fn folder(root: &Path, label: &str) -> PathBuf {
        let source_root = root.join(format!("source-{label}"));
        fs::create_dir_all(&source_root).expect("create source dir");
        let folder_root = root.join(format!("folder-{label}"));
        MeetingFolder::create(&folder_root, meeting_config(&source_root))
            .expect("create portable meeting folder");
        folder_root
    }

    fn generated(prefix: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let folder_root = Self::folder(&root, "generated");
        let internal_socket = root.join("run/internal.sock");
        let hash = hash_password_with_params(HASH_PASSWORD, Pbkdf2Params::new(1_000).unwrap())
            .expect("hash password")
            .into_string();
        let toml = format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[meetings]\nsession_id = \"{MEETING_ID}\"\nsession_prefix = \"{prefix}\"\ncredential_hash = \"{hash}\"\n",
            folder_root.display(),
            internal_socket.display(),
        );
        let config = Config::from_toml_str(&toml).expect("generated session config");
        let app = build_role_app(config).expect("build generated session app");
        Self {
            _dir: dir,
            root,
            folder_root,
            app,
        }
    }

    fn legacy_custom_cookie(prefix: &str, cookie_name: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let folder_root = Self::folder(&root, "legacy");
        let internal_socket = root.join("run/internal.sock");
        let secret = root.join("operator.token");
        fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
        let toml = format!(
            "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[meetings]\nsession_id = \"{MEETING_ID}\"\nsession_prefix = \"{prefix}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\ncookie_name = \"{cookie_name}\"\n",
            folder_root.display(),
            internal_socket.display(),
            secret.display(),
        );
        let config = Config::from_toml_str(&toml).expect("legacy session config");
        let app = build_role_app(config).expect("build legacy session app");
        Self {
            _dir: dir,
            root,
            folder_root,
            app,
        }
    }

    fn router(&self) -> &Router {
        &self.app.internal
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

async fn get_openapi(router: &Router, cookie: Option<&str>) -> ResponseData {
    let mut builder = Request::builder().method("GET").uri("/api/v1/openapi.json");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(
        router,
        builder.body(Body::empty()).expect("openapi GET request"),
    )
    .await
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("_csrf hidden input") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn cookie_pair(headers: &HeaderMap, cookie_name: &str) -> (String, String) {
    let prefix = format!("{cookie_name}=");
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let pair = value.split(';').next().map(str::trim)?;
            pair.starts_with(&prefix)
                .then(|| (pair.to_owned(), value.to_owned()))
        })
        .unwrap_or_else(|| panic!("missing Set-Cookie for `{cookie_name}`"))
}

async fn login(router: &Router, cookie_name: &str, token: &str, expected_path: &str) -> String {
    let response = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/login")
            .body(Body::empty())
            .expect("login GET"),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "GET /login: {}",
        response.text()
    );
    let csrf = extract_csrf(&response.text());
    let (anonymous_cookie, anonymous_set_cookie) = cookie_pair(&response.headers, cookie_name);
    assert!(
        anonymous_set_cookie.contains(&format!("Path={expected_path}")),
        "{anonymous_set_cookie}"
    );
    let form = format!("token={token}&_csrf={csrf}");
    let response = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, anonymous_cookie.as_str())
            .body(Body::from(form))
            .expect("login POST"),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "POST /login: {}",
        response.text()
    );
    let (cookie, set_cookie) = cookie_pair(&response.headers, cookie_name);
    assert!(
        set_cookie.contains(&format!("Path={expected_path}")),
        "{set_cookie}"
    );
    assert_ne!(cookie, anonymous_cookie, "login rotates the session cookie");
    cookie
}

fn assert_prefix_metadata(document: &Value, prefix: &str, cookie_name: &str) {
    assert_eq!(document["openapi"], "3.0.3");
    assert_eq!(document["servers"], json!([{ "url": prefix }]));
    let gateway = &document["x-gateway-prefix"];
    assert_eq!(gateway["prefix"], prefix);
    assert_eq!(gateway["serverUrl"], prefix);
    assert_eq!(gateway["publicBasePath"], format!("{prefix}/api/v1"));
    assert_eq!(gateway["internalBasePath"], "/api/v1");
    assert_eq!(gateway["cookiePath"], prefix);
    assert_eq!(gateway["pathKeys"], "root-relative");
    assert_eq!(gateway["resolveAgainst"], "servers[0].url");
    let note = gateway["note"].as_str().expect("gateway note");
    for expected in ["servers[0].url", "/api/v1", prefix, "CSRF", "cookies"] {
        assert!(
            note.contains(expected),
            "gateway note missing {expected}: {note}"
        );
    }

    let auth = &document["x-session-auth"];
    assert_eq!(auth["securityScheme"], "sessionCookie");
    assert_eq!(auth["cookieName"], cookie_name);
    assert_eq!(auth["cookiePath"], prefix);
    assert_eq!(auth["publicPrefix"], prefix);
    assert_eq!(auth["loginPath"], format!("{prefix}/login"));
    assert_eq!(auth["logoutPath"], format!("{prefix}/logout"));
    assert_eq!(auth["sessionPath"], format!("{prefix}/api/session"));
    assert_eq!(auth["internalLoginPath"], "/login");
    assert_eq!(auth["internalSessionPath"], "/api/session");
    let auth_note = auth["note"].as_str().expect("auth note");
    for expected in [cookie_name, prefix, "CSRF"] {
        assert!(
            auth_note.contains(expected),
            "auth note missing {expected}: {auth_note}"
        );
    }

    let scheme = &document["components"]["securitySchemes"]["sessionCookie"];
    assert_eq!(scheme["name"], cookie_name);
    let description = scheme["description"].as_str().expect("cookie description");
    assert!(description.contains(cookie_name), "{description}");
    assert!(
        description.contains(&format!("`{prefix}`")),
        "{description}"
    );

    let paths = document["paths"].as_object().expect("paths object");
    assert!(paths.contains_key("/api/v1/mail/settings"));
    assert!(paths.contains_key("/api/v1/mail/backfill"));
    assert_eq!(
        paths["/api/v1/mail/settings"]
            .as_object()
            .expect("settings methods")
            .len(),
        2
    );
    assert!(paths["/api/v1/mail/settings"].get("get").is_some());
    assert!(paths["/api/v1/mail/settings"].get("put").is_some());
    assert!(paths["/api/v1/mail/backfill"].get("post").is_some());
    for path in paths.keys() {
        assert!(
            path.starts_with("/api/v1/"),
            "path key must stay root-relative: {path}"
        );
        assert!(
            !path.starts_with(prefix),
            "path key must not duplicate the gateway prefix: {path}"
        );
        let expected_public = format!("{prefix}{path}");
        assert_eq!(
            openapi::resolve_document_path(document, path).expect("resolve path"),
            expected_public,
            "server URL resolution for {path}"
        );
        // Manual server URL + path-key resolution agrees with the helper.
        let resolved = format!(
            "{}{}",
            document["servers"][0]["url"].as_str().unwrap(),
            path
        );
        assert_eq!(resolved, expected_public);
    }
    assert_eq!(
        openapi::resolve_document_path(document, "/api/v1/openapi.json").unwrap(),
        format!("{prefix}/api/v1/openapi.json")
    );
    assert_eq!(
        openapi::resolve_document_path(document, "/api/v1/mail/settings").unwrap(),
        format!("{prefix}/api/v1/mail/settings")
    );
    let info_description = document["info"]["description"]
        .as_str()
        .expect("info description");
    for expected in [
        "servers[0].url",
        "mail/settings",
        "mail/backfill",
        "CSRF",
        "cookie",
        "session_prefix",
    ] {
        assert!(
            info_description.contains(expected),
            "info.description missing {expected}: {info_description}"
        );
    }
}

#[tokio::test]
async fn prefix_openapi_metadata_resolves_public_urls_and_requires_auth() {
    let fixture = Fixture::generated("/sa3-900");
    assert_eq!(fixture.app.state.public_prefix(), "/sa3-900");

    // Auth is still required and typed before any document is returned.
    let unauth = get_openapi(fixture.router(), None).await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauth
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        unauth.json(),
        json!({
            "error": "unauthorized",
            "message": "operator authentication required"
        })
    );

    let cookie = login(fixture.router(), "glue_session", HASH_PASSWORD, "/sa3-900").await;
    let first = get_openapi(fixture.router(), Some(&cookie)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(
        first
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let document = first.json();
    assert_prefix_metadata(&document, "/sa3-900", "glue_session");
    assert!(document["info"]["title"].is_string());
    assert!(document["x-legacy-api"]["basePath"].is_string());

    openapi::validate_openapi_document(&document).expect("valid prefix OpenAPI document");
    openapi::validate_no_forbidden_substrings(
        &document,
        &[
            "http://",
            "https://",
            "/home/",
            "/tmp/",
            "/var/",
            fixture.folder_root.to_str().unwrap(),
            fixture.root.to_str().unwrap(),
            HASH_PASSWORD,
        ],
    )
    .expect("no external URLs, host paths or secrets");
    assert!(!first
        .text()
        .contains(&functional_meeting_fixture_root(&fixture)));
    assert!(!first.text().contains("pbkdf2"));

    // Repeated calls return identical bytes; the cache is keyed by config.
    let second = get_openapi(fixture.router(), Some(&cookie)).await;
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(
        first.body, second.body,
        "prefixed OpenAPI bytes must be stable"
    );

    // A second session config with another prefix/cookie gets its own document.
    let custom = Fixture::legacy_custom_cookie("/team-42", "mirko_sid");
    assert_eq!(custom.app.state.public_prefix(), "/team-42");
    let custom_cookie = login(custom.router(), "mirko_sid", OPERATOR_TOKEN, "/team-42").await;
    let custom_first = get_openapi(custom.router(), Some(&custom_cookie)).await;
    assert_eq!(
        custom_first.status,
        StatusCode::OK,
        "{}",
        custom_first.text()
    );
    let custom_document = custom_first.json();
    assert_prefix_metadata(&custom_document, "/team-42", "mirko_sid");
    openapi::validate_openapi_document(&custom_document)
        .expect("valid custom-cookie OpenAPI document");
    let custom_second = get_openapi(custom.router(), Some(&custom_cookie)).await;
    assert_eq!(custom_first.body, custom_second.body);
    assert_ne!(first.body, custom_first.body);
    // Re-fetching the first session after the second did not leak its prefix.
    let third = get_openapi(fixture.router(), Some(&cookie)).await;
    assert_eq!(first.body, third.body);
    assert_eq!(third.json()["servers"], json!([{ "url": "/sa3-900" }]));
}

fn functional_meeting_fixture_root(fixture: &Fixture) -> String {
    fixture.folder_root.to_string_lossy().into_owned()
}
