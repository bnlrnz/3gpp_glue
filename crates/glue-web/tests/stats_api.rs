//! Integration tests for the Stats internal API, artifact streaming, visible
//! bundles and AppState/runtime wiring (P4-18).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::{Config, Role};
use glue_stats::{ContributionChartKey, StatsPaths, StatsRuntime, RECIPE_NAMES};
use glue_web::{build_role_app, build_role_app_with_stats, RoleApp, WebError};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    state_dir: PathBuf,
    runtime: Arc<StatsRuntime>,
}

fn stats_config(root: &Path) -> Config {
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        root.join("run/internal.sock").display()
    );
    Config::from_toml_str(&toml).expect("valid stats config")
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = stats_config(root);
    let state_dir = config.state_dir.clone();
    let paths = StatsPaths::from_config(&config);
    let runtime = StatsRuntime::from_paths(paths).expect("stats runtime");
    let app = build_role_app_with_stats(config, Some(runtime)).expect("build stats app");
    let runtime = app
        .state
        .stats_runtime()
        .expect("stats runtime wired")
        .clone();
    assert!(app.public.is_none(), "Stats has no public router");
    Fixture {
        _dir: dir,
        app,
        state_dir,
        runtime,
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

fn write_legacy_dir(dir: &Path, tag: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("legacy dir");
    let mut png = b"\x89PNG\r\n\x1a\nsynthetic-".to_vec();
    png.extend_from_slice(tag.as_bytes());
    fs::write(dir.join("chart.png"), png).expect("write png");
    fs::write(
        dir.join("chart.txt"),
        format!("# chart_class: meetings\n# ---\nmeeting,value\n{tag},1\n"),
    )
    .expect("write sidecar");
    fs::write(dir.join("data.csv"), format!("col,val\n{tag},1\n")).expect("write csv");
    dir.to_path_buf()
}

fn write_raw_snapshots(raw: &Path) {
    fs::create_dir_all(raw).expect("raw dir");
    fs::write(
        raw.join("meetings.json"),
        serde_json::to_vec(&json!([{
            "Id": 1,
            "TBId": 369,
            "TB": "3GPP SA 3",
            "Type": "OR",
            "Title": "SA3#1",
            "ShortTitle": "SA3#1",
            "StartDate": "2024-01-02 00:00:00",
            "EndDate": "2024-01-03 00:00:00",
            "Location": "Munich",
            "DocCount": 1,
            "Status": "New",
            "Attendeesf2f": 1
        }]))
        .expect("meetings json"),
    )
    .expect("write meetings");
    fs::write(
        raw.join("part_1.json"),
        serde_json::to_vec(&json!([{
            "ParticipantId": 101,
            "PersonId": 501,
            "Firstname": "Alice",
            "Lastname": "Tester",
            "HiringOrganisation": {
                "ShortName": "ERICSSON",
                "Name": "Ericsson AB",
                "Country": { "Name": "SWEDEN" }
            },
            "Role": { "Name": "Delegate" },
            "PresenceType": 2,
            "PresenceStatus": 1
        }]))
        .expect("participants json"),
    )
    .expect("write participants");
}

async fn import_legacy(fx: &Fixture, source: &Path, label: &str) -> Value {
    let body = json!({
        "source_dir": source.to_string_lossy(),
        "label": label,
    })
    .to_string();
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/import", &body),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "import failed: {}",
        String::from_utf8_lossy(&body)
    );
    json_body(&body)
}

fn zip_entry_names(bytes: &[u8]) -> Vec<String> {
    let eocd = bytes
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")
        .expect("end of central directory");
    let total = usize::from(u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]));
    let cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]) as usize;
    let mut offset = cd_offset;
    let mut names = Vec::with_capacity(total);
    for _ in 0..total {
        assert_eq!(
            &bytes[offset..offset + 4],
            b"PK\x01\x02",
            "central directory header"
        );
        let name_len = usize::from(u16::from_le_bytes([bytes[offset + 28], bytes[offset + 29]]));
        let extra_len = usize::from(u16::from_le_bytes([bytes[offset + 30], bytes[offset + 31]]));
        let comment_len = usize::from(u16::from_le_bytes([bytes[offset + 32], bytes[offset + 33]]));
        let name_start = offset + 46;
        let name = String::from_utf8_lossy(&bytes[name_start..name_start + name_len]).into_owned();
        names.push(name);
        offset = name_start + name_len + extra_len + comment_len;
    }
    names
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
        fs::write(&secret, "glue-stats-api-test-token\n").expect("write operator token");
        toml.push_str(&format!(
            "\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\n",
            secret.display()
        ));
    }
    Config::from_toml_str(&toml).expect("valid role config")
}

#[test]
fn stats_wiring_injects_runtime_and_rejects_non_stats_roles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let config = stats_config(root);
    let runtime =
        StatsRuntime::from_paths(StatsPaths::from_config(&config)).expect("prebuilt stats runtime");
    let app = build_role_app_with_stats(config, Some(runtime.clone())).expect("build stats app");
    assert!(app.public.is_none(), "Stats role has no public router");
    assert_eq!(app.state.role(), Role::Stats);
    assert!(app.state.stats_runtime().is_some());

    let hub_root = root.join("hub");
    let hub_config = other_role_config(&hub_root, Role::Hub);
    let error = match build_role_app_with_stats(hub_config, Some(runtime)) {
        Ok(_) => panic!("Stats runtime must be rejected for Hub"),
        Err(error) => error,
    };
    match error {
        WebError::InvalidConfig(message) => {
            assert!(message.contains("Stats runtime"), "{message}");
            assert!(message.contains("non-stats"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // The default constructor assembles the Stats runtime from config.
    let other_dir = tempfile::tempdir().expect("tempdir");
    let default_app = build_role_app(stats_config(other_dir.path())).expect("build stats app");
    assert!(default_app.public.is_none());
    assert!(default_app.state.stats_runtime().is_some());
}

#[tokio::test]
async fn status_recipes_ingest_import_and_resolve_flow() {
    let fx = fixture();

    let (status, headers, body) = send(&fx.app.internal, get("/internal/v1/stats/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .expect("content type")
        .to_str()
        .expect("ascii")
        .starts_with("application/json"));
    let manifest = json_body(&body);
    assert_eq!(manifest["role"], "stats");
    assert_eq!(manifest["name"], "Stats");
    assert_eq!(manifest["health"]["ok"], false);
    assert!(manifest["health"]["detail"]
        .as_str()
        .expect("detail")
        .contains("missing"));
    assert_eq!(manifest["links"]["internal_api"], "/internal/v1");

    let (status, _, body) = send(&fx.app.internal, get("/internal/v1/stats/health")).await;
    assert_eq!(status, StatusCode::OK);
    let health = json_body(&body);
    assert_eq!(health["role"], "stats");
    assert_eq!(health["health"]["ok"], false);

    let (status, _, body) = send(&fx.app.internal, get("/internal/v1/stats/recipes")).await;
    assert_eq!(status, StatusCode::OK);
    let recipes = json_body(&body);
    let recipe_names: Vec<&str> = recipes["recipe_names"]
        .as_array()
        .expect("recipe_names array")
        .iter()
        .map(|value| value.as_str().expect("recipe name"))
        .collect();
    assert_eq!(recipe_names.len(), RECIPE_NAMES.len());
    for expected in ["sa3.plot", "contributions.chart", "legacy.import"] {
        assert!(recipe_names.contains(&expected), "missing {expected}");
    }
    let contribution_charts = recipes["contribution_charts"]
        .as_array()
        .expect("contribution charts");
    assert_eq!(contribution_charts.len(), ContributionChartKey::ALL.len());
    let country = contribution_charts
        .iter()
        .find(|chart| chart["key"] == "country_contributions")
        .expect("country_contributions chart");
    assert!(country["description"]
        .as_str()
        .expect("description")
        .contains("country"));
    assert_eq!(
        recipes["static_charts"]
            .as_array()
            .expect("static charts")
            .len(),
        7
    );
    assert_eq!(
        recipes["animation_charts"]
            .as_array()
            .expect("animation charts")
            .len(),
        7
    );

    // Ingest synthetic raw snapshots through the optional raw_dir override.
    // Overrides must stay inside the Stats state directory.
    for body in [
        r#"{"raw_dir":"../outside"}"#,
        r#"{"db_path":"/tmp/glue-stats-outside.sqlite"}"#,
        r#"{"raw_dir":"raw","results_per_page":0}"#,
    ] {
        let (status, _, response_body) = send(
            &fx.app.internal,
            post_json("/internal/v1/stats/ingest", body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let error = json_body(&response_body);
        assert!(
            error["error"] == "invalid_path" || error["error"] == "invalid_request",
            "{error}"
        );
    }
    write_raw_snapshots(&fx.state_dir.join("raw"));
    let (status, _, body) = send(
        &fx.app.internal,
        post_json(
            "/internal/v1/stats/ingest",
            &json!({"raw_dir": "raw", "results_per_page": 1000}).to_string(),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "ingest failed: {}",
        String::from_utf8_lossy(&body)
    );
    let ingest = json_body(&body);
    assert!(ingest["operation_id"].as_i64().expect("operation id") > 0);
    assert_eq!(ingest["meetings"], 1);
    assert_eq!(ingest["attendance"], 1);
    assert_eq!(ingest["orgs"], 1);
    assert_eq!(ingest["warnings"], json!([]));

    // Status becomes healthy once the canonical database exists.
    let (status, _, body) = send(&fx.app.internal, get("/internal/v1/stats/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["health"]["ok"], true, "{manifest}");
    assert_eq!(manifest["data"]["counts"]["meetings"], 1);
    assert_eq!(manifest["data"]["counts"]["runs"], 0);

    let (status, _, body) = send(
        &fx.app.internal,
        post_json(
            "/internal/v1/stats/resolve/export",
            r#"{"version":1,"min_attendance":1}"#,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "resolve export failed: {}",
        String::from_utf8_lossy(&body)
    );
    let export = json_body(&body);
    assert!(export["operation_id"].as_i64().expect("operation id") > 0);
    assert_eq!(export["version"], 1);
    assert_eq!(export["min_attendance"], 1);
    let review_path = PathBuf::from(export["path"].as_str().expect("export path"));
    assert!(review_path.is_file(), "review CSV written");
    assert!(review_path.starts_with(&fx.state_dir));

    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/resolve/apply", r#"{"version":1}"#),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "resolve apply failed: {}",
        String::from_utf8_lossy(&body)
    );
    let apply = json_body(&body);
    assert_eq!(apply["version"], 1);
    assert_eq!(apply["decisions"], 0);

    // Import a synthetic legacy output directory (png + txt sidecar + csv).
    let legacy = write_legacy_dir(&fx._dir.path().join("legacy"), "legacy-a");
    let imported = import_legacy(&fx, &legacy, "legacy-a").await;
    assert!(imported["operation_id"].as_i64().expect("operation id") > 0);
    assert_eq!(imported["created"], true);
    let run_id = imported["run"]["run_id"]
        .as_str()
        .expect("run id")
        .to_owned();
    assert_eq!(imported["run"]["status"], "imported");
    assert_eq!(imported["run"]["origin"], "imported");
    assert_eq!(
        imported["artifacts"].as_array().expect("artifacts").len(),
        3
    );
    assert!(imported["artifact_bytes"].as_u64().expect("bytes") > 0);

    let (status, _, body) = send(
        &fx.app.internal,
        get("/internal/v1/stats/runs?limit=10&offset=0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let runs = json_body(&body);
    assert_eq!(runs["count"], 1);
    assert_eq!(runs["total"], 1);
    assert_eq!(runs["limit"], 10);
    assert_eq!(runs["offset"], 0);
    assert!(runs["next_offset"].is_null());
    assert_eq!(runs["runs"][0]["run_id"], run_id);
    assert_eq!(runs["runs"][0]["artifact_count"], 3);
    assert_eq!(runs["runs"][0]["visible_artifact_count"], 3);

    let (status, _, body) = send(
        &fx.app.internal,
        get(&format!("/internal/v1/stats/runs/{run_id}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["run_id"], run_id);
    assert_eq!(
        manifest["artifacts"].as_array().expect("artifacts").len(),
        3
    );

    let (status, _, body) = send(
        &fx.app.internal,
        get(&format!("/internal/v1/stats/runs/{run_id}/artifacts")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let artifacts = json_body(&body);
    assert_eq!(artifacts["run_id"], run_id);
    assert_eq!(artifacts["count"], 3);
    let by_name: BTreeMap<String, &Value> = artifacts["artifacts"]
        .as_array()
        .expect("artifact list")
        .iter()
        .map(|artifact| {
            (
                artifact["name"].as_str().expect("name").to_owned(),
                artifact,
            )
        })
        .collect();
    assert_eq!(by_name["chart.png"]["kind"], "png");
    assert_eq!(by_name["chart.png"]["media_type"], "image/png");
    assert_eq!(by_name["chart.txt"]["kind"], "sidecar");
    assert_eq!(by_name["chart.txt"]["sidecar_for"], "chart.png");
    assert_eq!(by_name["data.csv"]["kind"], "csv");

    let (status, _, body) = send(&fx.app.internal, get("/internal/v1/stats/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["health"]["ok"], true, "{manifest}");
    assert_eq!(manifest["data"]["counts"]["runs"], 1);
    assert_eq!(manifest["data"]["counts"]["artifacts"], 3);
    assert_eq!(manifest["latest_run"]["run_id"], run_id);
}

#[tokio::test]
async fn artifact_streaming_content_types_and_path_safety() {
    let fx = fixture();
    let legacy = write_legacy_dir(&fx._dir.path().join("legacy"), "stream");
    let expected_png = fs::read(legacy.join("chart.png")).expect("read source png");
    let expected_txt = fs::read(legacy.join("chart.txt")).expect("read source sidecar");
    let expected_csv = fs::read(legacy.join("data.csv")).expect("read source csv");
    let imported = import_legacy(&fx, &legacy, "stream").await;
    let run_id = imported["run"]["run_id"].as_str().expect("run id");
    let base = format!("/internal/v1/stats/runs/{run_id}/artifacts");

    let (status, headers, body) = send(&fx.app.internal, get(&format!("{base}/chart.png"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("type"),
        "image/png"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_LENGTH)
            .expect("length")
            .to_str()
            .expect("ascii")
            .parse::<usize>()
            .expect("length number"),
        expected_png.len()
    );
    assert_eq!(body, expected_png);

    let (status, headers, body) = send(&fx.app.internal, get(&format!("{base}/chart.txt"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("type"),
        "text/plain; charset=utf-8"
    );
    assert_eq!(body, expected_txt);

    let (status, headers, body) = send(&fx.app.internal, get(&format!("{base}/data.csv"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("type"),
        "text/csv; charset=utf-8"
    );
    assert_eq!(body, expected_csv);

    // Visibility only affects bundles; the internal stream serves any existing
    // artifact of the run.
    fx.runtime
        .run_store()
        .set_artifact_visibility(run_id, "chart.txt", false)
        .expect("hide sidecar");
    let (status, _, body) = send(&fx.app.internal, get(&format!("{base}/chart.txt"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, expected_txt);

    let (status, _, _) = send(&fx.app.internal, get(&format!("{base}/missing.png"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Invalid/traversal ids and artifact names are rejected without exposing
    // files outside the run directory.
    for path in [
        "/internal/v1/stats/runs/bad..id".to_owned(),
        "/internal/v1/stats/runs/bad..id/artifacts".to_owned(),
        "/internal/v1/stats/runs/bad..id/artifacts/chart.png".to_owned(),
        "/internal/v1/stats/runs/bad..id/bundle.zip".to_owned(),
        format!("/internal/v1/stats/runs/{run_id}/artifacts/%2e%2e%2fmanifest.json"),
        format!("/internal/v1/stats/runs/{run_id}/artifacts/%2e%2e%2f%2e%2e%2fetc%2fpasswd"),
        "/internal/v1/stats/runs/0000000000000000000000000000000000000000000000000000000000000000"
            .to_owned(),
    ] {
        let (status, _, _) = send(&fx.app.internal, get(&path)).await;
        assert!(
            matches!(status, StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST),
            "{path} returned {status}"
        );
    }
    let (status, _, _) = send(
        &fx.app.internal,
        get("/internal/v1/stats/runs/0000000000000000000000000000000000000000000000000000000000000000/artifacts/chart.png"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn visible_bundles_are_deterministic_and_exclude_hidden_artifacts() {
    let fx = fixture();
    let source_a = write_legacy_dir(&fx._dir.path().join("legacy-a"), "bundle-a");
    let source_b = write_legacy_dir(&fx._dir.path().join("legacy-b"), "bundle-b");
    let imported_a = import_legacy(&fx, &source_a, "bundle-a").await;
    let imported_b = import_legacy(&fx, &source_b, "bundle-b").await;
    let run_a = imported_a["run"]["run_id"]
        .as_str()
        .expect("run a")
        .to_owned();
    let run_b = imported_b["run"]["run_id"]
        .as_str()
        .expect("run b")
        .to_owned();
    fx.runtime
        .run_store()
        .set_artifact_visibility(&run_a, "data.csv", false)
        .expect("hide csv");

    let single_path = format!("/internal/v1/stats/runs/{run_a}/bundle.zip");
    let (status, headers, body) = send(&fx.app.internal, get(&single_path)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("type"),
        "application/zip"
    );
    let disposition = headers
        .get(header::CONTENT_DISPOSITION)
        .expect("disposition")
        .to_str()
        .expect("ascii");
    assert!(disposition.contains("attachment"));
    assert!(disposition.contains(&format!("stats-{run_a}.zip")));
    assert_eq!(
        zip_entry_names(&body),
        vec![format!("{run_a}/chart.png"), format!("{run_a}/chart.txt"),]
    );
    let (status, _, second_body) = send(&fx.app.internal, get(&single_path)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, second_body, "single-run bundle is deterministic");

    let multi_body = json!({
        "runs": [
            {"run_id": run_a},
            {"run_id": run_b},
        ]
    })
    .to_string();
    let (status, headers, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/bundle", &multi_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("type"),
        "application/zip"
    );
    let mut entries = zip_entry_names(&body);
    entries.sort();
    let mut expected = vec![
        format!("{run_a}/chart.png"),
        format!("{run_a}/chart.txt"),
        format!("{run_b}/chart.png"),
        format!("{run_b}/chart.txt"),
        format!("{run_b}/data.csv"),
    ];
    expected.sort();
    assert_eq!(entries, expected);
    assert!(!entries
        .iter()
        .any(|name| name == &format!("{run_a}/data.csv")));
    let (status, _, second_body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/bundle", &multi_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, second_body, "multi-run bundle is deterministic");

    let selection = json!({
        "runs": [{"run_id": run_a, "artifacts": ["chart.png"]}]
    })
    .to_string();
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/bundle", &selection),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(zip_entry_names(&body), vec![format!("{run_a}/chart.png")]);

    for (body, expected_status, expected_error) in [
        (
            json!({"runs": [{"run_id": run_a, "artifacts": ["data.csv"]}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "artifact_not_visible",
        ),
        (
            json!({"runs": [{"run_id": run_a, "artifacts": ["missing.png"]}]}).to_string(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({"runs": [{"run_id": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}]})
                .to_string(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({"runs": [{"run_id": run_a}, {"run_id": run_a}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_bundle_request",
        ),
        (
            json!({"runs": []}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_bundle_request",
        ),
        (
            json!({"runs": [{"run_id": run_a, "extra": true}]}).to_string(),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ] {
        let (status, _, response_body) = send(
            &fx.app.internal,
            post_json("/internal/v1/stats/bundle", &body),
        )
        .await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(json_body(&response_body)["error"], expected_error);
    }

    let many_runs = json!({
        "runs": (0..65)
            .map(|index| json!({"run_id": format!("run{index}")}))
            .collect::<Vec<_>>()
    })
    .to_string();
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/bundle", &many_runs),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_bundle_request");

    let oversized = format!("{{\"runs\":[]}}{}", " ".repeat(1_100_000));
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/bundle", &oversized),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json_body(&body)["error"], "payload_too_large");

    // Bundle endpoints build in memory; no temp files remain under artifacts.
    let artifacts_entries: Vec<String> = fs::read_dir(fx.state_dir.join("artifacts"))
        .expect("artifacts dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(artifacts_entries, vec!["runs".to_owned()]);
    let runs_entries: Vec<String> = fs::read_dir(fx.state_dir.join("artifacts/runs"))
        .expect("runs dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(runs_entries
        .iter()
        .all(|name| !name.starts_with("stats-bundle-")));
}

#[tokio::test]
async fn recipe_run_validation_prune_operations_events_and_missing_credentials() {
    let fx = fixture();

    for (body, expected_error) in [
        (r#"{"recipe":"nope","params":{}}"#, "unknown_recipe"),
        (
            r#"{"recipe":"contributions.chart","params":{"chart":"nope"}}"#,
            "unknown_chart",
        ),
        (
            r#"{"recipe":"sa3.plot","params":{"only":["not_a_chart"]}}"#,
            "invalid_recipe_params",
        ),
        (
            r#"{"recipe":"sa3.plot","params":{"dpi":"high"}}"#,
            "invalid_recipe_params",
        ),
        (r#"{}"#, "invalid_request"),
        (
            r#"{"recipe":"sa3.plot","params":{},"extra":1}"#,
            "invalid_request",
        ),
        (
            r#"{"recipe":"sa3.plot","params":[]}"#,
            "invalid_recipe_params",
        ),
    ] {
        let (status, _, response_body) = send(
            &fx.app.internal,
            post_json("/internal/v1/stats/recipes/run", body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(&response_body)["error"], expected_error, "{body}");
    }

    let source = write_legacy_dir(&fx._dir.path().join("recipe-legacy"), "recipe");
    let recipe_body = json!({
        "recipe": "legacy.import",
        "params": {
            "source_dir": source.to_string_lossy(),
            "source_label": "via-recipe",
        }
    })
    .to_string();
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/recipes/run", &recipe_body),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "recipe run failed: {}",
        String::from_utf8_lossy(&body)
    );
    let first = json_body(&body);
    let first_operation = first["operation_id"].as_i64().expect("operation id");
    assert!(first_operation > 0);
    let run_id = first["run_id"].as_str().expect("run id").to_owned();
    assert_eq!(first["recipe"], "legacy.import");
    assert_eq!(first["status"], "imported");
    assert_eq!(first["origin"], "imported");
    assert_eq!(first["reused"], false);
    assert_eq!(first["artifact_count"], 3);
    assert_eq!(
        first["artifact_names"],
        json!(["chart.png", "chart.txt", "data.csv"])
    );
    assert_eq!(first["manifest"]["run_id"], run_id);
    assert_eq!(
        first["manifest"]["artifacts"]
            .as_array()
            .expect("artifacts")
            .len(),
        3
    );

    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/recipes/run", &recipe_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second = json_body(&body);
    assert_eq!(second["run_id"], run_id);
    assert_eq!(second["reused"], true);
    assert_ne!(
        second["operation_id"].as_i64().expect("operation id"),
        first_operation
    );

    let (status, _, body) = send(
        &fx.app.internal,
        get("/internal/v1/stats/operations?limit=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let operations = json_body(&body);
    assert_eq!(operations["count"], 2);
    assert!(
        operations["operations"]
            .as_array()
            .expect("operations")
            .iter()
            .all(|operation| operation["kind"] == "stats.recipe"
                && operation["status"] == "succeeded")
    );

    let (status, _, body) = send(
        &fx.app.internal,
        get("/internal/v1/stats/events?after=0&limit=100"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events = json_body(&body);
    let event_count = events["count"].as_u64().expect("event count");
    assert!(event_count >= 2);
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["kind"].as_str().expect("kind"))
        .collect();
    assert!(kinds.contains(&"stats.recipe"));
    assert!(kinds.contains(&"stats.run.imported"));
    assert!(events["events"]
        .as_array()
        .expect("events")
        .iter()
        .all(|event| event["source"] == "stats"));
    let next_after = events["next_after"].as_i64().expect("next_after");
    let (status, _, body) = send(
        &fx.app.internal,
        get(&format!(
            "/internal/v1/stats/events?after={next_after}&limit=100"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tail = json_body(&body);
    assert_eq!(tail["count"], 0);
    assert!(tail["next_after"].is_null());

    let (status, _, body) = send(
        &fx.app.internal,
        get("/internal/v1/stats/events?after=0&limit=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["count"], 1);

    // Portal fetch fails closed on missing credentials before any network or
    // operation row is created.
    std::env::remove_var("GPPSTATS_USER");
    std::env::remove_var("GPPSTATS_PASSWORD");
    let operations_before = operations["count"].as_u64().expect("operations count");
    for path in [
        "/internal/v1/stats/fetch/meetings",
        "/internal/v1/stats/fetch/participants",
    ] {
        let (status, _, body) = send(&fx.app.internal, post_json(path, "{}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        let error = json_body(&body);
        assert_eq!(error["error"], "missing_credentials", "{path}");
        let message = error["message"].as_str().expect("message");
        assert!(
            message.contains("GPPSTATS_USER") || message.contains("GPPSTATS_PASSWORD"),
            "{message}"
        );
    }
    let (status, _, body) = send(
        &fx.app.internal,
        get("/internal/v1/stats/operations?limit=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json_body(&body)["count"]
            .as_u64()
            .expect("operations count"),
        operations_before,
        "missing credentials must not create an operation"
    );

    // Prune keeps the newest N runs and returns the typed report.
    let source_b = write_legacy_dir(&fx._dir.path().join("prune-legacy"), "prune");
    let imported_b = import_legacy(&fx, &source_b, "prune").await;
    let run_b = imported_b["run"]["run_id"].as_str().expect("run b");
    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/prune", r#"{"keep_latest":1}"#),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "prune failed: {}",
        String::from_utf8_lossy(&body)
    );
    let prune = json_body(&body);
    assert!(prune["operation_id"].as_i64().expect("operation id") > 0);
    assert_eq!(prune["keep_latest"], 1);
    assert_eq!(prune["kept"].as_array().expect("kept").len(), 1);
    assert_eq!(prune["removed"].as_array().expect("removed").len(), 1);
    let kept_id = prune["kept"][0].as_str().expect("kept id");
    assert_eq!(kept_id, run_b, "newest run is kept");
    let (status, _, body) = send(&fx.app.internal, get("/internal/v1/stats/runs")).await;
    assert_eq!(status, StatusCode::OK);
    let runs = json_body(&body);
    assert_eq!(runs["total"], 1);
    assert_eq!(runs["runs"][0]["run_id"], run_b);

    let (status, _, body) = send(
        &fx.app.internal,
        post_json("/internal/v1/stats/prune", r#"{"keep_latest":-1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_request");
}

#[tokio::test]
async fn stats_internal_routes_are_absent_from_other_roles() {
    for role in [Role::Hub, Role::Specs, Role::Scas, Role::Sa3] {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = other_role_config(dir.path(), role);
        let app = build_role_app(config).expect("build role app");
        let public = app.public.as_ref().expect("public router");
        for path in [
            "/internal/v1/stats/status",
            "/internal/v1/stats/health",
            "/internal/v1/stats/recipes",
            "/internal/v1/stats/runs",
        ] {
            let (status, _, _) = send(public, get(path)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "public leak {role} {path}");
        }
        let (status, _, _) = send(
            public,
            post_json(
                "/internal/v1/stats/import",
                r#"{"source_dir":"/tmp/not-allowed"}"#,
            ),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "public leak {role} import");
        let (status, _, _) = send(&app.internal, get("/internal/v1/stats/status")).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "non-stats internal router leaked stats route for {role}"
        );
    }
}
