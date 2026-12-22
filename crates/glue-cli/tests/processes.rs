//! Offline process-level integration tests for the real `glue` executable.
//!
//! Every test spawns one or more `glue serve --role ...` child processes with
//! isolated temp directories and real Unix sockets, then exercises the public
//! and internal HTTP surfaces, auth, Hub dummy operations, feed pulls, failure
//! reruns, peer aggregation across processes and graceful shutdown.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use glue_core::config::Role;
use serde_json::{json, Value};
use support::{
    extract_csrf, get, get_with_cookie, poll_until, post_form, post_json, request, CookieJar,
    HttpResponse, RoleFixture, RoleProcess, OPERATOR_TOKEN,
};

fn assert_health(response: &HttpResponse, role: Role, label: &str) {
    assert_eq!(
        response.status,
        200,
        "{label} health for {role}: HTTP {}\n{}",
        response.status,
        response.text()
    );
    let health = response.json();
    let expected_status = if role == Role::Scas && label == "public" {
        "degraded"
    } else {
        "ok"
    };
    assert_eq!(
        health["status"], expected_status,
        "{label} health: {health}"
    );
    assert_eq!(health["role"], role.as_str(), "{label} health: {health}");
    let version = health["version"]
        .as_str()
        .unwrap_or_else(|| panic!("{label} health missing version string: {health}"));
    assert!(!version.is_empty(), "{label} version must not be empty");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    if role == Role::Scas && label == "public" {
        for counter in ["documents", "tests", "links", "ais_refinements"] {
            assert_eq!(
                health["counts"][counter], 0,
                "{label} degraded SCAS health counts: {health}"
            );
        }
    }
}

fn assert_manifest_shape(manifest: &Value, role: Role, label: &str) {
    for key in [
        "name",
        "role",
        "version",
        "health",
        "data",
        "capabilities",
        "links",
    ] {
        assert!(
            manifest.get(key).is_some(),
            "{label} manifest for {role} missing `{key}`: {manifest}"
        );
    }
    assert_eq!(manifest["role"], role.as_str(), "{label} manifest role");
    assert_eq!(
        manifest["version"],
        env!("CARGO_PKG_VERSION"),
        "{label} manifest version"
    );
    assert!(
        manifest["name"]
            .as_str()
            .is_some_and(|name| !name.is_empty()),
        "{label} manifest name must be non-empty: {manifest}"
    );
    assert_eq!(
        manifest["health"]["ok"],
        role != Role::Scas,
        "{label} manifest health"
    );
    assert!(
        manifest["health"]["detail"].is_string(),
        "{label} manifest health detail"
    );
    assert!(
        manifest["data"]["counts"].is_object(),
        "{label} manifest data counts"
    );
    if role == Role::Scas {
        for counter in ["documents", "tests", "links", "ais_refinements"] {
            assert_eq!(
                manifest["data"]["counts"][counter], 0,
                "{label} degraded SCAS manifest counts: {manifest}"
            );
        }
    }
    assert!(
        manifest["capabilities"].is_array(),
        "{label} manifest capabilities"
    );
    assert_eq!(manifest["links"]["home"], "/", "{label} links.home");
    assert_eq!(manifest["links"]["health"], "/healthz");
    assert_eq!(manifest["links"]["status"], "/api/status");
}

fn assert_sa3_legacy_manifest_shape(manifest: &Value, label: &str) {
    for key in ["name", "version", "health", "data", "capabilities", "links"] {
        assert!(
            manifest.get(key).is_some(),
            "{label} legacy SA3 manifest missing `{key}`: {manifest}"
        );
    }
    assert!(
        manifest.get("role").is_none(),
        "{label} legacy SA3 manifest must not expose generic role key: {manifest}"
    );
    assert_eq!(
        manifest["version"],
        env!("CARGO_PKG_VERSION"),
        "{label} legacy SA3 manifest version"
    );
    assert_eq!(
        manifest["health"]["ok"], true,
        "{label} legacy SA3 manifest health"
    );
    assert!(
        manifest["health"]["detail"].is_string(),
        "{label} legacy SA3 manifest health detail"
    );
    assert!(
        manifest["data"]["counts"]["indexes"].is_u64(),
        "{label} legacy SA3 manifest index count: {manifest}"
    );
    assert_eq!(
        manifest["links"]["home"], "/",
        "{label} legacy SA3 links.home"
    );
    assert_eq!(
        manifest["links"]["meetings"], "/meetings",
        "{label} legacy SA3 links.meetings"
    );
    assert_eq!(
        manifest["links"]["filter_options"], "/filter_options",
        "{label} legacy SA3 links.filter_options"
    );
}

fn assert_event_shape(event: &Value) {
    for key in [
        "id",
        "source",
        "source_event_id",
        "kind",
        "severity",
        "key",
        "payload",
        "operation_id",
        "created_at",
        "ingested_at",
    ] {
        assert!(
            event.get(key).is_some(),
            "aggregated event missing `{key}`: {event}"
        );
    }
    assert!(event["id"].is_i64(), "event id must be an integer: {event}");
    assert!(
        event["source"]
            .as_str()
            .is_some_and(|source| !source.is_empty()),
        "event source must be non-empty: {event}"
    );
    assert!(
        event["source_event_id"].is_i64(),
        "source_event_id must be integer: {event}"
    );
    assert!(
        event["kind"].as_str().is_some_and(|kind| !kind.is_empty()),
        "event kind must be non-empty: {event}"
    );
    assert!(
        event["severity"]
            .as_str()
            .is_some_and(|severity| !severity.is_empty()),
        "event severity must be non-empty: {event}"
    );
    assert!(event["payload"].is_object(), "event payload must be object");
    assert!(event["created_at"]
        .as_str()
        .is_some_and(|ts| !ts.is_empty()));
    assert!(event["ingested_at"]
        .as_str()
        .is_some_and(|ts| !ts.is_empty()));
}

fn submit_dummy(process: &RoleProcess, body: &Value) -> HttpResponse {
    post_json(
        &process.internal_socket,
        "/internal/v1/operations/dummy",
        body,
    )
}

fn assert_accepted_operation(response: HttpResponse) -> Value {
    assert_eq!(
        response.status,
        202,
        "dummy submit failed with HTTP {}:\n{}",
        response.status,
        response.text()
    );
    let operation = response.json();
    let id = operation["id"]
        .as_i64()
        .unwrap_or_else(|| panic!("operation missing integer id: {operation}"));
    assert!(id > 0, "operation id must be positive: {operation}");
    let status = operation["status"]
        .as_str()
        .unwrap_or_else(|| panic!("operation missing status: {operation}"));
    assert!(
        status == "queued" || status == "running",
        "unexpected accepted operation status {status:?}: {operation}"
    );
    operation
}

fn submit_dummy_accepted(process: &RoleProcess, body: &Value) -> Value {
    assert_accepted_operation(submit_dummy(process, body))
}

/// Retries `409 Conflict` until a rerun of the same resource is accepted (the
/// worker releases its resource lock just after persisting the terminal row).
fn submit_dummy_when_lock_released(process: &RoleProcess, body: &Value) -> Value {
    poll_until(
        &format!("dummy operation {body} accepted after resource lock release"),
        || {
            let response = submit_dummy(process, body);
            match response.status {
                202 => Ok(Some(assert_accepted_operation(response))),
                409 => Err(format!("resource still busy: {}", response.text())),
                other => panic!("unexpected dummy submit HTTP {other}: {}", response.text()),
            }
        },
    )
}

fn wait_operation_status(process: &RoleProcess, id: i64, expected: &str) -> Value {
    poll_until(
        &format!("operation {id} to reach status `{expected}`"),
        || {
            let response = get(
                &process.internal_socket,
                "/internal/v1/operations?limit=200",
            );
            if response.status != 200 {
                return Err(format!(
                    "operations list returned HTTP {}: {}",
                    response.status,
                    response.text()
                ));
            }
            let body = response.json();
            let operations = body["operations"]
                .as_array()
                .ok_or_else(|| format!("missing operations array: {body}"))?;
            let operation = operations
                .iter()
                .find(|operation| operation["id"].as_i64() == Some(id))
                .ok_or_else(|| format!("operation {id} not listed yet: {body}"))?;
            if operation["status"] == expected {
                Ok(Some(operation.clone()))
            } else {
                Err(format!(
                    "operation {id} has status {} (want {expected})",
                    operation["status"]
                ))
            }
        },
    )
}

fn pull_events(process: &RoleProcess) -> Value {
    let response = post_json(
        &process.internal_socket,
        "/internal/v1/events/pull",
        &json!({}),
    );
    assert_eq!(
        response.status,
        200,
        "event pull failed with HTTP {}:\n{}",
        response.status,
        response.text()
    );
    let summary = response.json();
    assert!(
        summary["pulled"].is_number(),
        "pull summary pulled must be numeric: {summary}"
    );
    assert!(
        summary["sources"].is_array(),
        "pull summary sources must be array: {summary}"
    );
    assert!(
        summary["errors"].is_array(),
        "pull summary errors must be array: {summary}"
    );
    summary
}

fn source_summary<'a>(summary: &'a Value, source: &str) -> &'a Value {
    summary["sources"]
        .as_array()
        .and_then(|sources| {
            sources
                .iter()
                .find(|entry| entry["source"].as_str() == Some(source))
        })
        .unwrap_or_else(|| panic!("source `{source}` missing from pull summary: {summary}"))
}

fn public_feed(process: &RoleProcess, query: &str) -> Value {
    let public_socket = process
        .public_socket
        .as_ref()
        .expect("Hub public socket configured");
    let path = if query.is_empty() {
        "/api/v1/events".to_owned()
    } else {
        format!("/api/v1/events?{query}")
    };
    let response = get(public_socket, &path);
    assert_eq!(
        response.status,
        200,
        "GET {path} failed with HTTP {}:\n{}",
        response.status,
        response.text()
    );
    let feed = response.json();
    assert!(
        feed.get("events").is_some_and(Value::is_array),
        "feed missing events array: {feed}"
    );
    assert!(
        feed.get("count").is_some_and(Value::is_number),
        "feed missing numeric count: {feed}"
    );
    assert!(
        feed.get("next_after").is_some(),
        "feed missing next_after: {feed}"
    );
    let events = feed["events"].as_array().expect("events array");
    assert_eq!(
        feed["count"].as_u64(),
        Some(events.len() as u64),
        "feed count mismatch: {feed}"
    );
    for event in events {
        assert_event_shape(event);
    }
    feed
}

fn kinds_for_operation(feed: &Value, operation_id: i64) -> Vec<String> {
    feed["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|event| event["operation_id"].as_i64() == Some(operation_id))
        .filter_map(|event| event["kind"].as_str().map(str::to_owned))
        .collect()
}

fn assert_operation_events(feed: &Value, operation_id: i64, expected_kinds: &[&str]) {
    let kinds = kinds_for_operation(feed, operation_id);
    for expected in expected_kinds {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "operation {operation_id} missing event kind {expected}: {kinds:?}"
        );
    }
    assert_eq!(
        kinds.len(),
        expected_kinds.len(),
        "unexpected event kinds for operation {operation_id}: {kinds:?}"
    );
}

#[test]
fn all_roles_start_and_report_health_and_manifests() {
    for role in Role::ALL {
        let fixture = RoleFixture::new(role);
        let process = RoleProcess::start(&fixture);

        let internal_health = get(&process.internal_socket, "/internal/v1/health");
        assert_health(&internal_health, role, "internal");

        let internal_status = get(&process.internal_socket, "/internal/v1/status");
        assert_eq!(
            internal_status.status,
            200,
            "internal status for {role}: {}",
            internal_status.text()
        );
        assert_manifest_shape(&internal_status.json(), role, &format!("internal {role}"));

        let internal_events = get(
            &process.internal_socket,
            "/internal/v1/events?after=0&limit=10",
        );
        assert_eq!(
            internal_events.status,
            200,
            "internal events for {role}: {}",
            internal_events.text()
        );
        let events = internal_events.json();
        assert!(events["events"].is_array(), "events payload: {events}");
        assert_eq!(events["count"], 0, "new role has no events yet: {events}");

        // The internal socket must never expose public health/status routes.
        assert_eq!(
            get(&process.internal_socket, "/healthz").status,
            404,
            "internal /healthz leaked for {role}"
        );
        assert_eq!(
            get(&process.internal_socket, "/api/status").status,
            404,
            "internal /api/status leaked for {role}"
        );

        if let Some(public_socket) = &process.public_socket {
            let public_health = get(public_socket, "/healthz");
            assert_health(&public_health, role, "public");

            let public_status = get(public_socket, "/api/status");
            assert_eq!(
                public_status.status,
                200,
                "public status for {role}: {}",
                public_status.text()
            );
            if role == Role::Sa3 {
                assert_sa3_legacy_manifest_shape(&public_status.json(), &format!("public {role}"));
            } else {
                assert_manifest_shape(&public_status.json(), role, &format!("public {role}"));
            }

            // The public socket must never expose internal routes.
            for path in [
                "/internal/v1/health",
                "/internal/v1/status",
                "/internal/v1/events",
            ] {
                let leaked = get(public_socket, path);
                assert_eq!(
                    leaked.status, 404,
                    "public {path} must not exist for {role}"
                );
            }
        } else {
            assert!(
                matches!(role, Role::Stats | Role::Session),
                "only stats/session may omit the public listener, got {role}"
            );
        }

        process.shutdown();
    }
}

#[test]
fn sa3_role_serves_legacy_routes_and_shared_webui_without_network() {
    let fixture = RoleFixture::new(Role::Sa3);
    // The legacy web UI performs a best-effort meeting listing. Point the
    // archive at a closed loopback port with a short timeout so the test never
    // contacts a real FTP host.
    let mut config = fs::read_to_string(&fixture.config_path).expect("read SA3 config");
    config.push_str(
        "\n[sa3]\nftp_server = \"127.0.0.1\"\nftp_port = 1\nbase_path = \"/tsg_sa/WG3_Security\"\nsync_path = \"/Meetings_3GPP_SYNC/SA3\"\nmy_company = \"BSI\"\ntimeout_secs = 1\n",
    );
    fs::write(&fixture.config_path, config).expect("write SA3 config");
    let process = RoleProcess::start(&fixture);
    let public_socket = process
        .public_socket
        .clone()
        .expect("SA3 fixture has public socket");

    let health = get(&public_socket, "/health");
    assert_eq!(
        health.status,
        200,
        "GET /health failed with HTTP {}:\n{}",
        health.status,
        health.text()
    );
    assert_eq!(
        health.json(),
        json!({
            "status": "healthy",
            "service": "SA3 Document Manager API",
            "version": env!("CARGO_PKG_VERSION"),
        })
    );

    let status = get(&public_socket, "/api/status");
    assert_eq!(
        status.status,
        200,
        "GET /api/status failed with HTTP {}:\n{}",
        status.status,
        status.text()
    );
    let manifest = status.json();
    assert_sa3_legacy_manifest_shape(&manifest, "public sa3");
    let object = manifest
        .as_object()
        .unwrap_or_else(|| panic!("SA3 status must be a JSON object: {manifest}"));
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from(["name", "version", "health", "data", "capabilities", "links"]),
        "legacy SA3 status must keep exactly the six legacy keys: {manifest}"
    );
    assert_eq!(manifest["name"], "SA3 Document Manager");
    assert_eq!(manifest["data"]["counts"]["indexes"], 0);
    assert!(manifest["data"]["updated_at"].is_null());
    assert_eq!(manifest["capabilities"], json!([]));

    let webui = get(&public_socket, "/webui");
    assert_eq!(
        webui.status,
        200,
        "GET /webui failed with HTTP {}:\n{}",
        webui.status,
        webui.text()
    );
    assert!(
        webui
            .header("content-type")
            .is_some_and(|value| value.starts_with("text/html")),
        "GET /webui must return HTML: {:?}",
        webui.header("content-type")
    );
    let html = webui.text();
    assert!(html.contains("<!doctype html>"), "missing doctype: {html}");
    assert!(
        html.contains("class=\"skip-link\""),
        "missing shared shell skip link"
    );
    assert!(
        html.contains("href=\"/static/app.css\""),
        "missing shared shell stylesheet"
    );
    assert!(html.contains("SA3 Document Manager"));
    assert!(html.contains("3GPP Glue"));
    assert!(!html.contains("<style"), "inline style element");
    assert!(!html.contains(" style="), "inline style attribute");
    assert!(!html.contains("<script>"), "inline script element");

    let invalid_table = request(
        &public_socket,
        "POST",
        "/table",
        &[("Content-Type", "application/json")],
        b"{not valid json",
    )
    .expect("POST /table with invalid JSON");
    assert_eq!(
        invalid_table.status,
        400,
        "POST /table invalid JSON failed with HTTP {}:\n{}",
        invalid_table.status,
        invalid_table.text()
    );
    assert_eq!(
        invalid_table.json(),
        json!({"success": false, "error": "No JSON body provided"})
    );

    process.shutdown();
}

#[test]
fn stats_role_serves_internal_stats_status_without_public_listener() {
    let fixture = RoleFixture::new(Role::Stats);
    assert!(
        fixture.public_socket.is_none(),
        "Stats is internal-only and must not configure a public socket"
    );
    let process = RoleProcess::start(&fixture);
    assert!(
        process.public_socket.is_none(),
        "Stats process must not expose a public listener"
    );

    let status = get(&process.internal_socket, "/internal/v1/stats/status");
    assert_eq!(
        status.status,
        200,
        "internal stats status failed: {}",
        status.text()
    );
    let manifest = status.json();
    assert_eq!(manifest["role"], "stats", "stats status role: {manifest}");
    assert_eq!(manifest["name"], "Stats", "stats status name: {manifest}");
    assert!(
        manifest["health"]["ok"].is_boolean(),
        "stats status health: {manifest}"
    );
    assert!(
        manifest["health"]["detail"].is_string(),
        "stats status health detail: {manifest}"
    );
    assert_eq!(
        manifest["links"]["status"], "/internal/v1/stats/status",
        "stats status link: {manifest}"
    );
    assert!(
        manifest["capabilities"].is_array(),
        "stats status capabilities: {manifest}"
    );

    process.shutdown();
}

#[test]
fn supervisor_without_public_listener_runs_internal_only() {
    let fixture = RoleFixture::new(Role::MeetingsSupervisor).without_public();
    assert!(fixture.public_socket.is_none());
    let process = RoleProcess::start(&fixture);

    assert_health(
        &get(&process.internal_socket, "/internal/v1/health"),
        Role::MeetingsSupervisor,
        "internal",
    );
    let status = get(&process.internal_socket, "/internal/v1/status");
    assert_eq!(status.status, 200);
    assert_manifest_shape(
        &status.json(),
        Role::MeetingsSupervisor,
        "internal supervisor",
    );

    process.shutdown();
}

#[test]
fn hub_auth_and_feed_and_dummy_operation_over_sockets() {
    let fixture = RoleFixture::new(Role::Hub);
    let process = RoleProcess::start(&fixture);
    let public_socket = process
        .public_socket
        .clone()
        .expect("Hub fixture has public socket");

    // Public login page renders CSRF and issues an HttpOnly anonymous session.
    let login_page = get(&public_socket, "/login");
    assert_eq!(
        login_page.status,
        200,
        "GET /login failed: {}",
        login_page.text()
    );
    let login_html = login_page.text();
    assert!(login_html.contains("type=\"password\""));
    assert!(login_html.contains("name=\"token\""));
    let csrf = extract_csrf(&login_html);
    assert!(!csrf.is_empty(), "login CSRF token must not be empty");
    let set_cookie = login_page
        .header("set-cookie")
        .expect("GET /login must set a session cookie");
    assert!(
        set_cookie.contains("HttpOnly"),
        "login cookie must be HttpOnly: {set_cookie}"
    );
    let mut jar = CookieJar::default();
    jar.absorb(&login_page);
    let anonymous_session = jar
        .get("glue_session")
        .expect("anonymous session cookie")
        .to_owned();
    assert_eq!(anonymous_session.len(), 64);

    // Wrong operator token: 401, unauthenticated shell, no cookie rotation.
    let wrong = post_form(
        &public_socket,
        "/login",
        &format!("token=wrong-token&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        wrong.status,
        401,
        "wrong token login: HTTP {}\n{}",
        wrong.status,
        wrong.text()
    );
    let wrong_html = wrong.text();
    assert!(wrong_html.contains("Invalid operator token."));
    assert!(
        !wrong_html.contains("action=\"/logout\""),
        "wrong token must not render the authenticated shell"
    );
    assert!(
        wrong.headers_named("set-cookie").is_empty(),
        "wrong token must not rotate the session cookie"
    );
    jar.absorb(&wrong);
    assert_eq!(
        jar.get("glue_session"),
        Some(anonymous_session.as_str()),
        "anonymous session must be preserved after failed login"
    );
    let anonymous_home = get_with_cookie(&public_socket, "/", &jar);
    assert_eq!(anonymous_home.status, 200);
    let anonymous_home_html = anonymous_home.text();
    assert!(!anonymous_home_html.contains("action=\"/logout\""));
    assert!(anonymous_home_html.contains("Operator login"));

    // Correct token: 303 redirect, rotated authenticated cookie, operator pill.
    let login = post_form(
        &public_socket,
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}"),
        Some(&jar),
    );
    assert_eq!(
        login.status,
        303,
        "correct token login: HTTP {}\n{}",
        login.status,
        login.text()
    );
    assert_eq!(login.header("location"), Some("/"));
    let rotated_cookie = login
        .header("set-cookie")
        .expect("successful login must rotate the session cookie");
    assert!(
        rotated_cookie.contains("HttpOnly"),
        "rotated cookie must be HttpOnly: {rotated_cookie}"
    );
    jar.absorb(&login);
    let authenticated_session = jar
        .get("glue_session")
        .expect("authenticated session cookie")
        .to_owned();
    assert_ne!(authenticated_session, anonymous_session);
    assert_eq!(authenticated_session.len(), 64);

    let home = get_with_cookie(&public_socket, "/", &jar);
    assert_eq!(home.status, 200);
    let home_html = home.text();
    assert!(
        home_html.contains("action=\"/logout\""),
        "authenticated home must show logout form"
    );
    assert!(
        home_html.contains(">operator<"),
        "authenticated home must show operator pill"
    );

    // Dummy operation via the internal socket.
    let operation = submit_dummy_accepted(&process, &json!({}));
    let operation_id = operation["id"].as_i64().expect("operation id");
    let finished = wait_operation_status(&process, operation_id, "succeeded");
    assert_eq!(finished["kind"], "dummy");
    assert_eq!(finished["resource"], "dummy");
    assert!(
        finished["result"]
            .as_str()
            .is_some_and(|result| result.contains("\"ok\":true")),
        "unexpected dummy result: {finished}"
    );

    // Pull Hub's local log into the aggregate feed.
    let summary = pull_events(&process);
    assert!(
        summary["errors"].as_array().is_some_and(Vec::is_empty),
        "local pull errors: {}",
        summary["errors"]
    );
    let local = source_summary(&summary, "hub");
    assert!(
        local["inserted"].as_u64().unwrap_or(0) >= 3,
        "expected local events inserted: {local}"
    );

    let feed = public_feed(&process, "source=hub&limit=50");
    assert_operation_events(
        &feed,
        operation_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );
    let operation_events: Vec<&Value> = feed["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|event| event["operation_id"].as_i64() == Some(operation_id))
        .collect();
    assert!(
        operation_events
            .iter()
            .all(|event| event["source"] == "hub" && event["key"] == "dummy"),
        "unexpected dummy events: {operation_events:?}"
    );

    // Filters: search matches resource/key, kind filters transitions.
    let search_feed = public_feed(&process, "source=hub&search=dummy&limit=50");
    assert_operation_events(
        &search_feed,
        operation_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );
    let kind_feed = public_feed(&process, "source=hub&kind=operation.succeeded&limit=50");
    assert!(kind_feed["events"]
        .as_array()
        .expect("events array")
        .iter()
        .any(|event| event["operation_id"].as_i64() == Some(operation_id)));

    // Failure releases the resource lock; explicit rerun succeeds and both
    // transitions appear in the aggregate feed.
    let failing = submit_dummy_accepted(&process, &json!({"resource": "rerun-test", "fail": true}));
    let failing_id = failing["id"].as_i64().expect("failing operation id");
    let failed = wait_operation_status(&process, failing_id, "failed");
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|error| error.contains("requested failure")),
        "failed operation must carry the task error: {failed}"
    );
    let rerun = submit_dummy_when_lock_released(&process, &json!({"resource": "rerun-test"}));
    let rerun_id = rerun["id"].as_i64().expect("rerun operation id");
    assert_ne!(failing_id, rerun_id);
    let rerun_finished = wait_operation_status(&process, rerun_id, "succeeded");
    assert_eq!(rerun_finished["resource"], "rerun-test");

    let summary = pull_events(&process);
    assert!(
        summary["errors"].as_array().is_some_and(Vec::is_empty),
        "pull after rerun errors: {}",
        summary["errors"]
    );
    let rerun_feed = public_feed(&process, "source=hub&search=rerun-test&limit=50");
    assert_operation_events(
        &rerun_feed,
        failing_id,
        &["operation.queued", "operation.started", "operation.failed"],
    );
    assert_operation_events(
        &rerun_feed,
        rerun_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );
    let failed_event = rerun_feed["events"]
        .as_array()
        .expect("events array")
        .iter()
        .find(|event| {
            event["operation_id"].as_i64() == Some(failing_id)
                && event["kind"] == "operation.failed"
        })
        .expect("operation.failed event");
    assert_eq!(failed_event["severity"], "error");
    let failed_only = public_feed(&process, "source=hub&kind=operation.failed&limit=50");
    assert!(failed_only["events"]
        .as_array()
        .expect("events array")
        .iter()
        .any(|event| event["operation_id"].as_i64() == Some(failing_id)));

    // Public /activity renders operations and aggregated events server-side.
    let activity = get(&public_socket, "/activity");
    assert_eq!(
        activity.status,
        200,
        "GET /activity failed: {}",
        activity.text()
    );
    let activity_html = activity.text();
    assert!(activity_html.contains("<h1>Activity</h1>"));
    assert!(activity_html.contains("dummy"));
    assert!(activity_html.contains("rerun-test"));
    assert!(activity_html.contains("operation.succeeded"));
    assert!(activity_html.contains("operation.failed"));
    assert!(activity_html.contains("succeeded"));
    assert!(activity_html.contains("failed"));

    process.shutdown();
}

#[test]
fn hub_pulls_peer_events_across_processes_and_survives_restart() {
    // Peer Hub with its own state dir and sockets.
    let peer_fixture = RoleFixture::new(Role::Hub);
    let peer = RoleProcess::start(&peer_fixture);

    // Primary Hub aggregates the peer's internal socket as `peerhub`.
    let primary_fixture = RoleFixture::new(Role::Hub)
        .with_peers(&[("peerhub", peer_fixture.internal_socket.as_path())]);
    let primary = RoleProcess::start(&primary_fixture);

    // First peer operation produces queued/started/succeeded events.
    let first_operation = submit_dummy_accepted(&peer, &json!({}));
    let first_id = first_operation["id"].as_i64().expect("peer operation id");
    wait_operation_status(&peer, first_id, "succeeded");

    let first_pull = pull_events(&primary);
    assert!(
        first_pull["errors"].as_array().is_some_and(Vec::is_empty),
        "first pull errors: {}",
        first_pull["errors"]
    );
    let peer_summary = source_summary(&first_pull, "peerhub");
    assert_eq!(
        peer_summary["fetched"], 3,
        "first peer pull: {peer_summary}"
    );
    assert_eq!(
        peer_summary["inserted"], 3,
        "first peer pull: {peer_summary}"
    );
    assert!(
        peer_summary.get("error").is_none_or(Value::is_null),
        "first peer pull must not report an error: {peer_summary}"
    );
    let cursor_after_first = peer_summary["cursor"]
        .as_i64()
        .expect("peerhub cursor after first pull");
    assert!(cursor_after_first >= 3);
    let local_summary = source_summary(&first_pull, "hub");
    assert_eq!(
        local_summary["inserted"], 0,
        "no local Hub events yet: {local_summary}"
    );

    let peer_feed = public_feed(&primary, "source=peerhub&limit=50");
    assert_eq!(peer_feed["count"], 3);
    let peer_events = peer_feed["events"].as_array().expect("events array");
    assert!(peer_events.iter().all(|event| event["source"] == "peerhub"));
    assert_operation_events(
        &peer_feed,
        first_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );

    // Pulling again is idempotent and keeps the durable cursor.
    let second_pull = pull_events(&primary);
    assert!(second_pull["errors"].as_array().is_some_and(Vec::is_empty));
    let peer_again = source_summary(&second_pull, "peerhub");
    assert_eq!(peer_again["fetched"], 0, "idempotent pull: {peer_again}");
    assert_eq!(peer_again["inserted"], 0, "idempotent pull: {peer_again}");
    assert_eq!(
        peer_again["cursor"], cursor_after_first,
        "cursor must stay durable: {peer_again}"
    );
    assert_eq!(source_summary(&second_pull, "hub")["inserted"], 0);
    assert_eq!(public_feed(&primary, "source=peerhub&limit=50")["count"], 3);

    // Second peer operation appends only its three new events.
    let second_operation = submit_dummy_accepted(&peer, &json!({"resource": "peer-second"}));
    let second_id = second_operation["id"]
        .as_i64()
        .expect("second peer operation id");
    wait_operation_status(&peer, second_id, "succeeded");
    let third_pull = pull_events(&primary);
    assert!(third_pull["errors"].as_array().is_some_and(Vec::is_empty));
    let peer_third = source_summary(&third_pull, "peerhub");
    assert_eq!(peer_third["fetched"], 3, "second peer pull: {peer_third}");
    assert_eq!(peer_third["inserted"], 3, "second peer pull: {peer_third}");
    let cursor_after_second = peer_third["cursor"]
        .as_i64()
        .expect("peerhub cursor after second pull");
    assert!(cursor_after_second > cursor_after_first);

    let expanded_feed = public_feed(&primary, "source=peerhub&limit=50");
    assert_eq!(expanded_feed["count"], 6);
    let source_ids: BTreeSet<i64> = expanded_feed["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|event| event["source_event_id"].as_i64().expect("source_event_id"))
        .collect();
    assert_eq!(
        source_ids.len(),
        6,
        "aggregate feed must not duplicate peer events"
    );
    assert_operation_events(
        &expanded_feed,
        second_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );

    // Local Hub operation and events remain independent of peer pulls.
    let local_operation = submit_dummy_accepted(&primary, &json!({"resource": "local-op"}));
    let local_id = local_operation["id"].as_i64().expect("local operation id");
    wait_operation_status(&primary, local_id, "succeeded");
    let fourth_pull = pull_events(&primary);
    assert!(fourth_pull["errors"].as_array().is_some_and(Vec::is_empty));
    assert_eq!(source_summary(&fourth_pull, "hub")["inserted"], 3);
    assert_eq!(source_summary(&fourth_pull, "peerhub")["inserted"], 0);
    let local_feed = public_feed(&primary, "source=hub&limit=50");
    assert_eq!(local_feed["count"], 3);
    assert_operation_events(
        &local_feed,
        local_id,
        &[
            "operation.queued",
            "operation.started",
            "operation.succeeded",
        ],
    );

    // Peer goes away: pull still returns 200 with a per-source error, keeps
    // the cursor unchanged and preserves existing aggregate rows.
    peer.shutdown();
    let failed_pull = pull_events(&primary);
    assert_eq!(
        failed_pull["pulled"], 0,
        "failed pull summary: {failed_pull}"
    );
    let failed_peer = source_summary(&failed_pull, "peerhub");
    assert_eq!(failed_peer["fetched"], 0);
    assert_eq!(failed_peer["inserted"], 0);
    assert_eq!(
        failed_peer["cursor"], cursor_after_second,
        "cursor must not advance on peer failure: {failed_peer}"
    );
    assert!(
        failed_peer["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "expected per-source error for unreachable peer: {failed_peer}"
    );
    assert!(
        failed_pull["errors"]
            .as_array()
            .expect("errors array")
            .iter()
            .any(|error| error
                .as_str()
                .is_some_and(|message| message.starts_with("peerhub: "))),
        "expected peerhub error entry: {}",
        failed_pull["errors"]
    );
    let local_after_failure = source_summary(&failed_pull, "hub");
    assert_eq!(local_after_failure["inserted"], 0);
    assert!(local_after_failure.get("error").is_none_or(Value::is_null));
    assert_eq!(public_feed(&primary, "source=peerhub&limit=50")["count"], 6);
    assert_eq!(public_feed(&primary, "source=hub&limit=50")["count"], 3);

    // Restart the primary Hub with the same state dir and config: existing
    // events persist, nothing duplicates and the durable cursor stays put.
    primary.shutdown();
    let restarted = RoleProcess::start(&primary_fixture);
    assert_eq!(
        public_feed(&restarted, "source=peerhub&limit=50")["count"],
        6
    );
    assert_eq!(public_feed(&restarted, "source=hub&limit=50")["count"], 3);
    let local_restarted = public_feed(&restarted, "source=hub&search=local-op&limit=50");
    assert_eq!(local_restarted["count"], 3);

    let restart_pull = pull_events(&restarted);
    assert_eq!(restart_pull["pulled"], 0);
    let restart_peer = source_summary(&restart_pull, "peerhub");
    assert_eq!(restart_peer["inserted"], 0);
    assert_eq!(
        restart_peer["cursor"], cursor_after_second,
        "cursor must survive Hub restart: {restart_peer}"
    );
    assert!(
        restart_peer["error"].as_str().is_some(),
        "peer is still down after Hub restart: {restart_peer}"
    );
    assert!(restart_pull["errors"]
        .as_array()
        .expect("errors array")
        .iter()
        .any(|error| error
            .as_str()
            .is_some_and(|message| message.starts_with("peerhub: "))));
    assert_eq!(
        public_feed(&restarted, "source=peerhub&limit=50")["count"],
        6
    );
    assert_eq!(public_feed(&restarted, "source=hub&limit=50")["count"], 3);

    restarted.shutdown();
}

#[test]
fn config_role_mismatch_exits_non_zero_without_binding_sockets() {
    let fixture = RoleFixture::new(Role::Hub);
    let output = Command::new(env!("CARGO_BIN_EXE_glue"))
        .args(["serve", "--role", "specs", "-c"])
        .arg(&fixture.config_path)
        .output()
        .expect("run glue with mismatched role");
    assert!(
        !output.status.success(),
        "mismatched role unexpectedly exited successfully"
    );
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not match config role"),
        "unexpected stderr: {stderr}"
    );
    assert!(!fixture.internal_socket.exists());
    if let Some(public_socket) = &fixture.public_socket {
        assert!(!public_socket.exists());
    }
}
