use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::{Config, ConfigError, ListenerSpec, Role};
use glue_core::events::{EventLog, NewEvent, Severity};
use glue_web::hub::{
    DummyOperationRequest, EventQuery, PullSummary, SourcePullSummary, HUB_SOURCE, PULL_BATCH_LIMIT,
};
use glue_web::listener::{bind_listener, BoundListener};
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-test-operator-token-value";

fn write_secret(root: &Path) -> PathBuf {
    let path = root.join("operator.token");
    fs::write(&path, format!("{OPERATOR_TOKEN}\n")).expect("write operator secret");
    path
}

fn hub_config(root: &Path, peers: &[(&str, &Path)]) -> Config {
    let secret = write_secret(root);
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let mut toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state.display(),
        public.display(),
        internal.display(),
        secret.display()
    );
    if !peers.is_empty() {
        toml.push_str("\n[hub.peers]\n");
        for (name, socket) in peers {
            toml.push_str(&format!("{name} = \"{}\"\n", socket.display()));
        }
    }
    Config::from_toml_str(&toml).expect("valid hub fixture config")
}

fn build_hub(root: &Path, peers: &[(&str, &Path)]) -> RoleApp {
    build_role_app(hub_config(root, peers)).expect("build hub app")
}

fn peer_role_config(root: &Path, role: Role, socket: &Path) -> Config {
    let secret = write_secret(root);
    let state = root.join("peer-state");
    let public = root.join("run/peer-public.sock");
    let auth = if role.requires_operator_auth() {
        format!(
            "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            secret.display()
        )
    } else {
        String::new()
    };
    let public_line = if role.requires_public_listener() {
        format!("public_listener = \"{}\"\n", public.display())
    } else {
        String::new()
    };
    let toml = format!(
        "role = \"{}\"\nstate_dir = \"{}\"\n{public_line}internal_listener = \"{}\"\n{auth}",
        role.as_str(),
        state.display(),
        socket.display(),
    );
    Config::from_toml_str(&toml).expect("valid peer fixture config")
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

fn post_json(path: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method("POST").uri(path);
    let payload = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            value.to_string()
        }
        None => String::new(),
    };
    builder.body(Body::from(payload)).expect("POST request")
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON")
}

async fn submit_dummy(app: &RoleApp, resource: &str, fail: bool) -> Value {
    let (status, _, body) = send(
        &app.internal,
        post_json(
            "/internal/v1/operations/dummy",
            Some(json!({ "resource": resource, "fail": fail })),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    json_body(&body)
}

fn wait_operation(
    app: &RoleApp,
    operation_id: i64,
    expect_status: &str,
) -> glue_core::ops::Operation {
    let runtime = app.state.hub().expect("hub runtime");
    let operation = runtime
        .runner()
        .wait(operation_id, Duration::from_secs(10))
        .expect("wait operation")
        .expect("operation terminates");
    assert_eq!(operation.status.as_str(), expect_status);
    operation
}

async fn pull(app: &RoleApp) -> PullSummary {
    let (status, _, body) = send(&app.internal, post_json("/internal/v1/events/pull", None)).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).expect("pull summary JSON")
}

fn source_events(events: &[Value]) -> Vec<(&str, i64)> {
    events
        .iter()
        .map(|event| {
            (
                event["source"].as_str().expect("event source"),
                event["id"].as_i64().expect("aggregate id"),
            )
        })
        .collect()
}

#[test]
fn hub_config_peers_parse_and_validate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let secret = write_secret(root);
    let base = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
"#,
        root.join("state").display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        secret.display()
    );

    // No hub section defaults to an empty peer map.
    let config = Config::from_toml_str(&base).expect("hub without [hub]");
    assert!(config.hub.is_none());

    let with_peers = format!(
        r#"{base}
[hub.peers]
specs = "{}"
stats_1 = "{}"
"#,
        root.join("run/specs.sock").display(),
        root.join("run/stats.sock").display()
    );
    let config = Config::from_toml_str(&with_peers).expect("valid peers");
    let hub = config.hub.expect("hub section");
    assert_eq!(hub.peers.len(), 2);
    assert_eq!(hub.peers.get("specs"), Some(&root.join("run/specs.sock")));
    assert_eq!(hub.peers.get("stats_1"), Some(&root.join("run/stats.sock")));

    let empty_peers = format!("{base}\n[hub]\n[hub.peers]\n");
    let config = Config::from_toml_str(&empty_peers).expect("empty peers table");
    assert!(config.hub.expect("hub section").peers.is_empty());

    let relative = format!("{base}\n[hub.peers]\nspecs = \"relative/specs.sock\"\n");
    let error = Config::from_toml_str(&relative).expect_err("relative peer path rejected");
    let ConfigError::Validation(errors) = &error else {
        panic!("expected validation error, got {error:?}");
    };
    assert!(
        errors
            .issues()
            .iter()
            .any(|issue| issue.field == "hub.peers.specs" && issue.message.contains("absolute")),
        "{:?}",
        errors.issues()
    );

    let invalid_name = format!("{base}\n[hub.peers]\n\"bad name!\" = \"/tmp/bad.sock\"\n");
    let error = Config::from_toml_str(&invalid_name).expect_err("invalid peer name rejected");
    let ConfigError::Validation(errors) = &error else {
        panic!("expected validation error, got {error:?}");
    };
    assert!(
        errors
            .issues()
            .iter()
            .any(|issue| issue.field == "hub.peers.bad name!" && issue.message.contains("ASCII")),
        "{:?}",
        errors.issues()
    );

    let reserved = format!("{base}\n[hub.peers]\nhub = \"/tmp/hub.sock\"\n");
    let error = Config::from_toml_str(&reserved).expect_err("reserved peer name rejected");
    let ConfigError::Validation(errors) = &error else {
        panic!("expected validation error, got {error:?}");
    };
    assert!(
        errors
            .issues()
            .iter()
            .any(|issue| issue.field == "hub.peers.hub" && issue.message.contains("reserved")),
        "{:?}",
        errors.issues()
    );

    let unknown_peer_field = format!("{base}\n[hub]\nunknown = 1\n");
    let error = Config::from_toml_str(&unknown_peer_field).expect_err("unknown hub field");
    assert!(matches!(error, ConfigError::Parse { .. }), "{error:?}");

    // Peers belong to Hub configs only: other roles reject a [hub] section.
    let non_hub = format!(
        r#"role = "stats"
state_dir = "{}"
internal_listener = "{}"

[hub.peers]
specs = "/tmp/specs.sock"
"#,
        root.join("stats-state").display(),
        root.join("run/stats-internal.sock").display()
    );
    let error = Config::from_toml_str(&non_hub).expect_err("non-hub peer section rejected");
    let ConfigError::Validation(errors) = &error else {
        panic!("expected validation error, got {error:?}");
    };
    assert!(errors
        .issues()
        .iter()
        .any(|issue| issue.field == "hub" && issue.message.contains("not valid for role")));
}

#[tokio::test]
async fn hub_dummy_events_aggregate_filters_and_survive_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, &[]);

    let (status, _, body) = send(
        &app.internal,
        post_json("/internal/v1/operations/dummy", None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let operation = json_body(&body);
    assert_eq!(operation["kind"], "dummy");
    assert_eq!(operation["resource"], "dummy");
    assert_eq!(operation["status"], "queued");
    let operation_id = operation["id"].as_i64().expect("operation id");

    let finished = wait_operation(&app, operation_id, "succeeded");
    assert_eq!(finished.result.as_deref(), Some(r#"{"ok":true}"#));

    let (status, _, body) = send(&app.internal, get("/internal/v1/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let operations = json_body(&body);
    assert_eq!(operations["count"], 1);
    assert_eq!(operations["operations"][0]["id"], operation_id);
    assert_eq!(operations["operations"][0]["status"], "succeeded");
    assert_eq!(operations["operations"][0]["result"], r#"{"ok":true}"#);

    // The public feed is deterministic: no implicit pull has happened yet.
    let (status, _, body) = send(app.public.as_ref().unwrap(), get("/api/v1/events")).await;
    assert_eq!(status, StatusCode::OK);
    let feed = json_body(&body);
    assert_eq!(feed["events"], json!([]));
    assert_eq!(feed["count"], 0);
    assert!(feed["next_after"].is_null());

    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 3);
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.sources.len(), 1);
    let local = &summary.sources[0];
    assert_eq!(local.source, HUB_SOURCE);
    assert_eq!(local.fetched, 3);
    assert_eq!(local.inserted, 3);
    assert_eq!(local.batches, 1);
    assert_eq!(local.cursor, 3);
    assert_eq!(local.error, None);

    let public = app.public.as_ref().expect("hub public router");
    let (status, _, body) = send(public, get("/api/v1/events")).await;
    assert_eq!(status, StatusCode::OK);
    let feed = json_body(&body);
    assert_eq!(feed["count"], 3);
    assert_eq!(feed["next_after"], 3);
    let events = feed["events"].as_array().expect("events array");
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "operation.succeeded",
            "operation.started",
            "operation.queued"
        ],
        "default feed is newest first"
    );
    for event in events {
        assert_eq!(event["source"], "hub");
        assert_eq!(event["severity"], "info");
        assert_eq!(event["operation_id"], operation_id);
        assert!(event["source_event_id"].as_i64().is_some());
        assert!(event["created_at"].as_str().is_some());
        assert!(event["ingested_at"].as_str().is_some());
        assert!(event["payload"].is_object());
    }
    let first_id = events[2]["id"].as_i64().expect("queued id");
    let last_id = events[0]["id"].as_i64().expect("succeeded id");

    // Filters.
    let (_, _, body) = send(public, get("/api/v1/events?kind=operation.succeeded")).await;
    let filtered = json_body(&body);
    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["events"][0]["kind"], "operation.succeeded");

    let (_, _, body) = send(public, get("/api/v1/events?severity=error")).await;
    assert_eq!(json_body(&body)["count"], 0);

    let (_, _, body) = send(public, get("/api/v1/events?source=hub")).await;
    assert_eq!(json_body(&body)["count"], 3);

    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    assert_eq!(json_body(&body)["count"], 0);

    let (_, _, body) = send(public, get("/api/v1/events?search=SUCCEEDED")).await;
    let searched = json_body(&body);
    assert_eq!(searched["count"], 1);
    assert_eq!(searched["events"][0]["kind"], "operation.succeeded");

    let (_, _, body) = send(public, get("/api/v1/events?search=HUB")).await;
    assert_eq!(json_body(&body)["count"], 3);

    // Cursor polling (`after`) is ascending; default and `before` are newest first.
    let (_, _, body) = send(public, get("/api/v1/events?after=0&limit=2")).await;
    let page = json_body(&body);
    assert_eq!(page["count"], 2);
    let ids: Vec<i64> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![first_id, first_id + 1]);
    assert_eq!(page["next_after"], first_id + 1);
    let (_, _, body) = send(
        public,
        get(&format!("/api/v1/events?after={}&limit=10", first_id + 1)),
    )
    .await;
    let rest = json_body(&body);
    assert_eq!(rest["count"], 1);
    let rest_ids: Vec<i64> = rest["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["id"].as_i64().unwrap())
        .collect();
    assert_eq!(rest_ids, vec![last_id]);
    assert_eq!(rest["next_after"], last_id);

    let (_, _, body) = send(public, get(&format!("/api/v1/events?before={last_id}"))).await;
    let before = json_body(&body);
    assert_eq!(before["count"], 2);
    assert_eq!(before["events"][0]["id"], first_id + 1);

    let (_, _, body) = send(public, get("/api/v1/events?limit=0")).await;
    assert_eq!(json_body(&body)["count"], 1, "limit is clamped to 1..200");

    // Second pull is a durable no-op.
    let summary = pull(&app).await;
    assert_eq!(
        summary,
        PullSummary {
            pulled: 0,
            sources: vec![SourcePullSummary {
                source: "hub".to_owned(),
                fetched: 0,
                inserted: 0,
                cursor: last_id,
                batches: 0,
                error: None,
            }],
            errors: Vec::new(),
        }
    );

    // Restart the Hub app against the same state dir: aggregate and cursor survive.
    drop(app);
    let app = build_hub(root, &[]);
    let public = app.public.as_ref().expect("hub public router");
    let (_, _, body) = send(public, get("/api/v1/events")).await;
    let feed = json_body(&body);
    assert_eq!(feed["count"], 3, "persisted aggregate survives restart");
    assert_eq!(source_events(feed["events"].as_array().unwrap()).len(), 3);
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 0);
    assert_eq!(summary.sources[0].cursor, last_id);

    // New operation events append exactly once after restart.
    let new_operation = submit_dummy(&app, "dummy", false).await;
    let new_id = new_operation["id"].as_i64().expect("new op id");
    assert_ne!(new_id, operation_id);
    wait_operation(&app, new_id, "succeeded");
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 3);
    let summary_again = pull(&app).await;
    assert_eq!(summary_again.pulled, 0);
    let (_, _, body) = send(public, get("/api/v1/events")).await;
    let feed = json_body(&body);
    assert_eq!(feed["count"], 6);
    let ids: Vec<i64> = feed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["id"].as_i64().unwrap())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 6, "no duplicate aggregate rows");
    assert_eq!(source_events(feed["events"].as_array().unwrap()).len(), 6);
}

#[tokio::test]
async fn dummy_failure_validation_and_busy_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, &[]);

    let (status, _, body) = send(
        &app.internal,
        post_json(
            "/internal/v1/operations/dummy",
            Some(json!({ "resource": "bad resource!" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = json_body(&body);
    assert_eq!(error["error"], "invalid_resource");

    let (status, _, body) = send(
        &app.internal,
        post_json(
            "/internal/v1/operations/dummy",
            Some(json!({ "fail": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let operation = json_body(&body);
    let operation_id = operation["id"].as_i64().expect("op id");
    let finished = wait_operation(&app, operation_id, "failed");
    assert_eq!(finished.error.as_deref(), Some("requested failure"));
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 3);
    let public = app.public.as_ref().expect("public router");
    let (_, _, body) = send(public, get("/api/v1/events")).await;
    let feed = json_body(&body);
    assert_eq!(feed["events"][0]["kind"], "operation.failed");
    assert_eq!(feed["events"][0]["severity"], "error");

    // Hold a resource lock through the runner, then verify the API returns 409.
    let runtime = app.state.hub().expect("hub runtime");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let hold = runtime
        .runner()
        .submit(
            "dummy",
            Some("locked-resource"),
            None,
            Some("test"),
            move || {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(Some(json!({"ok": true}).to_string()))
            },
        )
        .expect("submit held task");
    let glue_core::task::SubmitOutcome::Accepted(held) = hold else {
        panic!("expected accepted held operation");
    };
    let (status, _, body) = send(
        &app.internal,
        post_json(
            "/internal/v1/operations/dummy",
            Some(json!({ "resource": "locked-resource" })),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let busy = json_body(&body);
    assert_eq!(busy["error"], "busy");
    assert_eq!(busy["resource"], "locked-resource");
    assert_eq!(busy["operation_id"], held.id);
    release_tx.send(()).expect("release held task");
    wait_operation(&app, held.id, "succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_aggregation_cursor_batching_error_and_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let peer_socket = root.join("run/peer-internal.sock");
    let peer_config = peer_role_config(root, Role::Specs, &peer_socket);
    let peer_state = peer_config.state_dir.clone();
    let peer_log = EventLog::open(peer_state.join("operations.db")).expect("peer event log");
    for index in 1..=3 {
        peer_log
            .append(
                &NewEvent::new(
                    format!("spec.event.{index}"),
                    "specs",
                    Severity::Info,
                    json!({"index": index}),
                )
                .with_key(format!("33.50{index}")),
            )
            .expect("append peer event");
    }
    let peer_app = build_role_app(peer_config.clone()).expect("build specs app");
    let peer_bound: BoundListener = bind_listener(&ListenerSpec::Unix(peer_socket.clone()))
        .await
        .expect("bind peer socket");
    let (peer_shutdown_tx, peer_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let peer_server = tokio::spawn(async move {
        peer_bound
            .serve(peer_app.internal, async move {
                let _ = peer_shutdown_rx.await;
            })
            .await
    });

    let peers = [("specs", peer_socket.as_path())];
    let app = build_hub(root, &peers);
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 3);
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.sources.len(), 2);
    assert_eq!(summary.sources[0].source, "hub");
    let specs = &summary.sources[1];
    assert_eq!(specs.source, "specs");
    assert_eq!(specs.fetched, 3);
    assert_eq!(specs.inserted, 3);
    assert_eq!(specs.cursor, 3);
    assert_eq!(specs.error, None);
    assert_eq!(app.state.hub().unwrap().cursor("specs").unwrap(), 3);

    let public = app.public.as_ref().expect("public router");
    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    let feed = json_body(&body);
    assert_eq!(feed["count"], 3);
    for event in feed["events"].as_array().unwrap() {
        assert_eq!(event["source"], "specs");
        assert_eq!(event["severity"], "info");
        assert!(event["kind"].as_str().unwrap().starts_with("spec.event."));
    }
    let newest = &feed["events"][0];
    assert_eq!(newest["source_event_id"], 3);
    assert_eq!(newest["key"], "33.503");

    // Pull again: nothing new, cursor durable.
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 0);
    assert_eq!(summary.sources[1].cursor, 3);

    // New peer event is picked up incrementally only once.
    peer_log
        .append(&NewEvent::new(
            "spec.event.4",
            "specs",
            Severity::Warning,
            json!({"index": 4}),
        ))
        .expect("append fourth peer event");
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 1);
    assert_eq!(summary.sources[1].fetched, 1);
    assert_eq!(summary.sources[1].inserted, 1);
    assert_eq!(summary.sources[1].cursor, 4);
    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    assert_eq!(json_body(&body)["count"], 4);

    // Emit another peer event, then stop the peer server: pull fails per source
    // without advancing the cursor, and existing aggregate rows stay intact.
    peer_log
        .append(&NewEvent::new(
            "spec.event.5",
            "specs",
            Severity::Error,
            json!({"index": 5}),
        ))
        .expect("append fifth peer event");
    peer_shutdown_tx.send(()).expect("shutdown peer");
    peer_server
        .await
        .expect("join peer server")
        .expect("peer serve");
    assert!(!peer_socket.exists(), "peer socket removed on shutdown");

    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 0);
    let specs = &summary.sources[1];
    assert_eq!(specs.source, "specs");
    assert_eq!(specs.fetched, 0);
    assert_eq!(specs.inserted, 0);
    assert_eq!(specs.cursor, 4, "cursor unchanged on error");
    assert!(specs.error.is_some());
    assert_eq!(summary.errors.len(), 1);
    assert!(
        summary.errors[0].starts_with("specs: "),
        "{:?}",
        summary.errors
    );
    assert!(app
        .state
        .hub()
        .unwrap()
        .last_error("specs")
        .unwrap()
        .is_some());
    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    assert_eq!(json_body(&body)["count"], 4, "existing rows retained");

    // Restart Hub while the peer is down: no duplicates and cursor remains durable.
    drop(app);
    let app = build_hub(root, &peers);
    let public = app.public.as_ref().expect("public router");
    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    assert_eq!(json_body(&body)["count"], 4);
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 0);
    assert_eq!(summary.sources[1].cursor, 4);
    assert!(summary.sources[1].error.is_some());

    // Restart peer on the same socket; event 5 is fetched once and error clears.
    let peer_app = build_role_app(peer_config).expect("rebuild specs app");
    let peer_bound = bind_listener(&ListenerSpec::Unix(peer_socket.clone()))
        .await
        .expect("rebind peer socket");
    let (peer_shutdown_tx, peer_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let peer_server = tokio::spawn(async move {
        peer_bound
            .serve(peer_app.internal, async move {
                let _ = peer_shutdown_rx.await;
            })
            .await
    });
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 1);
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.sources[1].fetched, 1);
    assert_eq!(summary.sources[1].cursor, 5);
    assert_eq!(summary.sources[1].error, None);
    assert_eq!(app.state.hub().unwrap().last_error("specs").unwrap(), None);
    let (_, _, body) = send(public, get("/api/v1/events?source=specs")).await;
    let feed = json_body(&body);
    assert_eq!(feed["count"], 5);
    let source_ids: Vec<i64> = feed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["source_event_id"].as_i64().unwrap())
        .collect();
    assert_eq!(source_ids, vec![5, 4, 3, 2, 1]);

    // Clean shutdown of the peer server and socket cleanup.
    peer_shutdown_tx.send(()).expect("shutdown peer");
    peer_server
        .await
        .expect("join peer server")
        .expect("peer serve");
    assert!(!peer_socket.exists());
}

#[tokio::test]
async fn pull_loops_batches_past_the_batch_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, &[]);
    let db_path = app.state.config().state_dir.join("operations.db");
    let log = EventLog::open(&db_path).expect("open hub event log");
    let total = PULL_BATCH_LIMIT * 2 + 50;
    for index in 0..total {
        log.append(&NewEvent::new(
            "bulk.event",
            "hub",
            Severity::Info,
            json!({ "index": index }),
        ))
        .expect("append bulk event");
    }

    let summary = pull(&app).await;
    assert_eq!(summary.pulled, total);
    assert!(summary.errors.is_empty());
    assert_eq!(summary.sources.len(), 1);
    let local = &summary.sources[0];
    assert_eq!(local.fetched, total);
    assert_eq!(local.inserted, total);
    assert_eq!(local.cursor, total as i64);
    assert_eq!(local.batches, 3, "250 events = 100 + 100 + 50 batches");

    let public = app.public.as_ref().expect("public router");
    let (_, _, body) = send(public, get("/api/v1/events?limit=200")).await;
    let feed = json_body(&body);
    assert_eq!(feed["count"], 200);
    assert_eq!(feed["events"][0]["id"], total as i64);
    assert_eq!(feed["next_after"], total as i64);

    let after = PULL_BATCH_LIMIT * 2;
    let (_, _, body) = send(
        public,
        get(&format!("/api/v1/events?after={after}&limit=200")),
    )
    .await;
    let rest = json_body(&body);
    assert_eq!(rest["count"], 50);
    assert_eq!(rest["events"][0]["id"], after as i64 + 1);
    assert_eq!(rest["events"][49]["id"], total as i64);

    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 0);
}

async fn read_sse_frames(
    stream: &mut tokio::net::UnixStream,
    raw: &mut Vec<u8>,
    min_events: usize,
) -> Vec<Value> {
    let mut buffer = [0_u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let text = String::from_utf8_lossy(raw);
        let parsed: Vec<Value> = text
            .lines()
            .filter_map(|line| line.trim_end_matches('\r').strip_prefix("data: "))
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .collect();
        if parsed.len() >= min_events {
            return parsed;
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

async fn raw_sse_request(socket: &Path, path: &str, accept: &str) -> tokio::net::UnixStream {
    use tokio::io::AsyncWriteExt;
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("connect SSE listener");
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: {accept}\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write SSE request");
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_sse_stream_and_accept_negotiation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, &[]);
    let db_path = app.state.config().state_dir.join("operations.db");
    let log = EventLog::open(&db_path).expect("hub event log");
    for index in 1..=2 {
        log.append(&NewEvent::new(
            format!("stream.event.{index}"),
            "hub",
            Severity::Info,
            json!({"index": index}),
        ))
        .expect("append stream event");
    }
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 2);

    let public_path = root.join("run/public.sock");
    let public_router = app.public.clone().expect("public router");
    let bound = bind_listener(&ListenerSpec::Unix(public_path.clone()))
        .await
        .expect("bind public socket");
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        bound
            .serve(public_router, async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // Separate stream endpoint: default after=0 sends backlog, then live polls.
    let mut stream = raw_sse_request(
        &public_path,
        "/api/v1/events/stream?after=0",
        "text/event-stream",
    )
    .await;
    let mut raw = Vec::new();
    let frames = read_sse_frames(&mut stream, &mut raw, 2).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["kind"], "stream.event.1");
    assert_eq!(frames[1]["kind"], "stream.event.2");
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
    assert!(String::from_utf8_lossy(&raw).contains("event: change"));

    // Append + pull a new event while connected; polling emits it.
    log.append(&NewEvent::new(
        "stream.event.3",
        "hub",
        Severity::Warning,
        json!({"index": 3}),
    ))
    .expect("append third stream event");
    let summary = pull(&app).await;
    assert_eq!(summary.pulled, 1);
    let frames = read_sse_frames(&mut stream, &mut raw, 3).await;
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[2]["kind"], "stream.event.3");
    assert_eq!(frames[2]["severity"], "warning");
    drop(stream);

    // Accept negotiation on /api/v1/events delegates to the SSE stream.
    let mut negotiated =
        raw_sse_request(&public_path, "/api/v1/events?after=0", "text/event-stream").await;
    let mut raw_negotiated = Vec::new();
    let frames = read_sse_frames(&mut negotiated, &mut raw_negotiated, 1).await;
    assert!(!frames.is_empty());
    let header_text = String::from_utf8_lossy(&raw_negotiated[..raw_negotiated.len().min(1024)])
        .to_ascii_lowercase();
    assert!(
        header_text.contains("content-type: text/event-stream"),
        "{header_text}"
    );
    drop(negotiated);

    // Shut down (or abort) the server and ensure the socket is cleaned up even
    // with SSE connections that were just dropped.
    let _ = shutdown_tx.send(());
    match tokio::time::timeout(Duration::from_secs(2), &mut server).await {
        Ok(joined) => joined.expect("join server").expect("serve"),
        Err(_) => {
            server.abort();
            let _ = server.await;
        }
    }
    assert!(!public_path.exists(), "public socket cleaned up");
}

#[tokio::test]
async fn activity_and_overview_render_operations_and_escaped_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, &[]);
    let public = app.public.as_ref().expect("public router");

    let (status, headers, body) = send(public, get("/activity")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("<h1>Activity</h1>"));
    assert!(html.contains("No operations yet"));
    assert!(html.contains("No events yet"));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("/static/app.css"));
    assert!(html.contains("/static/app.js"));
    assert!(!html.contains("<script>"), "no inline scripts");
    assert!(!html.contains("style="), "no inline styles");
    assert_eq!(
        headers
            .get("content-security-policy")
            .expect("CSP header")
            .to_str()
            .unwrap(),
        "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
    );
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");

    let operation = submit_dummy(&app, "dummy", false).await;
    let operation_id = operation["id"].as_i64().expect("op id");
    wait_operation(&app, operation_id, "succeeded");

    // /activity pulls local events best-effort and renders operations + events.
    let (status, _, body) = send(public, get("/activity")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("dummy"));
    assert!(html.contains("succeeded"));
    assert!(html.contains("operation.queued"));
    assert!(html.contains("operation.started"));
    assert!(html.contains("operation.succeeded"));
    assert!(html.contains("scope=\"col\""));
    assert!(html.contains("<caption>Recent Hub operations, newest first</caption>"));
    assert!(html.contains("<caption>Aggregated events across roles, newest first</caption>"));
    assert!(!html.contains("No operations yet"));
    assert!(!html.contains("No events yet"));

    // Overview shows recent operations and recent changes without pulling.
    let (status, _, body) = send(public, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    let home = String::from_utf8(body).expect("home html");
    assert!(home.contains("Recent operations"));
    assert!(home.contains("Recent changes"));
    assert!(home.contains("dummy"));
    assert!(home.contains("operation.succeeded"));
    assert!(home.contains("scope=\"col\""));

    // Events with HTML metacharacters are escaped by Askama.
    let log =
        EventLog::open(app.state.config().state_dir.join("operations.db")).expect("hub event log");
    log.append(
        &NewEvent::new(
            "test.escape",
            "hub",
            Severity::Warning,
            json!({"bad": "<img src=x onerror=alert(1)>"}),
        )
        .with_key("<script>alert(1)</script>"),
    )
    .expect("append escaping event");
    let (_, _, body) = send(public, get("/activity")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("test.escape"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(!html.contains("<img src=x"));
}

#[tokio::test]
async fn internal_routes_separation_and_events_on_non_hub_role() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let hub = build_hub(root, &[]);
    let public = hub.public.as_ref().expect("hub public router");

    for request in [
        get("/internal/v1/events"),
        get("/internal/v1/operations"),
        post_json("/internal/v1/operations/dummy", None),
        post_json("/internal/v1/events/pull", None),
    ] {
        let path = request.uri().path().to_owned();
        let (status, _, _) = send(public, request).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "public {path} must not exist"
        );
    }

    // Hub internal events endpoint serves Hub's own log, not the aggregate.
    let (status, _, body) = send(&hub.internal, get("/internal/v1/events?after=0&limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let response = json_body(&body);
    assert_eq!(response["count"], 0);
    assert_eq!(response["events"], json!([]));

    let (status, _, body) = send(
        &hub.internal,
        post_json("/internal/v1/operations/dummy", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let operation_id = json_body(&body)["id"].as_i64().unwrap();
    wait_operation(&hub, operation_id, "succeeded");
    // Do not pull: Hub's own internal events already see the operation events.
    let (_, _, body) = send(&hub.internal, get("/internal/v1/events?after=0&limit=10")).await;
    let response = json_body(&body);
    assert_eq!(response["count"], 3);
    let events = response["events"].as_array().unwrap();
    for event in events {
        for field in [
            "id",
            "kind",
            "source",
            "severity",
            "key",
            "payload",
            "operation_id",
            "created_at",
        ] {
            assert!(event.get(field).is_some(), "missing {field}");
        }
    }
    assert_eq!(events[0]["kind"], "operation.queued");
    assert_eq!(events[2]["kind"], "operation.succeeded");

    // Non-Hub role: internal events works and Hub-only internal routes are 404.
    let non_hub_dir = root.join("non-hub");
    fs::create_dir_all(&non_hub_dir).expect("non hub dir");
    let socket = non_hub_dir.join("internal.sock");
    let config = peer_role_config(&non_hub_dir, Role::Stats, &socket);
    let log = EventLog::open(config.state_dir.join("operations.db")).expect("stats log");
    for index in 1..=3 {
        log.append(&NewEvent::new(
            format!("stats.event.{index}"),
            "stats",
            Severity::Info,
            json!({"index": index}),
        ))
        .expect("append stats event");
    }
    let app = build_role_app(config).expect("build stats app");
    let (status, _, body) = send(&app.internal, get("/internal/v1/events")).await;
    assert_eq!(status, StatusCode::OK);
    let response = json_body(&body);
    assert_eq!(response["count"], 3);
    assert_eq!(response["events"][0]["kind"], "stats.event.1");
    assert_eq!(response["events"][0]["source"], "stats");

    let (_, _, body) = send(&app.internal, get("/internal/v1/events?after=1&limit=1")).await;
    let response = json_body(&body);
    assert_eq!(response["count"], 1);
    assert_eq!(response["events"][0]["id"], 2);

    let (status, _, _) = send(&app.internal, get("/internal/v1/events?limit=100000")).await;
    assert_eq!(status, StatusCode::OK);

    for request in [
        get("/internal/v1/operations"),
        post_json("/internal/v1/operations/dummy", None),
        post_json("/internal/v1/events/pull", None),
    ] {
        let path = request.uri().path().to_owned();
        let (status, _, _) = send(&app.internal, request).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "non-hub {path} must not exist"
        );
    }
}

#[tokio::test]
async fn hub_runtime_query_api_and_validation_helpers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let mut runtime =
        glue_web::hub::HubRuntime::open(root.join("state"), BTreeMap::new()).expect("open runtime");
    assert_eq!(runtime.state_dir(), root.join("state"));
    assert_eq!(runtime.db_path(), root.join("state/operations.db"));
    assert!(runtime.peers().is_empty());
    runtime.set_pull_timeout(Duration::from_millis(100));

    assert!(glue_web::hub::validate_dummy_resource("dummy").is_ok());
    assert!(glue_web::hub::validate_dummy_resource("archive/refresh").is_err());
    assert!(glue_web::hub::validate_dummy_resource("").is_err());
    assert!(glue_web::hub::validate_dummy_resource(&"a".repeat(65)).is_err());

    let outcome = runtime
        .submit_dummy(&DummyOperationRequest::default())
        .expect("submit dummy");
    let glue_core::task::SubmitOutcome::Accepted(operation) = outcome else {
        panic!("expected accepted");
    };
    let finished = runtime
        .runner()
        .wait(operation.id, Duration::from_secs(10))
        .expect("wait")
        .expect("terminal");
    assert_eq!(finished.result.as_deref(), Some(r#"{"ok":true}"#));

    let summary = runtime.pull_all();
    assert_eq!(summary.pulled, 3);
    let events = runtime
        .query_events(&EventQuery {
            kind: Some("operation.succeeded".to_owned()),
            limit: 10,
            ..EventQuery::default()
        })
        .expect("query events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source, "hub");
    assert_eq!(events[0].severity, Severity::Info);
    assert_eq!(events[0].operation_id, Some(operation.id));
    let operations = runtime.list_operations(10).expect("list ops");
    assert_eq!(operations.len(), 1);
}

#[tokio::test]
async fn hub_runtime_reconciles_orphaned_operation_on_startup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let state = root.join("state");
    let db_path = state.join("operations.db");
    let store = glue_core::ops::OperationStore::open(&db_path).expect("ops store");
    let orphan = store
        .create("orphan.kind", Some("orphan-resource"), None, None)
        .expect("create orphan operation");
    drop(store);

    let runtime = glue_web::hub::HubRuntime::open(&state, BTreeMap::new()).expect("hub runtime");
    let summary = runtime.pull_all();
    assert_eq!(summary.pulled, 1);
    let events = runtime
        .list_events(&EventQuery {
            kind: Some("operation.interrupted".to_owned()),
            limit: 10,
            ..EventQuery::default()
        })
        .expect("query events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].severity, Severity::Warning);
    assert_eq!(events[0].operation_id, Some(orphan.id));
    assert_eq!(events[0].source, "hub");
    let reconciled = runtime
        .operations()
        .get(orphan.id)
        .expect("get operation")
        .expect("operation present");
    assert_eq!(reconciled.status.as_str(), "interrupted");
}
