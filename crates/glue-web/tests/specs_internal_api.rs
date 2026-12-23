//! Offline integration tests for the Specs internal title-catalog API.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_3gpp::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RemoteTransport,
    TransportError,
};
use glue_core::config::{Config, Role};
use glue_core::lock::ResourceLock;
use glue_specs::{
    EnvMap, FetchState, SpecsRuntime, SpecsSettings, ENV_NO_WATCHER, SPECS_CATALOG_RESOURCE,
    SPECS_DOWNLOAD_RESOURCE,
};
use glue_web::{build_role_app, build_role_app_with_specs, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-specs-internal-test-operator-token";

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    runtime: Arc<SpecsRuntime>,
    state_dir: PathBuf,
    archive_dir: PathBuf,
    catalog_path: PathBuf,
}

fn write_archive(archive_dir: &Path) {
    fs::create_dir_all(archive_dir).expect("create archive dir");
    fs::write(archive_dir.join("33128-g30.pdf"), b"%PDF-1.4 33128\n")
        .expect("write archive fixture");
    fs::write(archive_dir.join("33511-k00.pdf"), b"%PDF-1.4 33511\n")
        .expect("write archive fixture");
}

fn write_catalog(catalog_path: &Path, include_511: bool) {
    let mut specs = json!({
        "33.128": {
            "type": "TS",
            "number": "33.128",
            "title": "Security of the 5G core network"
        }
    });
    if include_511 {
        specs["33.511"] = json!({
            "type": "TS",
            "number": "33.511",
            "title": "Security assurance specification for the NG-RAN"
        });
    }
    let catalog = json!({
        "generated_at": "2026-01-01T00:00:00+00:00",
        "source": "test",
        "series": ["33"],
        "specs": specs
    });
    fs::write(
        catalog_path,
        serde_json::to_vec(&catalog).expect("serialize catalog"),
    )
    .expect("write catalog fixture");
}

#[derive(Default)]
struct FakeTransport {
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("list:{remote_dir}"));
        Ok(Vec::new())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("metadata:{remote_path}"));
        Ok(RemoteMetadata {
            size: None,
            modified: None,
        })
    }

    fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("download:{remote_path}"));
        let bytes = b"%PDF-1.4 fetched fake\n";
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).expect("create download dir");
        }
        fs::write(dest, bytes).expect("write fake download");
        Ok(DownloadOutcome {
            path: dest.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: bytes.len() as u64,
            sha256: glue_3gpp::sha256_hex_bytes(bytes),
        })
    }
}

fn fixture(include_511: bool) -> Fixture {
    fixture_with_transport(include_511, None)
}

fn fixture_with_transport(
    include_511: bool,
    transport: Option<Arc<dyn RemoteTransport>>,
) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let state_dir = root.join("state");
    let archive_dir = root.join("archive");
    let catalog_path = root.join("catalog.json");
    write_archive(&archive_dir);
    write_catalog(&catalog_path, include_511);
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    let toml = format!(
        r#"role = "specs"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[specs]
archive_dir = "{}"
catalog_path = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        archive_dir.display(),
        catalog_path.display(),
        secret_path.display()
    );
    let config = Config::from_toml_str(&toml).expect("valid specs config");
    let settings =
        SpecsSettings::from_config_and_env(&config, &EnvMap::new().with(ENV_NO_WATCHER, "1"))
            .expect("resolve specs settings");
    let runtime = SpecsRuntime::from_settings(settings, transport, None).expect("specs runtime");
    let app = build_role_app_with_specs(config, Some(runtime)).expect("build specs app");
    let runtime = app
        .state
        .specs_runtime()
        .expect("specs runtime wired")
        .clone();
    Fixture {
        _dir: dir,
        app,
        runtime,
        state_dir,
        archive_dir,
        catalog_path,
    }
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

fn post_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST request")
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON body")
}

fn assert_summary_shape(summary: &Value) {
    for key in [
        "fetched_series",
        "failed_series",
        "warnings",
        "missing_requested",
        "check_missing",
        "wrote_catalog",
        "exit_code",
        "error",
        "catalog_count",
        "catalog_generated_at",
    ] {
        assert!(summary.get(key).is_some(), "missing `{key}`: {summary}");
    }
}

fn other_role_config(root: &Path, role: Role) -> Config {
    fs::create_dir_all(root).expect("role root");
    let state_dir = root.join("state");
    let mut toml = format!(
        "role = \"{}\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        role.as_str(),
        state_dir.display(),
        root.join("run/internal.sock").display()
    );
    if role.requires_public_listener() {
        toml.push_str(&format!(
            "public_listener = \"{}\"\n",
            root.join("run/public.sock").display()
        ));
    }
    if role.requires_operator_auth() {
        let secret = root.join("operator.token");
        fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
        toml.push_str(&format!(
            "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            secret.display()
        ));
    }
    Config::from_toml_str(&toml).expect("valid role config")
}

#[tokio::test]
async fn check_route_reports_missing_and_success_without_rewriting_catalog() {
    let missing = fixture(false);
    let before = fs::read_to_string(&missing.catalog_path).expect("read catalog before");
    let scan_count_before = missing.runtime.status().scan_count;
    let (status, headers, body) = send(
        &missing.app.internal,
        post_json("/internal/v1/specs/catalog/check", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json")));
    let summary = json_body(&body);
    assert_summary_shape(&summary);
    assert_eq!(summary["exit_code"], 1);
    assert_eq!(summary["check_missing"], json!(["33.511"]));
    assert_eq!(summary["wrote_catalog"], false);
    assert_eq!(summary["catalog_count"], 1);
    assert_eq!(summary["catalog_generated_at"], "2026-01-01T00:00:00+00:00");
    assert!(summary["error"].is_null());
    assert_eq!(summary["fetched_series"], json!([]));
    assert_eq!(summary["failed_series"], json!([]));
    assert_eq!(summary["warnings"], json!([]));
    assert_eq!(summary["missing_requested"], json!([]));
    assert_eq!(
        fs::read_to_string(&missing.catalog_path).expect("read catalog after"),
        before
    );
    assert_eq!(missing.runtime.status().scan_count, scan_count_before);

    // Empty body and an explicit absolute static_dir are accepted.
    for request_body in [
        "".to_owned(),
        json!({"static_dir": missing.archive_dir.display().to_string()}).to_string(),
    ] {
        let (status, _, body) = send(
            &missing.app.internal,
            post_json("/internal/v1/specs/catalog/check", &request_body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body {request_body:?}");
        let summary = json_body(&body);
        assert_eq!(summary["exit_code"], 1);
        assert_eq!(summary["check_missing"], json!(["33.511"]));
    }

    let complete = fixture(true);
    let before = fs::read_to_string(&complete.catalog_path).expect("read catalog before");
    // `check: false` is ignored on the check route; check is always forced.
    let (status, _, body) = send(
        &complete.app.internal,
        post_json("/internal/v1/specs/catalog/check", r#"{"check":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary = json_body(&body);
    assert_summary_shape(&summary);
    assert_eq!(summary["exit_code"], 0);
    assert_eq!(summary["check_missing"], json!([]));
    assert_eq!(summary["wrote_catalog"], false);
    assert_eq!(summary["catalog_count"], 2);
    assert_eq!(
        fs::read_to_string(&complete.catalog_path).expect("read catalog after"),
        before
    );

    // The update route also supports check-only requests without network.
    let (status, _, body) = send(
        &complete.app.internal,
        post_json("/internal/v1/specs/catalog/update", r#"{"check":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary = json_body(&body);
    assert_summary_shape(&summary);
    assert_eq!(summary["exit_code"], 0);
    assert_eq!(summary["check_missing"], json!([]));
    assert_eq!(summary["wrote_catalog"], false);
    assert_eq!(
        fs::read_to_string(&complete.catalog_path).expect("read catalog after"),
        before
    );
}

#[tokio::test]
async fn check_route_validates_json_fields_static_dir_and_body_bounds() {
    let fx = fixture(false);
    let before = fs::read_to_string(&fx.catalog_path).expect("read catalog before");
    let missing_dir = fx.archive_dir.parent().expect("root").join("no-such-dir");

    let cases: Vec<(String, StatusCode, &str)> = vec![
        ("{".to_owned(), StatusCode::BAD_REQUEST, "invalid_request"),
        (
            r#"{"unknown":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"series":123}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"series":"3x"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_selection",
        ),
        (
            r#"{"documents":"33.bad!"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_selection",
        ),
        (
            r#"{"static_dir":"archive"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"static_dir":"/tmp/../etc"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            json!({"static_dir": missing_dir.display().to_string()}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_selection",
        ),
        (
            format!("{{}}{}", " ".repeat(70_000)),
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ),
    ];
    for (body, expected_status, expected_error) in cases {
        let (status, _, response_body) = send(
            &fx.app.internal,
            post_json("/internal/v1/specs/catalog/check", &body),
        )
        .await;
        assert_eq!(status, expected_status, "body {body:?}");
        let value = json_body(&response_body);
        assert_eq!(value["error"], expected_error, "body {body:?}");
        assert!(value["message"].is_string(), "body {body:?}: {value}");
    }

    // Update route selection errors are rejected before any network/lock work.
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/specs/catalog/update", r#"{"series":"3x"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_selection");

    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog after"),
        before
    );
}

#[tokio::test]
async fn update_route_busy_returns_409_without_mutation() {
    let fx = fixture(false);
    let before = fs::read_to_string(&fx.catalog_path).expect("read catalog before");
    let scan_count_before = fx.runtime.status().scan_count;
    let held = ResourceLock::acquire(fx.state_dir.join("locks"), SPECS_CATALOG_RESOURCE)
        .expect("acquire catalog lock");
    let (status, _, body) = send(
        &fx.app.internal,
        post_json(
            "/internal/v1/specs/catalog/update",
            r#"{"series":"33","check":true}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let value = json_body(&body);
    assert_eq!(value["error"], "busy");
    assert!(value["message"]
        .as_str()
        .is_some_and(|message| message.contains("already running")));
    assert_eq!(
        fs::read_to_string(&fx.catalog_path).expect("read catalog during busy"),
        before
    );
    assert_eq!(fx.runtime.status().scan_count, scan_count_before);
    drop(held);
}

#[tokio::test]
async fn internal_routes_are_not_mounted_on_public_or_other_roles() {
    let fx = fixture(true);
    let public = fx.app.public.clone().expect("Specs public router");
    for path in [
        "/internal/v1/specs/catalog/update",
        "/internal/v1/specs/catalog/check",
        "/internal/v1/specs/fetch",
        "/internal/v1/specs/sync",
        "/internal/v1/specs/fetch/status",
        "/internal/v1/specs/history",
        "/internal/v1/specs/operations",
        "/internal/v1/specs/operations/1",
    ] {
        let (status, _, _) = send(&public, post_json(path, "{}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak {path}");
        let (status, _, _) = send(&public, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public GET leak {path}");
    }
    let (status, _, _) = send(&fx.app.internal, get("/internal/v1/specs/catalog/check")).await;
    assert!(
        status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_FOUND,
        "GET check returned {status}"
    );

    for role in [Role::Hub, Role::Scas, Role::Sa3] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = other_role_config(dir.path(), role);
        let app = build_role_app(config).expect("build other role app");
        for path in [
            "/internal/v1/specs/catalog/update",
            "/internal/v1/specs/catalog/check",
            "/internal/v1/specs/fetch",
            "/internal/v1/specs/sync",
            "/internal/v1/specs/fetch/status",
            "/internal/v1/specs/history",
            "/internal/v1/specs/operations",
            "/internal/v1/specs/operations/1",
        ] {
            let (status, _, _) = send(&app.internal, post_json(path, "{}")).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "non-specs internal route leaked for {role}: {path}"
            );
            let (status, _, _) = send(&app.internal, get(path)).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "non-specs internal GET route leaked for {role}: {path}"
            );
        }
        drop(app);
    }
}

async fn wait_operation_done(runtime: &SpecsRuntime, id: i64) -> Value {
    let operation = runtime
        .operations()
        .wait(id, Duration::from_secs(5))
        .expect("wait operation")
        .expect("operation completes");
    serde_json::to_value(operation).expect("serialize operation")
}

async fn wait_fetch_status(router: &Router, expected: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, _, body) = send(router, get("/internal/v1/specs/fetch/status")).await;
        assert_eq!(status, StatusCode::OK);
        let value = json_body(&body);
        if value["status"] == expected {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fetch status {expected}: {value}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn fetch_sync_routes_dry_run_status_history_and_operations() {
    let transport = FakeTransport::new();
    let fx = fixture_with_transport(
        true,
        Some(Arc::clone(&transport) as Arc<dyn RemoteTransport>),
    );
    let router = &fx.app.internal;

    // Status endpoint matches the public legacy fetch-status shape.
    let (status, _, body) = send(router, get("/internal/v1/specs/fetch/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body),
        json!({
            "status": "idle",
            "documents": [],
            "started": null,
            "finished": null,
            "output": "",
            "error": null
        })
    );
    let public = fx.app.public.clone().expect("public router");
    let (status, _, public_body) = send(&public, get("/api/fetch/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&public_body), json_body(&body));

    // Fetch dry-run with flag overrides and array documents.
    let (status, _, body) = send(
        router,
        post_json(
            "/internal/v1/specs/fetch",
            r#"{"documents":["33.511","33.128"],"purge":false,"prefer_pdf":true,"force":true,"dry_run":true}"#,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let accepted = json_body(&body);
    let fetch_id = accepted["operation"]["id"].as_i64().expect("operation id");
    assert_eq!(accepted["operation"]["kind"], "specs.fetch");
    assert_eq!(accepted["operation"]["resource"], "specs.download");
    for key in [
        "status",
        "documents",
        "started",
        "finished",
        "output",
        "error",
    ] {
        assert!(
            accepted["status"].get(key).is_some(),
            "status missing {key}: {accepted}"
        );
    }
    let params: Value = serde_json::from_str(
        accepted["operation"]["params_json"]
            .as_str()
            .expect("params"),
    )
    .expect("params JSON");
    assert_eq!(params["documents"], json!(["33.128", "33.511"]));
    assert_eq!(params["purge"], false);
    assert_eq!(params["prefer_pdf"], true);
    assert_eq!(params["force"], true);
    assert_eq!(params["dry_run"], true);
    assert!(transport.calls().is_empty());

    let finished = wait_fetch_status(router, "ok").await;
    assert_eq!(finished["documents"], json!(["33.128", "33.511"]));
    assert_eq!(finished["error"], Value::Null);
    assert!(finished["output"]
        .as_str()
        .is_some_and(|output| output.contains("Dry run")));
    let operation = wait_operation_done(&fx.runtime, fetch_id).await;
    assert_eq!(operation["status"], "succeeded");

    // Sync dry-run explicit string documents.
    let (status, _, body) = send(
        router,
        post_json(
            "/internal/v1/specs/sync",
            r#"{"documents":"33.511, 33.128","dry_run":true,"purge":false}"#,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let accepted = json_body(&body);
    let sync_id = accepted["operation"]["id"].as_i64().expect("operation id");
    assert_eq!(accepted["operation"]["kind"], "specs.sync");
    assert_eq!(accepted["operation"]["resource"], "specs.download");
    assert!(accepted["status"].is_object());
    let operation = wait_operation_done(&fx.runtime, sync_id).await;
    assert_eq!(operation["status"], "succeeded");
    assert!(transport.calls().is_empty());

    // Sync with omitted documents auto-discovers the fixture archive.
    let (status, _, body) = send(
        router,
        post_json("/internal/v1/specs/sync", r#"{"dry_run":true}"#),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let accepted = json_body(&body);
    let auto_id = accepted["operation"]["id"].as_i64().expect("operation id");
    let params: Value = serde_json::from_str(
        accepted["operation"]["params_json"]
            .as_str()
            .expect("params"),
    )
    .expect("params JSON");
    assert_eq!(params["documents"], json!(["33.128", "33.511"]));
    assert_eq!(params["dry_run"], true);
    let operation = wait_operation_done(&fx.runtime, auto_id).await;
    assert_eq!(operation["status"], "succeeded");

    // History contains the three runs newest first, with validated limit.
    let (status, _, body) = send(router, get("/internal/v1/specs/history")).await;
    assert_eq!(status, StatusCode::OK);
    let history = json_body(&body);
    assert_eq!(history["count"], 3);
    let entries = history["history"].as_array().expect("history array");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["kind"], "sync");
    assert_eq!(entries[0]["operation_id"], auto_id);
    assert_eq!(entries[0]["documents"], json!(["33.128", "33.511"]));
    assert_eq!(entries[0]["status"], "ok");
    assert_eq!(entries[1]["kind"], "sync");
    assert_eq!(entries[1]["operation_id"], sync_id);
    assert_eq!(entries[2]["kind"], "fetch");
    assert_eq!(entries[2]["operation_id"], fetch_id);

    let (status, _, body) = send(router, get("/internal/v1/specs/history?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let history = json_body(&body);
    assert_eq!(history["count"], 1);
    assert_eq!(history["history"].as_array().expect("array").len(), 1);
    assert_eq!(history["history"][0]["operation_id"], auto_id);

    // Limit=0 clamps to 1; oversized clamps to 200 without error.
    let (status, _, body) = send(router, get("/internal/v1/specs/history?limit=0")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);
    let (status, _, body) = send(router, get("/internal/v1/specs/history?limit=999")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 3);

    // Operations listing and lookup by id.
    let (status, _, body) = send(router, get("/internal/v1/specs/operations?limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    let listing = json_body(&body);
    assert_eq!(listing["count"], 2);
    assert_eq!(listing["operations"].as_array().expect("ops").len(), 2);
    assert_eq!(listing["operations"][0]["kind"], "specs.sync");

    let (status, _, body) = send(
        router,
        get(&format!("/internal/v1/specs/operations/{fetch_id}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let operation = json_body(&body);
    assert_eq!(operation["id"], fetch_id);
    assert_eq!(operation["kind"], "specs.fetch");
    assert_eq!(operation["status"], "succeeded");

    let (status, _, body) = send(router, get("/internal/v1/specs/operations/999999")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(&body)["error"], "operation_not_found");
    let (status, _, body) = send(router, get("/internal/v1/specs/operations/abc")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_operation_id");

    // Public status endpoint remains unchanged after the internal runs.
    let (status, _, body) = send(&public, get("/api/fetch/status")).await;
    assert_eq!(status, StatusCode::OK);
    let public_status = json_body(&body);
    assert_eq!(public_status["status"], "ok");
    assert_eq!(public_status["documents"], json!(["33.128", "33.511"]));
    assert_eq!(
        fx.runtime.operations().fetch_status().status,
        FetchState::Ok
    );
}

#[tokio::test]
async fn fetch_sync_routes_validate_json_documents_bounds_and_errors() {
    let fx = fixture_with_transport(
        false,
        Some(FakeTransport::new() as Arc<dyn RemoteTransport>),
    );
    let router = &fx.app.internal;

    let fetch_cases: Vec<(String, StatusCode, &str)> = vec![
        ("{".to_owned(), StatusCode::BAD_REQUEST, "invalid_request"),
        (
            r#"{"documents":"33.128","unknown":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":123}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":["33.128",7]}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":"33.128","dry_run":"yes"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        ("{}".to_owned(), StatusCode::BAD_REQUEST, "invalid_request"),
        (
            r#"{"documents":""}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":[]}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":"bad; rm"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            format!("{{}}{}", " ".repeat(70_000)),
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ),
    ];
    for (body, expected_status, expected_error) in fetch_cases {
        let (status, _, response_body) =
            send(router, post_json("/internal/v1/specs/fetch", &body)).await;
        assert_eq!(status, expected_status, "body {body:?}");
        let value = json_body(&response_body);
        assert_eq!(value["error"], expected_error, "body {body:?}");
        assert!(value["message"].is_string(), "body {body:?}: {value}");
        if body == "{}" {
            assert_eq!(value["message"], "documents are required");
        }
    }

    let sync_cases: Vec<(String, StatusCode, &str)> = vec![
        ("{".to_owned(), StatusCode::BAD_REQUEST, "invalid_request"),
        (
            r#"{"dry_run":true,"unknown":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"dry_run":"yes"}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":[],"dry_run":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            r#"{"documents":"bad; rm","dry_run":true}"#.to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            format!("{{}}{}", " ".repeat(70_000)),
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ),
    ];
    for (body, expected_status, expected_error) in sync_cases {
        let (status, _, response_body) =
            send(router, post_json("/internal/v1/specs/sync", &body)).await;
        assert_eq!(status, expected_status, "body {body:?}");
        let value = json_body(&response_body);
        assert_eq!(value["error"], expected_error, "body {body:?}");
        assert!(value["message"].is_string(), "body {body:?}: {value}");
    }

    // Missing archive directory from auto-discovery is an invalid request.
    fs::remove_dir_all(&fx.archive_dir).expect("remove archive");
    let (status, _, response_body) = send(
        router,
        post_json("/internal/v1/specs/sync", r#"{"dry_run":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value = json_body(&response_body);
    assert_eq!(value["error"], "invalid_request");
    assert!(value["message"]
        .as_str()
        .is_some_and(|message| message.contains("archive directory not found")));

    // None of the rejected requests created operation or history rows.
    let (_, _, body) = send(router, get("/internal/v1/specs/operations")).await;
    assert_eq!(json_body(&body)["count"], 0);
    let (_, _, body) = send(router, get("/internal/v1/specs/history")).await;
    assert_eq!(json_body(&body)["count"], 0);
}

#[tokio::test]
async fn fetch_sync_routes_no_downloader_and_busy_lock() {
    // No downloader configured: 503 typed error for both mutations, reads work.
    let fx = fixture(false);
    let router = &fx.app.internal;
    for (path, body) in [
        ("/internal/v1/specs/fetch", r#"{"documents":"33.128"}"#),
        ("/internal/v1/specs/sync", r#"{"dry_run":true}"#),
    ] {
        let (status, _, response_body) = send(router, post_json(path, body)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        let value = json_body(&response_body);
        assert_eq!(value["error"], "no_downloader");
        assert!(value["message"]
            .as_str()
            .is_some_and(|message| message.contains("no downloader configured")));
    }
    let (status, _, body) = send(router, get("/internal/v1/specs/fetch/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["status"], "idle");
    let (status, _, body) = send(router, get("/internal/v1/specs/history")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 0);

    // Held download resource lock: both mutations return 409 busy.
    let fx = fixture_with_transport(
        false,
        Some(FakeTransport::new() as Arc<dyn RemoteTransport>),
    );
    let router = &fx.app.internal;
    let held = ResourceLock::acquire(fx.state_dir.join("locks"), SPECS_DOWNLOAD_RESOURCE)
        .expect("acquire download lock");
    for (path, body) in [
        (
            "/internal/v1/specs/fetch",
            r#"{"documents":"33.128","dry_run":true}"#,
        ),
        ("/internal/v1/specs/sync", r#"{"dry_run":true}"#),
    ] {
        let (status, _, response_body) = send(router, post_json(path, body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        let value = json_body(&response_body);
        assert_eq!(value["error"], "busy");
        assert!(value["message"]
            .as_str()
            .is_some_and(|message| message.contains("already running")));
    }
    let (_, _, body) = send(router, get("/internal/v1/specs/operations")).await;
    assert_eq!(json_body(&body)["count"], 0);
    let (_, _, body) = send(router, get("/internal/v1/specs/history")).await;
    assert_eq!(json_body(&body)["count"], 0);
    drop(held);

    // After releasing the lock the same request is accepted and succeeds.
    let (status, _, body) = send(
        router,
        post_json("/internal/v1/specs/sync", r#"{"dry_run":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = json_body(&body)["operation"]["id"]
        .as_i64()
        .expect("operation id");
    let operation = wait_operation_done(&fx.runtime, id).await;
    assert_eq!(operation["status"], "succeeded");
}
