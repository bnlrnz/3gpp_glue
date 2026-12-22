//! Offline process-level integration tests for the real supervisor lifecycle,
//! public gateway, per-session auth/prefix cookies and credential reset.
//!
//! Every test spawns real `glue serve --role meetings-supervisor` processes
//! with isolated temporary directories and real Unix sockets. Sessions are
//! real `glue meeting --session <id> --config <path>` child processes spawned
//! through the supervisor's fixed-argv spawner (resolved from PATH). The
//! fixture kills process groups/PIDs on Drop so failing tests cannot leak
//! processes; normal paths also assert every tracked PID and socket is gone.

mod support_supervisor;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support_supervisor::{
    assert_pid_gone, delete, extract_csrf, get, get_with_cookie, kill_signal, pid_alive,
    poll_until_timeout, post_empty, post_form, post_json, request, CookieJar, HttpResponse,
    SupervisorFixture, WAIT_TIMEOUT,
};

const SESSION_ID: &str = "sa3-900";
const SLUG: &str = "sa3-900";
const MEETING_ID: &str = "SA3#900";
const OTHER_PASSWORD: &str = "wrong-password-for-test";
const CRASH_RESTART_TIMEOUT: Duration = Duration::from_secs(15);

fn meeting_config(fixture: &SupervisorFixture) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": MEETING_ID,
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-12-22"],
            "hours": {"start": "09:00", "end": "18:00"},
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": fixture.source_dir().to_string_lossy(),
            "username": "anonymous"
        }
    })
}

fn create_session(fixture: &SupervisorFixture) -> Value {
    let body = json!({
        "id": SESSION_ID,
        "slug": SLUG,
        "display_name": "SA3#900 Synthetic",
        "meeting_tags": [MEETING_ID],
        "config": meeting_config(fixture),
        "auto_start": true
    });
    let response = post_json(
        fixture.internal_socket(),
        "/internal/v1/meetings/sessions",
        &body,
    );
    assert_eq!(
        response.status,
        201,
        "create session failed: HTTP {}: {}",
        response.status,
        response.text()
    );
    assert_eq!(
        response.header("cache-control"),
        Some("no-store"),
        "one-time password response must be no-store"
    );
    let created = response.json();
    assert_eq!(created["share_path"].as_str(), Some("/sa3-900/"));
    assert_eq!(created["session"]["id"].as_str(), Some(SESSION_ID));
    assert_eq!(created["session"]["slug"].as_str(), Some(SLUG));
    let mut pid = created["session"]["pid"].as_i64().unwrap_or(0);
    if created["started"] != true || pid <= 0 {
        // The periodic supervision cycle may race the explicit auto_start
        // between registry insertion and spawn (the lifecycle lock is busy).
        // Wait for the session to reach running instead of flaking.
        if let Some(error) = created["start_error"].as_str() {
            assert!(
                !error.contains("configuration error"),
                "auto_start configuration error: {error}"
            );
        }
        pid = poll_until_timeout("auto_start session running", WAIT_TIMEOUT, || {
            let status = get(
                fixture.internal_socket(),
                &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
            );
            if status.status != 200 {
                return Ok(None);
            }
            let status = status.json();
            if status["session"]["state"].as_str() == Some("running") {
                Ok(status["session"]["pid"].as_i64().filter(|pid| *pid > 0))
            } else {
                Ok(None)
            }
        });
    }
    assert!(pid > 0, "session pid must be positive: {created}");
    fixture.track_session_pid(pid);
    created
}

fn retry_locked(mut call: impl FnMut() -> HttpResponse) -> HttpResponse {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = call();
        if response.status == 423 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        return response;
    }
}

fn post_retry_locked(socket: &Path, path: &str) -> HttpResponse {
    retry_locked(|| post_empty(socket, path))
}

fn post_json_retry_locked(socket: &Path, path: &str, body: &Value) -> HttpResponse {
    retry_locked(|| post_json(socket, path, body))
}

fn delete_retry_locked(socket: &Path, path: &str) -> HttpResponse {
    retry_locked(|| delete(socket, path))
}

fn assert_generic_404(fixture: &SupervisorFixture, response: &HttpResponse, context: &str) {
    assert_eq!(
        response.status,
        404,
        "{context}: HTTP {}: {}",
        response.status,
        response.text()
    );
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8"),
        "{context} content-type"
    );
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(response.text(), "Not Found", "{context} body");
    let state_dir = fixture.state_dir().to_string_lossy();
    assert!(
        !response.text().contains(state_dir.as_ref()),
        "{context} leaked supervisor state path"
    );
}

fn assert_prefix_cookie(response: &HttpResponse, slug: &str, context: &str) {
    let cookies = response.headers_named("set-cookie");
    assert_eq!(
        cookies.len(),
        1,
        "{context}: expected one Set-Cookie, got {cookies:?}"
    );
    let cookie = cookies[0];
    let expected_path = format!("Path=/{slug}");
    assert!(cookie.starts_with("glue_session="), "{context}: {cookie}");
    assert!(
        cookie.contains(&expected_path),
        "{context}: cookie missing {expected_path}: {cookie}"
    );
    assert!(
        cookie.contains("HttpOnly"),
        "{context}: cookie missing HttpOnly: {cookie}"
    );
    assert!(
        cookie.contains("SameSite=Lax"),
        "{context}: cookie missing SameSite=Lax: {cookie}"
    );
    // Generated session configs have no `[auth]`, so the default Secure flag
    // applies even though tests speak plain HTTP over a Unix socket.
    assert!(
        cookie.contains("; Secure"),
        "{context}: generated session cookie missing Secure: {cookie}"
    );
}

fn cookie_pair(response: &HttpResponse) -> String {
    response.headers_named("set-cookie")[0]
        .split(';')
        .next()
        .expect("cookie pair")
        .trim()
        .to_owned()
}

fn gateway_login_page(fixture: &SupervisorFixture, slug: &str) -> (CookieJar, String) {
    let path = format!("/{slug}/login");
    let page = get(fixture.public_socket(), &path);
    assert_eq!(
        page.status,
        200,
        "GET {path} failed: HTTP {}: {}",
        page.status,
        page.text()
    );
    let html = page.text();
    assert!(
        html.contains(&format!("action=\"/{slug}/login\"")),
        "login form is not prefixed: {html}"
    );
    assert!(
        html.contains(&format!("href=\"/{slug}/static/app.css\"")),
        "login page asset is not prefixed: {html}"
    );
    assert!(
        !html.contains("action=\"/login\""),
        "login page contains unprefixed action: {html}"
    );
    assert_prefix_cookie(&page, slug, "GET login");
    let mut jar = CookieJar::default();
    jar.absorb(&page);
    let anonymous = jar
        .get("glue_session")
        .expect("anonymous session cookie")
        .to_owned();
    assert_eq!(anonymous.len(), 64);
    let csrf = extract_csrf(&html);
    assert!(!csrf.is_empty());
    (jar, csrf)
}

fn gateway_login(fixture: &SupervisorFixture, slug: &str, password: &str) -> CookieJar {
    let (mut jar, csrf) = gateway_login_page(fixture, slug);
    let anonymous = jar
        .get("glue_session")
        .expect("anonymous session cookie")
        .to_owned();
    let path = format!("/{slug}/login");
    let response = post_form(
        fixture.public_socket(),
        &path,
        &format!("token={password}&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        response.status,
        303,
        "POST {path} failed: HTTP {}: {}",
        response.status,
        response.text()
    );
    let expected_location = format!("/{slug}/");
    assert_eq!(
        response.header("location"),
        Some(expected_location.as_str()),
        "login redirect must be prefixed"
    );
    assert_prefix_cookie(&response, slug, "POST login");
    let rotated = cookie_pair(&response);
    assert_ne!(rotated, anonymous, "login must rotate the session cookie");
    jar.absorb(&response);
    assert_eq!(
        jar.get("glue_session"),
        Some(rotated.trim_start_matches("glue_session=")),
        "cookie jar must hold rotated session"
    );
    jar
}

fn assert_session_healthy(fixture: &SupervisorFixture, expected_pid: Option<i64>) {
    let status = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
    );
    assert_eq!(
        status.status,
        200,
        "session status failed: HTTP {}: {}",
        status.status,
        status.text()
    );
    let status = status.json();
    assert_eq!(status["session"]["state"].as_str(), Some("running"));
    assert_eq!(status["health"]["ok"], true, "session unhealthy: {status}");
    if let Some(expected_pid) = expected_pid {
        assert_eq!(status["session"]["pid"].as_i64(), Some(expected_pid));
    }
    let socket = fixture.session_socket(SLUG);
    assert!(
        socket.exists(),
        "session socket missing: {}",
        socket.display()
    );
    let health = get(&socket, "/internal/v1/health");
    assert_eq!(
        health.status,
        200,
        "session internal health failed: HTTP {}: {}",
        health.status,
        health.text()
    );
    let health = health.json();
    assert_eq!(health["status"].as_str(), Some("ok"));
    assert_eq!(health["role"].as_str(), Some("session"));
    assert_eq!(health["session_id"].as_str(), Some(SESSION_ID));
    assert_eq!(health["healthy"], true);
}

fn assert_no_secret_bytes(dir: &Path, secrets: &[&str], label: &str) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let metadata = fs::symlink_metadata(&path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()));
        if metadata.is_dir() {
            for entry in fs::read_dir(&path).expect("read dir") {
                stack.push(entry.expect("dir entry").path());
            }
        } else if metadata.is_file() {
            let bytes = fs::read(&path).expect("read file");
            let text = String::from_utf8_lossy(&bytes);
            for secret in secrets {
                assert!(
                    !text.contains(secret),
                    "{label}: secret material found in {}",
                    path.display()
                );
            }
        }
    }
}

fn delete_and_purge(fixture: &SupervisorFixture) {
    let deleted = delete_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}"),
    );
    assert_eq!(
        deleted.status,
        200,
        "delete failed: HTTP {}: {}",
        deleted.status,
        deleted.text()
    );
    let purged = post_json_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/purge"),
        &json!({"confirmation": SLUG}),
    );
    assert_eq!(
        purged.status,
        200,
        "purge failed: HTTP {}: {}",
        purged.status,
        purged.text()
    );
}

#[test]
fn supervisor_gateway_auth_reset_lifecycle_delete_and_purge() {
    let fixture = SupervisorFixture::new();
    let supervisor_pid = fixture.start_supervisor();

    // Internal health/status and public health/status are available.
    let internal_health = get(fixture.internal_socket(), "/internal/v1/health");
    assert_eq!(internal_health.status, 200);
    let payload = internal_health.json();
    assert_eq!(payload["status"].as_str(), Some("ok"));
    assert_eq!(payload["role"].as_str(), Some("meetings-supervisor"));
    let internal_status = get(fixture.internal_socket(), "/internal/v1/status");
    assert_eq!(internal_status.status, 200);
    assert_eq!(
        internal_status.json()["role"].as_str(),
        Some("meetings-supervisor")
    );
    let public_health = get(fixture.public_socket(), "/healthz");
    assert_eq!(public_health.status, 200);
    assert_eq!(
        public_health.json()["role"].as_str(),
        Some("meetings-supervisor")
    );
    let public_status = get(fixture.public_socket(), "/api/status");
    assert_eq!(public_status.status, 200);
    assert_eq!(
        public_status.json()["role"].as_str(),
        Some("meetings-supervisor")
    );
    let supervisor_status = get(fixture.internal_socket(), "/internal/v1/meetings/status");
    assert_eq!(supervisor_status.status, 200);
    let summary = supervisor_status.json();
    assert_eq!(summary["counts"]["total"], 0);
    assert_eq!(summary["healthy"], true);

    // Unknown and reserved slugs return the same generic 404.
    for path in [
        "/does-not-exist/",
        "/does-not-exist/api/session",
        "/admin",
        "/login",
        "/api",
        "/internal",
        "/static",
    ] {
        let response = get(fixture.public_socket(), path);
        assert_generic_404(&fixture, &response, path);
    }

    // Create a real session with auto_start.
    let created = create_session(&fixture);
    let password = created["password"]
        .as_str()
        .unwrap_or_else(|| panic!("missing one-time password: {created}"))
        .to_owned();
    assert_eq!(password.len(), 24);
    let pid = created["session"]["pid"].as_i64().expect("session pid");
    assert!(!created["session"].to_string().contains(&password));

    // Portable folder, mode 0600 and generated runtime config outside folder.
    let folder = fixture.session_folder(SESSION_ID);
    let meeting_json = folder.join("meeting.json");
    assert!(
        folder.is_dir(),
        "session folder missing: {}",
        folder.display()
    );
    assert!(meeting_json.is_file());
    let mode = fs::metadata(&meeting_json)
        .expect("meeting.json metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "meeting.json must be mode 0600");
    let generated_config = fixture.generated_config(SLUG);
    assert!(
        generated_config.is_file(),
        "generated config missing: {}",
        generated_config.display()
    );
    assert!(
        !generated_config.starts_with(&folder),
        "generated config must live outside the portable folder"
    );
    let generated_mode = fs::metadata(&generated_config)
        .expect("generated config metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(generated_mode, 0o600, "generated config must be mode 0600");
    let generated_text = fs::read_to_string(&generated_config).expect("read generated config");
    assert!(generated_text.contains("credential_hash = \"pbkdf2-sha256$"));
    assert!(generated_text.contains(&format!("session_prefix = \"/{SLUG}\"")));
    assert!(generated_text.contains(&format!(
        "supervisor_socket = \"{}\"",
        fixture.internal_socket().display()
    )));
    assert!(!generated_text.contains(&password));
    assert_no_secret_bytes(
        &folder,
        &[password.as_str(), "pbkdf2-sha256$", "credential_hash"],
        "portable folder",
    );

    // Session process health and supervisor status.
    assert_session_healthy(&fixture, Some(pid));
    let session_status = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
    )
    .json();
    assert_eq!(session_status["routable"], true);
    assert_eq!(session_status["credential_configured"], true);

    // Gateway unauthenticated redirect to prefixed login.
    let redirect = get(fixture.public_socket(), &format!("/{SLUG}/"));
    assert_eq!(redirect.status, 303, "{}", redirect.text());
    let expected_login = format!("/{SLUG}/login?next=%2F{SLUG}%2F");
    assert_eq!(redirect.header("location"), Some(expected_login.as_str()));

    // Login page sets a path-scoped cookie and CSRF token; wrong password is
    // rejected generically without rotating the anonymous session.
    let (mut jar, csrf) = gateway_login_page(&fixture, SLUG);
    let anonymous = jar
        .get("glue_session")
        .expect("anonymous cookie")
        .to_owned();
    let login_path = format!("/{SLUG}/login");
    let wrong = post_form(
        fixture.public_socket(),
        &login_path,
        &format!("token={OTHER_PASSWORD}&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        wrong.status,
        401,
        "wrong password: HTTP {}: {}",
        wrong.status,
        wrong.text()
    );
    let wrong_body = wrong.text();
    assert!(
        wrong_body.contains("Invalid operator token."),
        "wrong password body: {wrong_body}"
    );
    assert!(!wrong_body.contains(&password));
    assert!(!wrong_body.contains(OTHER_PASSWORD));
    assert!(
        wrong.headers_named("set-cookie").is_empty(),
        "failed login must not set cookies"
    );
    assert_eq!(
        jar.get("glue_session"),
        Some(anonymous.as_str()),
        "failed login must keep anonymous session"
    );

    // Correct one-time password logs in, rotates the cookie and redirects to
    // the prefixed root.
    let login = post_form(
        fixture.public_socket(),
        &login_path,
        &format!("token={password}&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        login.status,
        303,
        "correct login: HTTP {}: {}",
        login.status,
        login.text()
    );
    assert_eq!(login.header("location"), Some(format!("/{SLUG}/").as_str()));
    assert_prefix_cookie(&login, SLUG, "POST login");
    let rotated = cookie_pair(&login);
    assert_ne!(rotated, format!("glue_session={anonymous}"));
    jar.absorb(&login);
    let old_cookie = jar.header().expect("authenticated cookie header");

    // Authenticated session UI through the gateway emits prefixed assets,
    // links and forms only.
    let home = get_with_cookie(fixture.public_socket(), &format!("/{SLUG}/"), &jar);
    assert_eq!(home.status, 200, "GET session UI: {}", home.text());
    let html = home.text();
    for expected in [
        format!("href=\"/{SLUG}/static/app.css\""),
        format!("src=\"/{SLUG}/static/app.js\""),
        format!("action=\"/{SLUG}/logout\""),
        format!("action=\"/{SLUG}/ui/sync\""),
        format!("href=\"/{SLUG}/?tab=settings\""),
    ] {
        assert!(html.contains(&expected), "missing {expected}\n{html}");
    }
    assert!(!html.contains("href=\"/static/"), "{html}");
    assert!(!html.contains("src=\"/static/"), "{html}");
    assert!(!html.contains("action=\"/login\""), "{html}");

    // Session API is reachable through the gateway with the cookie, and
    // returns 401 without it.
    let unauth_api = get(fixture.public_socket(), &format!("/{SLUG}/api/session"));
    assert_eq!(unauth_api.status, 401, "{}", unauth_api.text());
    assert_eq!(
        unauth_api.json()["error"].as_str(),
        Some("operator authentication required")
    );
    let unauth_v1 = get(fixture.public_socket(), &format!("/{SLUG}/api/v1/status"));
    assert_eq!(unauth_v1.status, 401, "{}", unauth_v1.text());
    let api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &jar,
    );
    assert_eq!(api.status, 200, "GET /api/session: {}", api.text());
    let api_json = api.json();
    assert_eq!(api_json["authenticated"], true);
    assert_eq!(api_json["role"].as_str(), Some("session"));
    assert_eq!(api_json["meeting_id"].as_str(), Some(MEETING_ID));
    assert!(api_json["csrf_token"]
        .as_str()
        .is_some_and(|token| !token.is_empty()));
    assert!(!api.text().contains(&password));
    let v1_status = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/v1/status"),
        &jar,
    );
    assert_eq!(v1_status.status, 200, "{}", v1_status.text());
    let v1_json = v1_status.json();
    assert_eq!(v1_json["role"].as_str(), Some("session"));
    assert_eq!(v1_json["meeting_id"].as_str(), Some(MEETING_ID));

    // Credential reset: new OTP, running process restarted with a new PID,
    // old password and old cookie invalid, new OTP works with path-scoped
    // cookie.
    let old_password = password.clone();
    let old_generated = generated_text.clone();
    let reset = post_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/reset-credential"),
    );
    assert_eq!(
        reset.status,
        200,
        "reset credential failed: HTTP {}: {}",
        reset.status,
        reset.text()
    );
    assert_eq!(reset.header("cache-control"), Some("no-store"));
    let reset = reset.json();
    assert_eq!(reset["restarted"], true, "{reset}");
    assert_eq!(reset["restart_error"], Value::Null);
    assert_eq!(reset["session"]["state"].as_str(), Some("running"));
    let new_password = reset["password"]
        .as_str()
        .unwrap_or_else(|| panic!("missing reset password: {reset}"))
        .to_owned();
    assert_eq!(new_password.len(), 24);
    assert_ne!(new_password, old_password);
    let reset_pid = reset["session"]["pid"].as_i64().expect("reset session pid");
    assert_ne!(reset_pid, pid);
    fixture.track_session_pid(reset_pid);
    assert_pid_gone(pid, "pre-reset session");
    assert_session_healthy(&fixture, Some(reset_pid));

    let new_generated =
        fs::read_to_string(&generated_config).expect("read regenerated runtime config");
    assert_ne!(new_generated, old_generated);
    assert!(new_generated.contains("credential_hash = \"pbkdf2-sha256$"));
    assert!(!new_generated.contains(&new_password));
    assert!(!new_generated.contains(&old_password));
    assert_no_secret_bytes(
        &folder,
        &[
            old_password.as_str(),
            new_password.as_str(),
            "pbkdf2-sha256$",
            "credential_hash",
        ],
        "portable folder after reset",
    );

    // Old password is rejected generically.
    let (old_login_jar, old_csrf) = gateway_login_page(&fixture, SLUG);
    let old_login = post_form(
        fixture.public_socket(),
        &login_path,
        &format!("token={old_password}&_csrf={old_csrf}"),
        Some(&old_login_jar),
    );
    assert_eq!(
        old_login.status,
        401,
        "old password accepted: {}",
        old_login.text()
    );
    assert!(old_login.text().contains("Invalid operator token."));
    assert!(!old_login.text().contains(&old_password));
    assert!(!old_login.text().contains(&new_password));
    assert!(old_login.headers_named("set-cookie").is_empty());

    // Old authenticated cookie no longer works after the process restart.
    let old_cookie_response = request(
        fixture.public_socket(),
        "GET",
        &format!("/{SLUG}/api/session"),
        &[("Cookie", old_cookie.as_str())],
        b"",
    )
    .expect("GET with old cookie");
    assert_eq!(
        old_cookie_response.status,
        401,
        "old cookie still authenticated: {}",
        old_cookie_response.text()
    );

    // New one-time password logs in and gets a path-scoped cookie.
    let new_jar = gateway_login(&fixture, SLUG, &new_password);
    let new_cookie = new_jar.header().expect("new cookie header");
    assert_ne!(new_cookie, old_cookie);
    let new_api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &new_jar,
    );
    assert_eq!(new_api.status, 200, "{}", new_api.text());
    assert_eq!(new_api.json()["authenticated"], true);
    let set_cookie = new_jar.get("glue_session").expect("new session cookie");
    assert!(!set_cookie.is_empty());

    // Lifecycle stop: process exits, socket cleaned, state stopped and the
    // gateway excludes the session.
    let stopped = post_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/stop"),
    );
    assert_eq!(stopped.status, 200, "stop failed: {}", stopped.text());
    let stopped = stopped.json();
    assert_eq!(stopped["state"].as_str(), Some("stopped"));
    assert_eq!(stopped["desired_state"].as_str(), Some("stopped"));
    assert_pid_gone(reset_pid, "stopped session");
    assert!(!fixture.session_socket(SLUG).exists());
    let stopped_gateway = get(fixture.public_socket(), &format!("/{SLUG}/"));
    assert_generic_404(&fixture, &stopped_gateway, "stopped session gateway");

    // Start spawns a fresh PID.
    let started = post_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/start"),
    );
    assert_eq!(started.status, 200, "start failed: {}", started.text());
    let started = started.json();
    assert_eq!(started["state"].as_str(), Some("running"));
    let start_pid = started["pid"].as_i64().expect("start pid");
    assert_ne!(start_pid, reset_pid);
    fixture.track_session_pid(start_pid);
    assert_session_healthy(&fixture, Some(start_pid));

    // Restart spawns another fresh PID and stops the previous one.
    let restarted = post_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/restart"),
    );
    assert_eq!(
        restarted.status,
        200,
        "restart failed: {}",
        restarted.text()
    );
    let restarted = restarted.json();
    assert_eq!(restarted["state"].as_str(), Some("running"));
    let restart_pid = restarted["pid"].as_i64().expect("restart pid");
    assert_ne!(restart_pid, start_pid);
    fixture.track_session_pid(restart_pid);
    assert_pid_gone(start_pid, "restarted session");
    assert_session_healthy(&fixture, Some(restart_pid));

    // Delete moves the folder to trash, stops the process, excludes the
    // gateway and leaves central mail untouched.
    let mail_marker = fixture.mail_dir().join("central-marker.txt");
    fs::create_dir_all(fixture.mail_dir()).expect("create central mail dir");
    fs::write(&mail_marker, b"central mail must survive session purge").expect("write marker");
    let deleted = delete_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}"),
    );
    assert_eq!(deleted.status, 200, "delete failed: {}", deleted.text());
    let deleted = deleted.json();
    assert_eq!(deleted["session"]["state"].as_str(), Some("trashed"));
    assert_eq!(deleted["session"]["trashed"], true);
    assert_eq!(deleted["stop_hook_called"], true);
    assert_eq!(
        deleted["original_path"].as_str(),
        Some(folder.to_string_lossy().as_ref())
    );
    let trash_path = deleted["trash_path"]
        .as_str()
        .unwrap_or_else(|| panic!("missing trash path: {deleted}"))
        .to_owned();
    assert!(
        !folder.exists(),
        "original folder still exists after delete"
    );
    assert!(Path::new(&trash_path).exists(), "trash folder missing");
    assert_pid_gone(restart_pid, "deleted session");
    assert!(!fixture.session_socket(SLUG).exists());
    assert_eq!(
        fs::read(&mail_marker).expect("read mail marker"),
        b"central mail must survive session purge"
    );
    let trashed_gateway = get(fixture.public_socket(), &format!("/{SLUG}/"));
    assert_generic_404(&fixture, &trashed_gateway, "trashed session gateway");

    // Purge requires exact slug confirmation and leaves central mail alone.
    let bad_purge = post_json_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/purge"),
        &json!({"confirmation": "wrong-slug"}),
    );
    assert_eq!(bad_purge.status, 409, "{}", bad_purge.text());
    assert_eq!(
        bad_purge.json()["error"].as_str(),
        Some("confirmation_mismatch")
    );
    assert!(Path::new(&trash_path).exists());

    let purged = post_json_retry_locked(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/purge"),
        &json!({"confirmation": SLUG}),
    );
    assert_eq!(purged.status, 200, "purge failed: {}", purged.text());
    let purged = purged.json();
    assert_eq!(purged["session_id"].as_str(), Some(SESSION_ID));
    assert_eq!(purged["slug"].as_str(), Some(SLUG));
    assert_eq!(purged["folder_removed"], true);
    assert!(
        !Path::new(&trash_path).exists(),
        "trash folder survived purge"
    );
    let get_after = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}"),
    );
    assert_eq!(get_after.status, 404, "{}", get_after.text());
    let list = get(
        fixture.internal_socket(),
        "/internal/v1/meetings/sessions?include_trashed=true",
    )
    .json();
    assert_eq!(list["count"], 0, "{list}");
    assert_eq!(
        fs::read(&mail_marker).expect("read mail marker after purge"),
        b"central mail must survive session purge"
    );
    let purged_gateway = get(fixture.public_socket(), &format!("/{SLUG}/"));
    assert_generic_404(&fixture, &purged_gateway, "purged session gateway");

    fixture.terminate_supervisor(supervisor_pid);
    fixture.assert_no_leaks();
}

#[test]
fn supervisor_process_crash_restart_is_bounded_and_secret_free() {
    let fixture = SupervisorFixture::with_health_check_interval(1);
    let supervisor_pid = fixture.start_supervisor();
    let created = create_session(&fixture);
    let password = created["password"]
        .as_str()
        .expect("one-time password")
        .to_owned();
    let old_pid = created["session"]["pid"].as_i64().expect("session pid");
    assert_session_healthy(&fixture, Some(old_pid));

    // Kill the session child with SIGKILL and wait for the periodic
    // supervision loop to detect it, schedule bounded backoff and restart it.
    assert!(
        kill_signal("KILL", &old_pid.to_string()),
        "kill -KILL {old_pid} failed"
    );
    let mut saw_failed = false;
    let mut saw_scheduled_restart = false;
    let new_pid = poll_until_timeout(
        "session crash detection, backoff scheduling and restart",
        CRASH_RESTART_TIMEOUT,
        || {
            let response = request(
                fixture.internal_socket(),
                "GET",
                &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
                &[],
                b"",
            )?;
            if response.status != 200 {
                return Err(format!(
                    "status HTTP {}: {}",
                    response.status,
                    response.text()
                ));
            }
            let status = response.json();
            let state = status["session"]["state"].as_str().unwrap_or("");
            if state == "failed" {
                saw_failed = true;
                if status["next_restart_at"].is_string() {
                    saw_scheduled_restart = true;
                }
            }
            let pid = status["session"]["pid"].as_i64().unwrap_or(0);
            if state == "running" && pid > 0 && pid != old_pid && status["health"]["ok"] == true {
                Ok(Some(pid))
            } else {
                Ok(None)
            }
        },
    );
    assert!(
        saw_failed,
        "supervision did not expose a visible failed state before restart"
    );
    assert!(
        saw_scheduled_restart,
        "supervision did not schedule a bounded restart backoff"
    );
    assert_ne!(new_pid, old_pid);
    fixture.track_session_pid(new_pid);
    assert_pid_gone(old_pid, "crashed session");
    assert_session_healthy(&fixture, Some(new_pid));

    // Restarted process still authenticates through the gateway with the
    // unchanged credential.
    let jar = gateway_login(&fixture, SLUG, &password);
    let api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &jar,
    );
    assert_eq!(api.status, 200, "{}", api.text());
    assert_eq!(api.json()["authenticated"], true);

    // Logs and cached log tail are bounded and contain no password/hash.
    let logs = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/logs?limit=4096"),
    );
    assert_eq!(logs.status, 200, "logs failed: {}", logs.text());
    let logs = logs.json();
    assert_eq!(logs["session_id"].as_str(), Some(SESSION_ID));
    assert_eq!(logs["slug"].as_str(), Some(SLUG));
    assert_eq!(logs["limit"], 4096);
    let tail = logs["tail"].as_str().expect("log tail");
    assert!(tail.len() <= 4096, "log tail exceeds requested limit");
    assert!(!tail.contains(&password), "log tail leaked password");
    assert!(
        !tail.contains("pbkdf2-sha256$"),
        "log tail leaked credential hash"
    );
    let status = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}/status"),
    )
    .json();
    assert!(status["session"]["last_error"].is_null());
    if let Some(cached_tail) = status["log_tail"].as_str() {
        assert!(cached_tail.len() <= 8192);
        assert!(!cached_tail.contains(&password));
        assert!(!cached_tail.contains("pbkdf2-sha256$"));
    }
    let log_file = fixture.session_log(SESSION_ID);
    let log_metadata = fs::metadata(&log_file).expect("session log metadata");
    assert!(
        log_metadata.len() <= 1024 * 1024,
        "session log file unbounded"
    );
    let log_text = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(!log_text.contains(&password));
    assert!(!log_text.contains("pbkdf2-sha256$"));

    delete_and_purge(&fixture);
    assert_pid_gone(new_pid, "restarted session after purge");
    fixture.terminate_supervisor(supervisor_pid);
    fixture.assert_no_leaks();
}

#[test]
fn supervisor_restart_adopts_running_session_and_gateway_keeps_working() {
    let fixture = SupervisorFixture::new();
    let first_supervisor = fixture.start_supervisor();
    let created = create_session(&fixture);
    let password = created["password"]
        .as_str()
        .expect("one-time password")
        .to_owned();
    let pid = created["session"]["pid"].as_i64().expect("session pid");
    let socket = fixture.session_socket(SLUG);
    assert_session_healthy(&fixture, Some(pid));

    let jar = gateway_login(&fixture, SLUG, &password);
    let old_cookie = jar.header().expect("authenticated cookie");
    let api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &jar,
    );
    assert_eq!(api.status, 200, "{}", api.text());

    // Supervisor-only restart: SIGTERM exits the supervisor cleanly while the
    // session process and its socket keep running independently.
    fixture.terminate_supervisor(first_supervisor);
    assert!(pid_alive(pid), "session process died with supervisor");
    assert!(socket.exists(), "session socket vanished with supervisor");
    let health = get(&socket, "/internal/v1/health");
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(health.json()["session_id"].as_str(), Some(SESSION_ID));
    assert_eq!(health.json()["healthy"], true);

    // New supervisor with the same config reconciles and adopts the healthy
    // live session without spawning a replacement.
    let second_supervisor = fixture.start_supervisor();
    assert_ne!(second_supervisor, first_supervisor);
    let record = get(
        fixture.internal_socket(),
        &format!("/internal/v1/meetings/sessions/{SESSION_ID}"),
    );
    assert_eq!(record.status, 200, "{}", record.text());
    let record = record.json();
    assert_eq!(record["state"].as_str(), Some("running"));
    assert_eq!(record["pid"].as_i64(), Some(pid));
    assert_eq!(
        record["socket_path"].as_str(),
        Some(socket.to_string_lossy().as_ref())
    );
    assert_session_healthy(&fixture, Some(pid));

    // Gateway and session state keep working: the pre-restart cookie is still
    // valid in the surviving process, and a fresh password login succeeds.
    let old_cookie_api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &jar,
    );
    assert_eq!(
        old_cookie_api.status,
        200,
        "surviving session cookie rejected: {}",
        old_cookie_api.text()
    );
    let fresh_jar = gateway_login(&fixture, SLUG, &password);
    let fresh_api = get_with_cookie(
        fixture.public_socket(),
        &format!("/{SLUG}/api/session"),
        &fresh_jar,
    );
    assert_eq!(fresh_api.status, 200, "{}", fresh_api.text());
    assert_eq!(fresh_api.json()["authenticated"], true);
    assert_ne!(fresh_jar.header(), Some(old_cookie));

    delete_and_purge(&fixture);
    assert_pid_gone(pid, "adopted session after purge");
    assert!(!socket.exists());
    fixture.terminate_supervisor(second_supervisor);
    fixture.assert_no_leaks();
}
