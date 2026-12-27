use std::collections::HashMap;
use std::fs;
use std::path::Path;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as route_get, post as route_post};
use axum::{Json, Router};
use glue_core::config::{Config, ListenerSpec, Role};
use glue_meetings::folder::MeetingFolder;
use glue_web::listener::{
    bind_config_listeners, bind_listener, serve_bound_listeners, BoundAddr, BoundListener,
};
use glue_web::{build_role_app, AppState, RoleApp, WebError};
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-test-operator-token-value";

fn session_folder_config(source_root: &Path) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#900",
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous"
        }
    })
}

fn fixture_with(role: Role, auth: bool, secure_cookie: bool, public: bool) -> (TempDir, RoleApp) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = dir.path().join("state");
    if role == Role::Session {
        let source = dir.path().join("source");
        fs::create_dir_all(&source).expect("create synthetic source directory");
        MeetingFolder::create(&state, session_folder_config(&source))
            .expect("create session folder");
    }
    let public_socket = dir.path().join("run/public.sock");
    let internal_socket = dir.path().join("run/internal.sock");
    let mut toml = format!(
        "role = \"{}\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        role.as_str(),
        state.display(),
        internal_socket.display()
    );
    if public {
        toml.push_str(&format!(
            "public_listener = \"{}\"\n",
            public_socket.display()
        ));
    }
    if auth {
        let secret = dir.path().join("operator.token");
        fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write token");
        toml.push_str(&format!(
            "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = {secure_cookie}\ncookie_name = \"glue_session\"\n",
            secret.display()
        ));
    }
    let config = Config::from_toml_str(&toml).expect("valid fixture config");
    let app = build_role_app(config).expect("build role app");
    (dir, app)
}

fn fixture(role: Role, secure_cookie: bool) -> (TempDir, RoleApp) {
    let auth = role.requires_operator_auth() || role == Role::Session;
    let public = role.requires_public_listener() || role == Role::MeetingsSupervisor;
    fixture_with(role, auth, secure_cookie, public)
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

fn get_with_jar(path: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET request")
}

fn post_form_with_jar(uri: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("POST request")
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

    fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
}

fn only_set_cookie(headers: &HeaderMap) -> String {
    let cookies = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().expect("ascii set-cookie").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(cookies.len(), 1, "expected one Set-Cookie, got {cookies:?}");
    cookies.into_iter().next().expect("cookie")
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf hidden field") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn extract_location(headers: &HeaderMap) -> String {
    headers
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .expect("ascii location")
        .to_owned()
}

#[tokio::test]
async fn public_and_internal_manifests_and_separation() {
    for role in Role::ALL {
        let (_dir, app) = fixture(role, false);
        let (status, _, body) = send(&app.internal, get("/internal/v1/health")).await;
        assert_eq!(status, StatusCode::OK, "internal health for {role}");
        let health: serde_json::Value = serde_json::from_slice(&body).expect("health json");
        assert_eq!(health["status"], "ok");
        assert_eq!(health["role"], role.as_str());
        assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

        let (status, _, body) = send(&app.internal, get("/internal/v1/status")).await;
        assert_eq!(status, StatusCode::OK, "internal status for {role}");
        let manifest: serde_json::Value = serde_json::from_slice(&body).expect("status json");
        assert_eq!(manifest["role"], role.as_str());
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert!(manifest["name"]
            .as_str()
            .is_some_and(|name| !name.is_empty()));
        // SCAS has real status reporting: a temp state dir has no database,
        // so the placeholder fixture is degraded with zero counts.
        assert_eq!(manifest["health"]["ok"], role != Role::Scas);
        assert!(manifest["health"]["detail"].is_string());
        if role == Role::Specs {
            assert!(
                manifest["data"]["updated_at"].is_string(),
                "Specs internal status reports the live last_scan: {manifest}"
            );
        } else {
            assert!(manifest["data"]["updated_at"].is_null());
        }
        assert!(manifest["data"]["counts"].is_object());
        if role == Role::Scas {
            for counter in ["documents", "tests", "links", "ais_refinements"] {
                assert_eq!(
                    manifest["data"]["counts"][counter], 0,
                    "SCAS degraded counts must be zero: {manifest}"
                );
            }
        }
        assert!(manifest["capabilities"].is_array());
        assert_eq!(manifest["links"]["home"], "/");
        assert_eq!(manifest["links"]["health"], "/healthz");
        assert_eq!(manifest["links"]["status"], "/api/status");
        for key in [
            "name",
            "role",
            "version",
            "health",
            "data",
            "capabilities",
            "links",
        ] {
            assert!(manifest.get(key).is_some(), "missing {key} for {role}");
        }

        match role {
            Role::Stats | Role::Session => {
                assert!(app.public.is_none(), "{role} has no public router");
            }
            Role::MeetingsSupervisor => {
                let public = app.public.as_ref().expect("supervisor public router");
                let (status, _, _) = send(public, get("/internal/v1/health")).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                let (status, _, _) = send(public, get("/internal/v1/status")).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                let (status, _, body) = send(public, get("/healthz")).await;
                assert_eq!(status, StatusCode::OK);
                let health: serde_json::Value = serde_json::from_slice(&body).expect("health json");
                assert_eq!(health["role"], "meetings-supervisor");
                for path in ["/", "/unknown-slug/path"] {
                    let (status, _, _) = send(public, get(path)).await;
                    assert_eq!(status, StatusCode::NOT_FOUND, "{path} generic 404");
                }
            }
            _ => {
                let public = app.public.as_ref().expect("public router");
                let (status, _, _) = send(public, get("/internal/v1/health")).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "public {role} health leak");
                let (status, _, _) = send(public, get("/internal/v1/status")).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "public {role} status leak");

                let (status, _, body) = send(public, get("/healthz")).await;
                assert_eq!(status, StatusCode::OK);
                let health: serde_json::Value = serde_json::from_slice(&body).expect("health json");
                assert_eq!(
                    health["status"],
                    if role == Role::Scas { "degraded" } else { "ok" }
                );
                assert_eq!(health["role"], role.as_str());
                assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
                if role == Role::Scas {
                    for counter in ["documents", "tests", "links", "ais_refinements"] {
                        assert_eq!(health["counts"][counter], 0);
                    }
                }

                let (status, _, body) = send(public, get("/api/status")).await;
                assert_eq!(status, StatusCode::OK);
                let manifest: serde_json::Value =
                    serde_json::from_slice(&body).expect("status json");
                if role == Role::Sa3 {
                    // SA3 keeps the legacy six-key public manifest; the
                    // generic role manifest stays on `/internal/v1/status`.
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
                    assert_eq!(manifest["health"]["ok"], true);
                    assert_eq!(manifest["data"]["counts"]["indexes"], 0);
                    assert_eq!(
                        manifest["links"],
                        serde_json::json!({
                            "home": "/",
                            "meetings": "/meetings",
                            "filter_options": "/filter_options",
                        })
                    );
                } else {
                    assert_eq!(manifest["role"], role.as_str());
                    assert_eq!(manifest["health"]["ok"], role != Role::Scas);
                    assert_eq!(manifest["links"]["status"], "/api/status");
                    assert!(manifest["name"]
                        .as_str()
                        .is_some_and(|name| !name.is_empty()));
                }
            }
        }
    }
}

#[tokio::test]
async fn hub_public_routes_and_shell() {
    let (_dir, app) = fixture(Role::Hub, false);
    let router = app.public.expect("hub public router");

    let (status, headers, body) = send(&router, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("/static/app.css"));
    assert!(html.contains("/static/app.js"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(html.contains("Hub"));

    assert_eq!(
        headers
            .get("x-content-type-options")
            .expect("nosniff header"),
        "nosniff"
    );
    assert_eq!(
        headers.get("x-frame-options").expect("frame header"),
        "DENY"
    );
    assert_eq!(
        headers.get("referrer-policy").expect("referrer header"),
        "same-origin"
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .expect("csp header")
            .to_str()
            .expect("ascii csp"),
        "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
    );

    let css_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist/app.css");
    let js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist/app.js");
    let expected_css = fs::read(&css_path).expect("committed app.css");
    let expected_js = fs::read(&js_path).expect("committed app.js");

    let (status, headers, body) = send(&router, get("/static/app.css")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("css content type"),
        "text/css; charset=utf-8"
    );
    assert_eq!(body, expected_css);

    let (status, headers, body) = send(&router, get("/static/app.js")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("js content type"),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(body, expected_js);

    let (status, headers, body) = send(&router, get("/static/logos/analytics.svg")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("svg content type"),
        "image/svg+xml"
    );
    assert!(String::from_utf8(body).unwrap().contains("<svg"));

    let (status, headers, _) = send(&router, get("/static/logos/hub.ico")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("ico content type"),
        "image/x-icon"
    );

    let (status, _, _) = send(&router, get("/static/logos/missing.svg")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, body) = send(&router, get("/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body).unwrap().contains("<h1>Health</h1>"));

    let (status, _, body) = send(&router, get("/activity")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("<h1>Activity</h1>"));

    let (status, headers, _) = send(&router, get("/changes")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");

    let (status, headers, _) = send(&router, get("/actions")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");

    let (status, _, _) = send(&router, get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn login_logout_flow_rotates_session_and_enforces_csrf() {
    let (_dir, app) = fixture(Role::Hub, false);
    let router = app.public.expect("hub public router");
    let mut jar = CookieJar::default();

    let (status, headers, body) = send(&router, get("/login")).await;
    assert_eq!(status, StatusCode::OK);
    let login_html = String::from_utf8(body).expect("login html");
    let csrf = extract_csrf(&login_html);
    assert!(!csrf.is_empty());
    assert!(login_html.contains("type=\"password\""));
    assert!(login_html.contains("name=\"next\""));
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("Max-Age=43200"));
    assert!(!set_cookie.contains("Secure"));
    jar.absorb(&headers);
    let anonymous_id = jar.get("glue_session").expect("session cookie").to_owned();
    assert_eq!(anonymous_id.len(), 64);
    assert!(anonymous_id.chars().all(|c| c.is_ascii_hexdigit()));

    // Missing/invalid CSRF is rejected without authenticating.
    let request = post_form_with_jar(
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf=invalid&next=%2Factivity"),
        &jar,
    );
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(headers.get_all(header::SET_COOKIE).iter().next().is_none());
    jar.absorb(&headers);
    assert_eq!(jar.get("glue_session"), Some(anonymous_id.as_str()));

    // Wrong token is 401, renders the login template with an error and leaves
    // the session anonymous and unrotated.
    let request = post_form_with_jar(
        "/login",
        &format!("token=wrong-token&_csrf={csrf}&next=%2Factivity"),
        &jar,
    );
    let (status, headers, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let html = String::from_utf8(body).expect("login error html");
    assert!(html.contains("Invalid operator token."));
    assert!(!html.contains("action=\"/logout\""));
    assert!(headers.get_all(header::SET_COOKIE).iter().next().is_none());
    jar.absorb(&headers);
    assert_eq!(jar.get("glue_session"), Some(anonymous_id.as_str()));
    let (_, _, home) = send(&router, get_with_jar("/", &jar)).await;
    let home_html = String::from_utf8(home).unwrap();
    assert!(!home_html.contains("action=\"/logout\""));
    assert!(home_html.contains("Operator login"));

    // Correct token: 303 to safe next, rotated authenticated cookie.
    let request = post_form_with_jar(
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}&next=%2Factivity"),
        &jar,
    );
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("Max-Age=43200"));
    jar.absorb(&headers);
    let authenticated_id = jar.get("glue_session").expect("session cookie").to_owned();
    assert_ne!(authenticated_id, anonymous_id);
    assert_eq!(authenticated_id.len(), 64);

    let (_, _, home) = send(&router, get_with_jar("/", &jar)).await;
    let home_html = String::from_utf8(home).unwrap();
    assert!(home_html.contains(">operator<"));
    assert!(home_html.contains("action=\"/logout\""));
    let active_csrf = extract_csrf(&home_html);
    assert_ne!(active_csrf, csrf);

    // Logout without CSRF is rejected and leaves the session authenticated.
    let request = post_form_with_jar("/logout", "", &jar);
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, _, home) = send(&router, get_with_jar("/", &jar)).await;
    assert!(String::from_utf8(home)
        .unwrap()
        .contains("action=\"/logout\""));

    // Logout with X-CSRF-Token header succeeds and clears the cookie.
    let cookie_header = jar.header_value().expect("cookie header");
    let request = Request::builder()
        .method("POST")
        .uri("/logout")
        .header(header::COOKIE, cookie_header)
        .header("x-csrf-token", &active_csrf)
        .body(Body::empty())
        .expect("logout request");
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/");
    let set_cookie = only_set_cookie(&headers);
    assert!(set_cookie.contains("glue_session=;"));
    assert!(set_cookie.contains("Max-Age=0"));
    assert!(set_cookie.contains("HttpOnly"));
    jar.absorb(&headers);
    assert!(jar.get("glue_session").is_none());

    let (_, _, home) = send(&router, get_with_jar("/", &jar)).await;
    let home_html = String::from_utf8(home).unwrap();
    assert!(!home_html.contains("action=\"/logout\""));
    assert!(home_html.contains("Operator login"));
}

#[tokio::test]
async fn login_sanitizes_next_and_accepts_header_csrf() {
    let (_dir, app) = fixture(Role::Hub, false);
    let router = app.public.expect("hub public router");
    let mut jar = CookieJar::default();

    let (_, headers, body) = send(&router, get("/login")).await;
    jar.absorb(&headers);
    let csrf = extract_csrf(&String::from_utf8(body).expect("login html"));

    // Header CSRF works without a form _csrf field; external next collapses to /.
    let url = format!("/login?next=https%3A%2F%2Fevil.example%2Fsteal&_csrf={csrf}");
    let request = Request::builder()
        .method("POST")
        .uri(url)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, jar.header_value().expect("cookie"))
        .header("x-csrf-token", &csrf)
        .body(Body::from(format!("token={OPERATOR_TOKEN}")))
        .expect("login request");
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/");
    jar.absorb(&headers);
    let auth_id = jar.get("glue_session").expect("session").to_owned();

    // Logout with a form _csrf field (not a header).
    let (_, _, home) = send(&router, get_with_jar("/", &jar)).await;
    let html = String::from_utf8(home).unwrap();
    let active_csrf = extract_csrf(&html);
    let request = post_form_with_jar("/logout", &format!("_csrf={active_csrf}"), &jar);
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/");
    jar.absorb(&headers);
    assert!(jar.get("glue_session").is_none());
    assert!(!auth_id.is_empty());
}

#[tokio::test]
async fn secure_cookie_flag_toggles_secure_attribute() {
    for (secure, expected) in [(false, false), (true, true)] {
        let (_dir, app) = fixture_with(Role::Hub, true, secure, true);
        let router = app.public.expect("hub public router");
        let (status, headers, _) = send(&router, get("/login")).await;
        assert_eq!(status, StatusCode::OK);
        let cookie = only_set_cookie(&headers);
        assert_eq!(
            cookie.contains("; Secure"),
            expected,
            "secure_cookie={secure}: {cookie}"
        );
    }
}

async fn protected_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match glue_web::require_operator_page(&state, &headers, "/protected") {
        Ok(()) => "protected page".into_response(),
        Err(response) => response,
    }
}

async fn protected_api(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match glue_web::require_operator_api(&state, &headers) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(response) => response,
    }
}

fn form_csrf(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    text.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "_csrf").then(|| value.to_owned())
    })
}

async fn protected_mutation(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = glue_web::require_operator_api(&state, &headers) {
        return response;
    }
    let form_token = form_csrf(&body);
    if let Err(response) = glue_web::require_csrf(&state, &headers, form_token.as_deref()) {
        return response;
    }
    Json(serde_json::json!({ "mutated": true })).into_response()
}

#[tokio::test]
async fn operator_helpers_protect_page_api_and_mutation_routes() {
    let (_dir, app) = fixture(Role::Hub, false);
    let login_router = app.public.clone().expect("hub public router");
    let router = Router::new()
        .route("/protected", route_get(protected_page))
        .route("/api/mutate", route_post(protected_api))
        .route("/mutate", route_post(protected_mutation))
        .with_state(app.state.clone());

    let (status, headers, _) = send(&router, get("/protected")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/login?next=%2Fprotected");

    let (status, headers, body) = send(
        &router,
        Request::builder()
            .method("POST")
            .uri("/api/mutate")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json")));
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("operator authentication required"));

    // Authenticate against the same state through the real login routes.
    let mut jar = CookieJar::default();
    let (_, headers, body) = send(&login_router, get("/login")).await;
    jar.absorb(&headers);
    let csrf = extract_csrf(&String::from_utf8(body).unwrap());
    let request = post_form_with_jar(
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}"),
        &jar,
    );
    let (status, headers, _) = send(&login_router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);

    let (status, _, body) = send(&router, get_with_jar("/protected", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(String::from_utf8(body).unwrap(), "protected page");

    let (status, _, _) = send(
        &router,
        Request::builder()
            .method("POST")
            .uri("/mutate")
            .header(header::COOKIE, jar.header_value().unwrap())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let active_csrf = extract_csrf_from_jar_state(&login_router, &jar).await;

    let (status, _, body) = send(
        &router,
        Request::builder()
            .method("POST")
            .uri("/mutate")
            .header(header::COOKIE, jar.header_value().unwrap())
            .header("x-csrf-token", &active_csrf)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("\"mutated\":true"));

    let (status, _, _) = send(
        &router,
        post_form_with_jar("/mutate", &format!("_csrf={active_csrf}"), &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

async fn extract_csrf_from_jar_state(router: &Router, jar: &CookieJar) -> String {
    // The real Hub router shares state and renders the logout form with the
    // session CSRF token; use a login GET followed by a Hub page render.
    let (_, _, home) = send(router, get_with_jar("/", jar)).await;
    let text = String::from_utf8(home).expect("hub html");
    extract_csrf(&text)
}

#[tokio::test]
async fn build_role_app_fails_closed_on_missing_or_empty_operator_secret() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = dir.path().join("state");
    let public = dir.path().join("run/public.sock");
    let internal = dir.path().join("run/internal.sock");

    let make_toml = |secret: &Path| {
        format!(
            "role = \"hub\"\nstate_dir = \"{}\"\npublic_listener = \"{}\"\ninternal_listener = \"{}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\n",
            state.display(),
            public.display(),
            internal.display(),
            secret.display()
        )
    };

    let missing = dir.path().join("missing.token");
    let config = Config::from_toml_str(&make_toml(&missing)).expect("valid config");
    let error = build_role_app(config)
        .err()
        .expect("missing secret must fail");
    let text = error.to_string();
    assert!(
        text.contains("failed to resolve operator credential"),
        "{text}"
    );
    assert!(matches!(error, WebError::Credential { .. }));

    let empty = dir.path().join("empty.token");
    fs::write(&empty, "\n").expect("write empty secret");
    let config = Config::from_toml_str(&make_toml(&empty)).expect("valid config");
    let error = build_role_app(config)
        .err()
        .expect("empty secret must fail");
    assert!(error.to_string().contains("empty"), "{error}");
    assert!(matches!(error, WebError::Credential { .. }));
}

async fn raw_http_unix(path: &Path, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::UnixStream::connect(path)
        .await
        .expect("connect Unix socket");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    String::from_utf8(response).expect("utf8 response")
}

fn http_body(response: &str) -> &str {
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_listeners_serve_public_and_internal_and_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, app) = fixture(Role::Hub, false);
    let public_path = app
        .state
        .config()
        .public_listener
        .as_ref()
        .and_then(ListenerSpec::unix_path)
        .expect("public unix path")
        .to_path_buf();
    let internal_path = app.state.config().internal_listener.clone();
    assert_ne!(public_path, internal_path);

    let listeners = bind_config_listeners(app.state.config())
        .await
        .expect("bind listeners");
    assert_eq!(
        listeners.public_addr(),
        Some(BoundAddr::Unix(public_path.clone()))
    );
    assert_eq!(
        listeners.internal_addr(),
        BoundAddr::Unix(internal_path.clone())
    );
    let mode = fs::metadata(&public_path)
        .expect("public socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o660);

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_bound_listeners(listeners, app, async move {
        let _ = shutdown_rx.await;
    }));

    let response = raw_http_unix(
        &public_path,
        "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let health: serde_json::Value =
        serde_json::from_str(http_body(&response)).expect("public health JSON");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "hub");

    let response = raw_http_unix(
        &public_path,
        "GET /internal/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");

    let response = raw_http_unix(
        &internal_path,
        "GET /internal/v1/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let manifest: serde_json::Value =
        serde_json::from_str(http_body(&response)).expect("internal status JSON");
    assert_eq!(manifest["role"], "hub");

    let response = raw_http_unix(
        &internal_path,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");

    shutdown_tx.send(()).expect("send shutdown");
    server
        .await
        .expect("join server")
        .expect("clean serve shutdown");
    assert!(!public_path.exists(), "public socket removed on shutdown");
    assert!(
        !internal_path.exists(),
        "internal socket removed on shutdown"
    );
}

#[tokio::test]
async fn tcp_bind_port_zero_and_serve() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let spec = ListenerSpec::Tcp {
        host: "127.0.0.1".to_owned(),
        port: 0,
    };
    let bound = bind_listener(&spec).await.expect("bind TCP port 0");
    let BoundAddr::Tcp(address) = bound.address() else {
        panic!("expected TCP address");
    };
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    assert_ne!(address.port(), 0);

    let router = Router::new().route("/healthz", route_get(|| async { "ok" }));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(bound.serve(router, async move {
        let _ = shutdown_rx.await;
    }));

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect TCP listener");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write HTTP request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read HTTP");
    let response = String::from_utf8(response).expect("utf8 response");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"));

    shutdown_tx.send(()).expect("send shutdown");
    server
        .await
        .expect("join TCP server")
        .expect("clean TCP shutdown");
}

#[tokio::test]
async fn bind_listener_replaces_stale_socket_and_refuses_non_socket() {
    use std::os::unix::fs::FileTypeExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let nested = dir.path().join("nested");
    fs::create_dir_all(&nested).expect("nested dir");
    let socket_path = nested.join("role.sock");
    let spec = ListenerSpec::Unix(socket_path.clone());

    fs::write(&socket_path, b"important file").expect("write regular file");
    let error = bind_listener(&spec)
        .await
        .err()
        .expect("must not replace a regular file");
    assert!(matches!(error, WebError::NonSocketPath { .. }));
    assert_eq!(
        fs::read(&socket_path).expect("file still present"),
        b"important file"
    );
    fs::remove_file(&socket_path).expect("remove file");

    let stale = std::os::unix::net::UnixListener::bind(&socket_path).expect("stale socket");
    drop(stale);
    assert!(fs::symlink_metadata(&socket_path)
        .expect("stale metadata")
        .file_type()
        .is_socket());

    let bound: BoundListener = bind_listener(&spec).await.expect("replace stale socket");
    assert_eq!(bound.address(), BoundAddr::Unix(socket_path.clone()));
    drop(bound);
    assert!(!socket_path.exists(), "Unix socket removed on drop");
}

#[test]
fn shell_renders_operator_access_off_without_auth() {
    use askama::Template;
    use glue_web::templates::{HomeTemplate, PageShell};

    let (_dir, app) = fixture(Role::Stats, false);
    let shell = PageShell::new(&app.state, None, "home", "/");
    let template = HomeTemplate {
        shell,
        heading: "Stats".to_owned(),
        summary: "Stats".to_owned(),
        status_label: "operational".to_owned(),
        message: "Internal role".to_owned(),
        hub: None,
        hub_home: None,
    };
    let html = template.render().expect("render home");
    assert!(html.contains("operator access off"));
    assert!(!html.contains("action=\"/logout\""));
    assert!(!html.contains("Operator login"));
}
