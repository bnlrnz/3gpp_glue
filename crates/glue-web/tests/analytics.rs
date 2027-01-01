//! Offline integration tests for the Hub Analytics gallery, Stats internal API
//! proxies, visible bundle downloads and operator actions.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use glue_core::config::Config;
use glue_stats::{StatsPaths, StatsRuntime};
use glue_web::{build_role_app, build_role_app_with_stats, HubRuntime, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-analytics-test-token";

// ---------------------------------------------------------------------------
// Fixtures and helpers
// ---------------------------------------------------------------------------

struct StatsPeer {
    socket: PathBuf,
    state_dir: PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl StatsPeer {
    async fn stop(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for StatsPeer {
    fn drop(&mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

struct TestEnv {
    _dir: TempDir,
    peer: StatsPeer,
    runtime: Arc<StatsRuntime>,
    hub: RoleApp,
    hub_state: PathBuf,
    router: Router,
}

impl TestEnv {
    async fn shutdown(self) {
        let TestEnv { peer, .. } = self;
        peer.stop().await;
    }
}

async fn start_stats_peer(root: &Path) -> (StatsPeer, Arc<StatsRuntime>) {
    let state_dir = root.join("stats-state");
    fs::create_dir_all(&state_dir).expect("stats state dir");
    let socket = root.join("stats.sock");
    let toml = format!(
        "role = \"stats\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n",
        state_dir.display(),
        socket.display()
    );
    let config = Config::from_toml_str(&toml).expect("valid stats config");
    let paths = StatsPaths::from_config(&config);
    let runtime = StatsRuntime::from_paths(paths).expect("stats runtime");
    let app = build_role_app_with_stats(config, Some(runtime)).expect("build stats app");
    let runtime = app
        .state
        .stats_runtime()
        .expect("stats runtime wired")
        .clone();
    let listener = UnixListener::bind(&socket).expect("bind stats socket");
    let (sender, receiver) = oneshot::channel::<()>();
    let router = app.internal;
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = receiver.await;
            })
            .await;
    });
    (
        StatsPeer {
            socket,
            state_dir,
            shutdown: Some(sender),
            join: Some(join),
        },
        runtime,
    )
}

fn write_secret(root: &Path) -> PathBuf {
    let path = root.join("operator.token");
    fs::write(&path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    path
}

fn hub_config(root: &Path, stats_socket: Option<&Path>) -> Config {
    let secret = write_secret(root);
    let state_dir = root.join("hub-state");
    let run_dir = root.join("hub-run");
    fs::create_dir_all(&state_dir).expect("hub state dir");
    fs::create_dir_all(&run_dir).expect("hub run dir");
    let mut toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        run_dir.join("public.sock").display(),
        run_dir.join("internal.sock").display(),
        secret.display()
    );
    if let Some(socket) = stats_socket {
        toml.push_str(&format!(
            "\n[hub.peers]\nstats = \"{}\"\n",
            socket.display()
        ));
    }
    Config::from_toml_str(&toml).expect("valid hub config")
}

async fn setup_env() -> TestEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let (peer, runtime) = start_stats_peer(root).await;
    let config = hub_config(root, Some(&peer.socket));
    let hub_state = config.state_dir.clone();
    let hub = build_role_app(config).expect("build hub app");
    let router = hub.public.clone().expect("hub public router");
    TestEnv {
        _dir: dir,
        peer,
        runtime,
        hub,
        hub_state,
        router,
    }
}

struct LegacyFixture {
    dir: PathBuf,
    png: Vec<u8>,
    txt: Vec<u8>,
    csv: Vec<u8>,
    raw_json: Vec<u8>,
    markdown: Vec<u8>,
    nested_csv: Vec<u8>,
}

fn write_legacy_dir(dir: &Path, tag: &str, nested: bool) -> LegacyFixture {
    fs::create_dir_all(dir).expect("legacy dir");
    let mut png = b"\x89PNG\r\n\x1a\nsynthetic-".to_vec();
    png.extend_from_slice(tag.as_bytes());
    let txt = format!("# chart_class: meetings\n# ---\nmeeting,value\n{tag},1\n").into_bytes();
    let csv = format!("col,val\n{tag},1\n").into_bytes();
    let raw_json = json!({"tag": tag, "value": 1}).to_string().into_bytes();
    let markdown = format!("# Report {tag}\n").into_bytes();
    let nested_csv = if nested {
        let nested_dir = dir.join("nested");
        fs::create_dir_all(&nested_dir).expect("nested dir");
        format!("nested,val\n{tag},4\n").into_bytes()
    } else {
        Vec::new()
    };
    fs::write(dir.join("chart.png"), &png).expect("write png");
    fs::write(dir.join("chart.txt"), &txt).expect("write sidecar");
    fs::write(dir.join("data.csv"), &csv).expect("write csv");
    fs::write(dir.join("data.json"), &raw_json).expect("write json");
    fs::write(dir.join("report.md"), &markdown).expect("write markdown");
    if nested {
        fs::write(dir.join("nested").join("extra chart.csv"), &nested_csv)
            .expect("write nested csv");
    }
    LegacyFixture {
        dir: dir.to_path_buf(),
        png,
        txt,
        csv,
        raw_json,
        markdown,
        nested_csv,
    }
}

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
        .expect("fixed timestamp")
        .with_timezone(&Utc)
}

fn seed_run(env: &TestEnv, fixture: &LegacyFixture, label: &str) -> String {
    let outcome = env
        .runtime
        .import_legacy(&fixture.dir, Some(label), fixed_now(), Some("test"))
        .expect("import legacy output");
    assert!(outcome.outcome.created, "seed import must create a run");
    outcome.outcome.run.run_id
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

async fn stats_post_json(socket: &Path, path: &str, payload: &Value) -> (u16, Value) {
    let socket = socket.to_path_buf();
    let path = path.to_owned();
    let body = payload.to_string().into_bytes();
    let (status, bytes) = tokio::task::spawn_blocking(move || {
        let response = glue_web::internal_http::request_unix(
            &socket,
            "POST",
            &path,
            Some(&body),
            Some("application/json"),
            Duration::from_secs(10),
            4 * 1024 * 1024,
        )
        .expect("stats internal request");
        (response.status, response.body)
    })
    .await
    .expect("join stats request");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn ingest_raw(env: &TestEnv) {
    write_raw_snapshots(&env.peer.state_dir.join("raw"));
    let (status, value) = stats_post_json(
        &env.peer.socket,
        "/internal/v1/stats/ingest",
        &json!({"raw_dir": "raw", "results_per_page": 1000}),
    )
    .await;
    assert_eq!(status, 200, "ingest failed: {value}");
    assert_eq!(value["meetings"], 1);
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
        .expect("GET")
}

fn post_form(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("POST form")
}

fn post_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST JSON")
}

async fn get_text(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, body) = send(router, get(path)).await;
    (
        status,
        headers,
        String::from_utf8(body).expect("utf-8 body"),
    )
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    serde_urlencoded::to_string(pairs).expect("encode form")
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
}

fn request_with_jar(method: &str, uri: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("form request")
}

fn get_with_jar(uri: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET")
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

async fn wait_terminal(runtime: &Arc<HubRuntime>, operation_id: i64) -> glue_core::ops::Operation {
    let runtime = runtime.clone();
    tokio::task::spawn_blocking(move || {
        runtime
            .runner()
            .wait(operation_id, Duration::from_secs(30))
            .expect("wait call")
            .unwrap_or_else(|| panic!("operation {operation_id} did not finish"))
    })
    .await
    .expect("wait task")
}

async fn login_and_get_analytics_csrf(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = get_text(router, "/login?next=/analytics").await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let csrf = extract_csrf(&body);
    let request = request_with_jar(
        "POST",
        "/login",
        &encode_form(&[
            ("token", OPERATOR_TOKEN),
            ("_csrf", &csrf),
            ("next", "/analytics"),
        ]),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, _, body) = send(router, get_with_jar("/analytics", jar)).await;
    assert_eq!(status, StatusCode::OK);
    extract_csrf(&String::from_utf8(body).expect("page html"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn analytics_unavailable_without_stats_peer_and_status_keeps_hub_operations() {
    // No Stats peer configured.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = hub_config(dir.path(), None);
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let (status, _, body) = get_text(&router, "/analytics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Analytics unavailable"));
    assert!(body.contains("[hub.peers] stats"));
    assert!(body.contains("never reads Stats state files directly"));
    assert!(!body.contains("action=\"/analytics/run\""));

    // Configured peer socket missing; Hub operations are still visible.
    let dir2 = tempfile::tempdir().expect("tempdir");
    let missing = dir2.path().join("missing-stats.sock");
    let config = hub_config(dir2.path(), Some(&missing));
    let hub = build_role_app(config).expect("hub app");
    let router = hub.public.clone().expect("hub router");
    let runtime = hub.state.hub().expect("hub runtime").clone();
    let submitted = runtime
        .runner()
        .submit(
            glue_web::analytics::HUB_STATS_RECIPE_KIND,
            Some(glue_web::analytics::HUB_STATS_RECIPE_RESOURCE),
            Some("{}"),
            Some("operator"),
            || Ok(Some("{\"queued\":true}".to_owned())),
        )
        .expect("submit analytics operation");
    let operation_id = match submitted {
        glue_core::task::SubmitOutcome::Accepted(operation) => operation.id,
        other => panic!("unexpected submit outcome: {other:?}"),
    };
    let finished = wait_terminal(&runtime, operation_id).await;
    assert_eq!(finished.status.as_str(), "succeeded");

    let (status, _, body) = get_text(&router, "/analytics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Analytics unavailable"));

    let (status, headers, body) = send(&router, get("/analytics/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let text = String::from_utf8(body).expect("json text");
    assert!(!text.contains(OPERATOR_TOKEN));
    let payload: Value = serde_json::from_str(&text).expect("status JSON");
    assert_eq!(payload["available"], false);
    assert!(payload["stats"].is_null());
    assert_eq!(payload["runs"], json!([]));
    assert_eq!(payload["runs_total"], 0);
    let operations = payload["operations"].as_array().expect("operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0]["kind"], "stats.recipe");
    assert_eq!(operations[0]["status"], "succeeded");
    assert_eq!(operations[0]["id"], operation_id);

    // Proxy routes fail clearly without a peer and never read local decoys.
    let run_id = "a".repeat(64);
    for path in [
        format!("/analytics/runs/{run_id}/manifest.json"),
        format!("/analytics/runs/{run_id}/artifacts/chart.png"),
        format!("/analytics/runs/{run_id}/bundle.zip"),
    ] {
        let (status, _, _) = send(&router, get(&path)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
}

#[tokio::test]
async fn analytics_gallery_renders_stats_status_recipes_runs_and_selected_manifest() {
    let env = setup_env().await;
    ingest_raw(&env).await;
    let legacy = write_legacy_dir(&env._dir.path().join("seed-legacy"), "alpha", true);
    let run_id = seed_run(&env, &legacy, "seed-alpha");
    env.runtime
        .run_store()
        .set_artifact_visibility(&run_id, "data.json", false)
        .expect("hide data.json");

    let (status, _, body) = get_text(&env.router, "/analytics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("class=\"skip-link\" href=\"#main\""));
    assert!(body.contains("main id=\"main\""));
    assert!(body.contains("href=\"/analytics\""));
    assert!(body.contains(">Analytics</a>"));
    assert!(body.contains("aria-current=\"page\""));
    assert!(!body.contains("<script>"));
    assert!(!body.contains(" style="));
    assert!(!body.contains("onclick="));
    assert!(!body.contains("onload="));

    // Unauthenticated page shows login hint, not operator forms.
    assert!(body.contains("Log in to run recipes"));
    assert!(body.contains("/login?next=/analytics"));
    assert!(!body.contains("action=\"/analytics/run\""));
    assert!(!body.contains("action=\"/analytics/import\""));
    assert!(!body.contains("action=\"/analytics/prune\""));

    // Stats status summary and recipes catalog.
    assert!(body.contains("Stats status"));
    assert!(body.contains("Stats state is healthy"));
    assert!(body.contains(">ok</span>"));
    assert!(body.contains("Stats status counts"));
    assert!(body.contains("<code>artifacts</code>"));
    assert!(body.contains(">6</td>"));
    assert!(body.contains("data-live-poll=\"/analytics/status\""));
    assert!(body.contains("data-live-key=\"stats.health.detail\""));
    assert!(body.contains("data-live-key=\"runs_total\""));
    assert!(body.contains("<details class=\"analytics-status-counts\">"));
    assert!(!body.contains("<details class=\"analytics-status-counts\" open"));
    let status_pos = body
        .find("class=\"card analytics-status\"")
        .expect("status card");
    let gallery_pos = body
        .find("analytics-gallery-section")
        .expect("gallery section");
    let actions_pos = body
        .find("class=\"card analytics-actions")
        .expect("actions card");
    assert!(
        status_pos < gallery_pos,
        "status card should be above gallery"
    );
    assert!(
        status_pos < actions_pos,
        "status card should be above actions"
    );
    assert!(body.contains("legacy.import"));
    assert!(body.contains("sa3.plot"));
    assert!(body.contains("contributions.chart"));
    assert!(body.contains("Contribution charts"));
    assert!(body.contains("country_contributions"));
    assert!(body.contains("country"));

    // Recipe catalog explicitly maps each recipe to the outputs it produces.
    assert!(body.contains("Recipes and the outputs they produce"));
    assert!(body.contains("analytics-output-list"));
    assert!(body.contains("outputs and chart catalog"));
    let plot_start = body
        .find("<code>sa3.plot</code>")
        .expect("sa3.plot recipe row");
    let plot_row =
        &body[plot_start..plot_start + body[plot_start..].find("</tr>").expect("row end")];
    assert!(plot_row.contains("<code>contributions_per_meeting.png</code>"));
    assert!(plot_row.contains("unclean_ prefixed variants"));
    let animate_start = body
        .find("<code>sa3.animate</code>")
        .expect("sa3.animate recipe row");
    let animate_row =
        &body[animate_start..animate_start + body[animate_start..].find("</tr>").expect("row end")];
    assert!(animate_row.contains("<code>&lt;graph&gt;_timeline.gif</code>"));
    assert!(animate_row.contains("<code>&lt;graph&gt;_frames.csv</code>"));
    assert!(body.contains("Choose one of the 22 contribution chart keys"));
    assert!(body.contains("Imports an existing legacy output directory"));
    assert!(body.contains("<code>country_attendance_timeline_f2f_remote.png</code>"));

    // Chart catalog entries name the recipes that produce them.
    assert_eq!(
        body.matches("<th scope=\"col\">Produced by</th>").count(),
        3
    );
    let static_start = body
        .find("<caption>Static charts</caption>")
        .expect("static chart table");
    let static_table = &body[static_start..];
    let meetings_start = static_table
        .find("<td><code>meetings</code></td>")
        .expect("static meetings row");
    let meetings_row = &static_table[meetings_start
        ..meetings_start
            + static_table[meetings_start..]
                .find("</tr>")
                .expect("row end")];
    assert!(meetings_row.contains("<code>sa3.plot</code>"));
    assert!(meetings_row.contains("<code>sa3.all</code>"));
    assert!(!meetings_row.contains("<code>sa3.animate</code>"));
    let animation_start = body
        .find("<caption>Animation charts</caption>")
        .expect("animation chart table");
    let animation_table = &body[animation_start..];
    let animation_meetings_start = animation_table
        .find("<td><code>meetings</code></td>")
        .expect("animation meetings row");
    let animation_meetings_row = &animation_table[animation_meetings_start
        ..animation_meetings_start
            + animation_table[animation_meetings_start..]
                .find("</tr>")
                .expect("row end")];
    assert!(animation_meetings_row.contains("<code>sa3.animate</code>"));
    assert!(animation_meetings_row.contains("<code>sa3.all</code>"));
    assert!(!animation_meetings_row.contains("<code>sa3.plot</code>"));
    let contribution_start = body
        .find("<caption>Contribution charts</caption>")
        .expect("contribution chart table");
    let contribution_table = &body[contribution_start..];
    let country_start = contribution_table
        .find("<td><code>country_contributions</code></td>")
        .expect("country_contributions row");
    let country_row = &contribution_table[country_start
        ..country_start
            + contribution_table[country_start..]
                .find("</tr>")
                .expect("row end")];
    assert!(country_row.contains("<code>contributions.chart</code>"));
    assert!(country_row.contains("<code>contributions.render_all</code>"));
    assert!(country_row.contains("<code>attendance.countries</code>"));
    assert!(country_row.contains("<code>sa3.all</code>"));

    // Most prominent gallery: images & animations grid, category chips and tiles.
    assert!(body.contains("Images &amp; animations"));
    assert!(body.contains("data-analytics-gallery"));
    assert!(body.contains("data-gallery-filter=\"all\""));
    assert!(body.contains("data-gallery-filter=\"static\""));
    assert!(body.contains("data-gallery-filter=\"tables\""));
    assert!(body.contains("data-gallery-tile"));
    assert!(body.contains("Recipe <code>legacy.import</code>"));
    assert!(body.contains(&format!(
        "src=\"/analytics/runs/{run_id}/artifacts/chart.png\""
    )));
    assert!(!body.contains(&format!("/analytics/runs/{run_id}/artifacts/data.json")));

    // Runs list (newest first summary) and links.
    assert!(body.contains(&run_id));
    assert!(body.contains("seed-alpha"));
    assert!(body.contains(">imported</span>"));
    assert!(body.contains("5 visible / 6 total"));
    assert!(body.contains(&format!("href=\"/analytics?run={run_id}\"")));
    assert!(body.contains(&format!("href=\"/analytics/runs/{run_id}/manifest.json\"")));
    assert!(body.contains(&format!("href=\"/analytics/runs/{run_id}/bundle.zip\"")));

    // Selected run manifest, metadata, artifacts and deterministic ordering.
    let (status, _, selected) = get_text(&env.router, &format!("/analytics?run={run_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(selected.contains("Selected run"));
    assert!(selected.contains(&run_id));
    assert!(selected.contains("seed-alpha"));
    assert!(selected.contains("source_label"));
    assert!(selected.contains("legacy.import"));
    assert!(selected.contains(">imported</span>"));
    assert!(selected.contains("5 visible / 1 hidden"));
    assert!(selected.contains(&format!(
        "<img src=\"/analytics/runs/{run_id}/artifacts/chart.png\" alt=\"Preview of chart.png\" loading=\"lazy\">"
    )));
    assert!(selected.contains(&format!(
        "href=\"/analytics/runs/{run_id}/artifacts/chart.txt\""
    )));
    assert!(selected.contains(&format!(
        "href=\"/analytics/runs/{run_id}/artifacts/nested/extra%20chart.csv\""
    )));
    assert!(selected.contains(">Download</a>"));
    assert!(selected.contains(">visible</span>"));
    assert!(selected.contains(">hidden</span>"));
    assert!(selected.contains("<code>image/png</code>"));
    assert!(selected.contains(">png</span>"));
    assert!(selected.contains(">sidecar</span>"));
    assert!(selected.contains("<code>text/plain; charset=utf-8</code>"));
    assert!(selected.matches("<code>chart.png</code>").count() >= 2);
    assert!(selected.contains(&format!("href=\"/analytics/runs/{run_id}/manifest.json\"")));
    assert!(selected.contains(&format!("href=\"/analytics/runs/{run_id}/bundle.zip\"")));

    let expected_order = [
        "chart.png",
        "chart.txt",
        "data.csv",
        "nested/extra chart.csv",
        "data.json",
        "report.md",
    ];
    let mut previous = 0;
    for name in expected_order {
        let marker = format!("<code>{name}</code>");
        let position = selected
            .find(&marker)
            .unwrap_or_else(|| panic!("missing artifact row marker {marker}"));
        assert!(position >= previous, "artifact order wrong at {name}");
        previous = position;
    }

    // /analytics/runs/{run_id} renders the same selected gallery.
    let (status, _, via_path) = get_text(&env.router, &format!("/analytics/runs/{run_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(via_path.contains("Selected run"));
    assert!(via_path.contains(&run_id));

    // Invalid and unknown run ids are rejected deterministically.
    let (status, _, _) = get_text(&env.router, "/analytics?run=bad..id").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = get_text(&env.router, "/analytics/runs/bad..id").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let unknown = "f".repeat(64);
    let (status, _, missing) = get_text(&env.router, &format!("/analytics?run={unknown}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(missing.contains("was not found in Stats"));
    let (status, _, missing) = get_text(&env.router, &format!("/analytics/runs/{unknown}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(missing.contains("was not found in Stats"));

    env.shutdown().await;
}

#[tokio::test]
async fn analytics_manifest_and_artifact_proxy_stream_stats_bytes_safely() {
    let env = setup_env().await;
    let legacy = write_legacy_dir(&env._dir.path().join("proxy-legacy"), "proxy", true);
    let run_id = seed_run(&env, &legacy, "proxy");

    // Decoys inside the Hub state must never be read or served.
    let decoy_run_dir = env.hub_state.join("artifacts").join("runs").join(&run_id);
    fs::create_dir_all(decoy_run_dir.join("files")).expect("decoy dirs");
    fs::write(decoy_run_dir.join("files").join("chart.png"), b"hub decoy").expect("decoy png");
    fs::write(decoy_run_dir.join("manifest.json"), b"{\"decoy\":true}").expect("decoy manifest");

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/manifest.json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "application/json"
    );
    let disposition = headers
        .get(header::CONTENT_DISPOSITION)
        .expect("disposition")
        .to_str()
        .expect("ascii");
    assert!(disposition.contains("inline"));
    assert!(disposition.contains(&format!("{run_id}-manifest.json")));
    let manifest: Value = serde_json::from_slice(&body).expect("manifest JSON");
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["run_id"], run_id);
    assert_eq!(
        manifest["artifacts"].as_array().expect("artifacts").len(),
        6
    );

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/chart.png")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "image/png"
    );
    let length: usize = headers
        .get(header::CONTENT_LENGTH)
        .expect("length")
        .to_str()
        .expect("ascii")
        .parse()
        .expect("length number");
    assert_eq!(length, legacy.png.len());
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("disposition"),
        "inline; filename=\"chart.png\""
    );
    assert_eq!(body, legacy.png);
    assert_ne!(body, b"hub decoy");

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/chart.txt")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("disposition"),
        "attachment; filename=\"chart.txt\""
    );
    assert_eq!(body, legacy.txt);

    let (status, headers, body) = send(
        &env.router,
        get(&format!(
            "/analytics/runs/{run_id}/artifacts/nested/extra%20chart.csv"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("disposition"),
        "attachment; filename=\"extra chart.csv\""
    );
    assert_eq!(body, legacy.nested_csv);

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/data.csv")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "text/csv; charset=utf-8"
    );
    assert_eq!(body, legacy.csv);

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/data.json")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "application/json"
    );
    assert_eq!(body, legacy.raw_json);

    let (status, headers, body) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/report.md")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "text/markdown; charset=utf-8"
    );
    assert_eq!(body, legacy.markdown);

    for path in [
        "/analytics/runs/bad..id/manifest.json".to_owned(),
        format!("/analytics/runs/{run_id}/artifacts/%2e%2e%2fmanifest.json"),
        format!("/analytics/runs/{run_id}/artifacts/%2e%2e%2f%2e%2e%2fetc%2fpasswd"),
        "/analytics/runs/bad..id/artifacts/chart.png".to_owned(),
    ] {
        let (status, _, _) = send(&env.router, get(&path)).await;
        assert!(
            matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND),
            "{path} returned {status}"
        );
    }
    let missing_run = "0".repeat(64);
    let (status, _, _) = send(
        &env.router,
        get(&format!("/analytics/runs/{missing_run}/manifest.json")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &env.router,
        get(&format!(
            "/analytics/runs/{missing_run}/artifacts/chart.png"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &env.router,
        get(&format!("/analytics/runs/{run_id}/artifacts/missing.png")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    env.shutdown().await;
}

#[tokio::test]
async fn analytics_bundles_proxy_visible_artifacts_only() {
    let env = setup_env().await;
    let legacy_a = write_legacy_dir(&env._dir.path().join("bundle-a"), "bundle-a", true);
    let run_a = seed_run(&env, &legacy_a, "bundle-a");
    let legacy_b = write_legacy_dir(&env._dir.path().join("bundle-b"), "bundle-b", true);
    let run_b = seed_run(&env, &legacy_b, "bundle-b");
    env.runtime
        .run_store()
        .set_artifact_visibility(&run_a, "data.csv", false)
        .expect("hide run a data.csv");
    env.runtime
        .run_store()
        .set_artifact_visibility(&run_b, "chart.txt", false)
        .expect("hide run b chart.txt");

    let visible_a: BTreeSet<String> = [
        format!("{run_a}/chart.png"),
        format!("{run_a}/chart.txt"),
        format!("{run_a}/data.json"),
        format!("{run_a}/report.md"),
        format!("{run_a}/nested/extra chart.csv"),
    ]
    .into_iter()
    .collect();
    let visible_b: BTreeSet<String> = [
        format!("{run_b}/chart.png"),
        format!("{run_b}/data.csv"),
        format!("{run_b}/data.json"),
        format!("{run_b}/report.md"),
        format!("{run_b}/nested/extra chart.csv"),
    ]
    .into_iter()
    .collect();

    let single_path = format!("/analytics/runs/{run_a}/bundle.zip");
    let (status, headers, body) = send(&env.router, get(&single_path)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "application/zip"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("disposition")
            .to_str()
            .expect("ascii"),
        format!("attachment; filename=\"stats-{run_a}.zip\"")
    );
    let entries: BTreeSet<String> = zip_entry_names(&body).into_iter().collect();
    assert_eq!(entries, visible_a);
    assert!(!entries.contains(&format!("{run_a}/data.csv")));
    let (status, _, second_body) = send(&env.router, get(&single_path)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, second_body);

    let mut expected_multi = visible_a.clone();
    expected_multi.extend(visible_b.iter().cloned());
    let multi_path = format!("/analytics/bundle.zip?runs={run_a},{run_b}");
    let (status, headers, body) = send(&env.router, get(&multi_path)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("content type"),
        "application/zip"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("disposition"),
        "attachment; filename=\"stats-bundle.zip\""
    );
    let entries: BTreeSet<String> = zip_entry_names(&body).into_iter().collect();
    assert_eq!(entries, expected_multi);

    let form_body = encode_form(&[("runs", &format!("{run_a},{run_b}"))]);
    let (status, _, form_zip) = send(&env.router, post_form("/analytics/bundle", &form_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        zip_entry_names(&form_zip)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected_multi
    );

    let json_body = json!({"runs": [run_a, run_b]}).to_string();
    let (status, _, json_zip) = send(&env.router, post_json("/analytics/bundle", &json_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        zip_entry_names(&json_zip)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected_multi
    );

    let selected_body = json!({
        "runs": [{"run_id": run_a, "artifacts": ["chart.png"]}]
    })
    .to_string();
    let (status, _, selected_zip) =
        send(&env.router, post_json("/analytics/bundle", &selected_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        zip_entry_names(&selected_zip),
        vec![format!("{run_a}/chart.png")]
    );

    // Explicit selection of a hidden artifact is rejected by Stats.
    let hidden_body = json!({
        "runs": [{"run_id": run_a, "artifacts": ["data.csv"]}]
    })
    .to_string();
    let (status, _, _) = send(&env.router, post_json("/analytics/bundle", &hidden_body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let unknown = "0".repeat(64);
    let bad_gets = [
        ("/analytics/bundle.zip".to_owned(), StatusCode::BAD_REQUEST),
        (
            "/analytics/bundle.zip?runs=bad..id".to_owned(),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/analytics/bundle.zip?runs={run_a},{run_a}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/analytics/bundle.zip?runs={unknown}"),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (path, expected) in bad_gets {
        let (status, _, _) = send(&env.router, get(&path)).await;
        assert_eq!(status, expected, "{path}");
    }
    let (status, _, _) = send(&env.router, post_json("/analytics/bundle", "{not json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(
        &env.router,
        post_json("/analytics/bundle", r#"{"runs":[]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(&env.router, post_form("/analytics/bundle", "runs=")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Bundles are built by Stats in memory; Hub never writes artifact files.
    assert!(!env.hub_state.join("artifacts").exists());

    env.shutdown().await;
}

#[tokio::test]
async fn analytics_run_import_prune_auth_csrf_status_and_audit() {
    let env = setup_env().await;
    let mut jar = CookieJar::default();
    let csrf = login_and_get_analytics_csrf(&env.router, &mut jar).await;

    let (status, _, page) = send(&env.router, get_with_jar("/analytics", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(page).expect("page html");
    assert!(page.contains("action=\"/analytics/run\""));
    assert!(page.contains("action=\"/analytics/import\""));
    assert!(page.contains("action=\"/analytics/prune\""));
    assert!(page.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));
    assert!(page.contains("data-confirm=\"Run Stats recipe?\""));
    assert!(page.contains("data-confirm=\"Import legacy outputs into Stats?\""));
    assert!(page.contains("data-confirm=\"Prune older Stats runs?\""));
    assert!(page.contains("<option value=\"legacy.import\">legacy.import</option>"));
    assert!(page.contains("name=\"params\""));
    assert!(page.contains(">Run recipe</button>"));
    assert!(page.contains(">Import outputs</button>"));
    assert!(page.contains(">Prune runs</button>"));
    assert!(page.contains(">Generate all</button>"));
    assert!(page.contains("name=\"recipe\" value=\"sa3.all\""));
    assert!(page.contains("class=\"card analytics-actions\""));

    let anonymous = CookieJar::default();
    for (path, body) in [
        ("/analytics/run", "recipe=legacy.import&params=%7B%7D"),
        ("/analytics/import", "source_dir=%2Ftmp%2Fx"),
        ("/analytics/prune", "keep_latest=1"),
    ] {
        let (status, _, _) = send(
            &env.router,
            request_with_jar("POST", path, body, &anonymous),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    for (path, body) in [
        ("/analytics/run", "recipe=legacy.import&params=%7B%7D"),
        ("/analytics/import", "source_dir=%2Ftmp%2Fx"),
        ("/analytics/prune", "keep_latest=1"),
    ] {
        let body = format!("_csrf=wrong&{body}");
        let (status, _, _) = send(&env.router, request_with_jar("POST", path, &body, &jar)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let bad_run_bodies = [
        encode_form(&[("_csrf", &csrf), ("params", "{}")]),
        encode_form(&[("_csrf", &csrf), ("recipe", "bad recipe!")]),
        encode_form(&[
            ("_csrf", &csrf),
            ("recipe", "legacy.import"),
            ("params", "{not json"),
        ]),
        encode_form(&[
            ("_csrf", &csrf),
            ("recipe", "legacy.import"),
            ("params", "[]"),
        ]),
        encode_form(&[
            ("_csrf", &csrf),
            ("recipe", "no.such.recipe"),
            ("params", "{}"),
        ]),
    ];
    for body in bad_run_bodies {
        let (status, _, response) = send(
            &env.router,
            request_with_jar("POST", "/analytics/run", &body, &jar),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{body}: {}",
            String::from_utf8_lossy(&response)
        );
    }
    let import_empty = encode_form(&[("_csrf", &csrf), ("source_dir", "  ")]);
    let (status, _, _) = send(
        &env.router,
        request_with_jar("POST", "/analytics/import", &import_empty, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for keep in ["abc", "-1", ""] {
        let body = encode_form(&[("_csrf", &csrf), ("keep_latest", keep)]);
        let (status, _, _) = send(
            &env.router,
            request_with_jar("POST", "/analytics/prune", &body, &jar),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "keep_latest={keep:?}");
    }

    let runtime = env.hub.state.hub().expect("hub runtime").clone();
    assert!(runtime.list_operations(20).expect("operations").is_empty());

    // Run a recipe (legacy import through Stats /recipes/run).
    let live_source = write_legacy_dir(&env._dir.path().join("live-recipe"), "live-recipe", true);
    let params = json!({
        "source_dir": live_source.dir.to_string_lossy(),
        "source_label": "live-recipe",
    })
    .to_string();
    let body = encode_form(&[
        ("_csrf", &csrf),
        ("recipe", "legacy.import"),
        ("params", &params),
    ]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/analytics/run", &body, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        extract_location(&headers),
        "/analytics?notice=recipe_queued"
    );
    let recipe_op = runtime
        .list_operations(10)
        .expect("operations")
        .into_iter()
        .find(|operation| operation.kind == glue_web::analytics::HUB_STATS_RECIPE_KIND)
        .expect("recipe Hub operation");
    assert_eq!(recipe_op.resource.as_deref(), Some("stats_run"));
    assert_eq!(recipe_op.requested_by.as_deref(), Some("operator"));
    assert!(recipe_op
        .params_json
        .as_deref()
        .unwrap_or("")
        .contains("legacy.import"));
    let finished_recipe = wait_terminal(&runtime, recipe_op.id).await;
    assert_eq!(
        finished_recipe.status.as_str(),
        "succeeded",
        "{finished_recipe:?}"
    );
    let result: Value = serde_json::from_str(finished_recipe.result.as_deref().unwrap_or("{}"))
        .expect("recipe result JSON");
    let recipe_run_id = result["run_id"].as_str().expect("run id").to_owned();
    assert_eq!(result["recipe"], "legacy.import");
    assert_eq!(result["reused"], false);
    let recipe_events = runtime
        .runner()
        .events()
        .for_operation(recipe_op.id, 100)
        .expect("events");
    for kind in [
        "operation.queued",
        "operation.started",
        "operation.succeeded",
    ] {
        assert!(
            recipe_events.iter().any(|event| event.kind == kind),
            "missing Hub audit event {kind}"
        );
    }

    let (status, headers, status_body) = send(&env.router, get("/analytics/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).expect("cache control"),
        "no-store"
    );
    let status_text = String::from_utf8(status_body).expect("status json");
    assert!(!status_text.contains(OPERATOR_TOKEN));
    let payload: Value = serde_json::from_str(&status_text).expect("status JSON");
    assert_eq!(payload["available"], true);
    assert_eq!(payload["stats"]["role"], "stats");
    assert_eq!(payload["operations"][0]["kind"], "stats.recipe");
    assert_eq!(payload["operations"][0]["status"], "succeeded");
    assert_eq!(payload["operations"][0]["id"], recipe_op.id);
    assert_eq!(payload["runs"][0]["run_id"], recipe_run_id);
    assert_eq!(payload["runs_total"], 1);

    let (status, _, body) = send(
        &env.router,
        get_with_jar("/analytics?notice=recipe_queued", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).expect("page html");
    assert!(body.contains("Stats recipe run queued"));
    assert!(body.contains("stats.recipe"));
    assert!(body.contains(&recipe_run_id));
    let (status, _, activity) = get_text(&env.router, "/activity").await;
    assert_eq!(status, StatusCode::OK);
    assert!(activity.contains("stats.recipe"));

    // Import legacy outputs through the Hub action.
    let import_source = write_legacy_dir(&env._dir.path().join("live-import"), "live-import", true);
    let body = encode_form(&[
        ("_csrf", &csrf),
        ("source_dir", &import_source.dir.to_string_lossy()),
        ("label", "live-import"),
    ]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/analytics/import", &body, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        extract_location(&headers),
        "/analytics?notice=import_queued"
    );
    let import_op = runtime
        .list_operations(20)
        .expect("operations")
        .into_iter()
        .find(|operation| operation.kind == glue_web::analytics::HUB_STATS_IMPORT_KIND)
        .expect("import Hub operation");
    assert_eq!(import_op.resource.as_deref(), Some("stats_runs"));
    let finished_import = wait_terminal(&runtime, import_op.id).await;
    assert_eq!(
        finished_import.status.as_str(),
        "succeeded",
        "{finished_import:?}"
    );
    let import_result: Value =
        serde_json::from_str(finished_import.result.as_deref().unwrap_or("{}"))
            .expect("import result JSON");
    let import_run_id = import_result["run"]["run_id"]
        .as_str()
        .expect("import run id")
        .to_owned();
    let import_events = runtime
        .runner()
        .events()
        .for_operation(import_op.id, 100)
        .expect("events");
    assert!(import_events
        .iter()
        .any(|event| event.kind == "operation.succeeded"));

    let (_, _, status_body) = send(&env.router, get("/analytics/status")).await;
    let payload: Value = serde_json::from_slice(&status_body).expect("status JSON");
    assert_eq!(payload["runs_total"], 2);
    let runs = payload["runs"].as_array().expect("runs");
    assert!(runs.iter().any(|run| run["run_id"] == recipe_run_id));
    assert!(runs.iter().any(|run| run["run_id"] == import_run_id));

    // Prune keeps only the newest run and records the Hub operation.
    let body = encode_form(&[("_csrf", &csrf), ("keep_latest", "1")]);
    let (status, headers, _) = send(
        &env.router,
        request_with_jar("POST", "/analytics/prune", &body, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/analytics?notice=prune_queued");
    let prune_op = runtime
        .list_operations(20)
        .expect("operations")
        .into_iter()
        .find(|operation| operation.kind == glue_web::analytics::HUB_STATS_PRUNE_KIND)
        .expect("prune Hub operation");
    assert_eq!(prune_op.resource.as_deref(), Some("stats_runs"));
    let finished_prune = wait_terminal(&runtime, prune_op.id).await;
    assert_eq!(
        finished_prune.status.as_str(),
        "succeeded",
        "{finished_prune:?}"
    );
    let prune_events = runtime
        .runner()
        .events()
        .for_operation(prune_op.id, 100)
        .expect("events");
    assert!(prune_events
        .iter()
        .any(|event| event.kind == "operation.succeeded"));

    let (_, _, status_body) = send(&env.router, get("/analytics/status")).await;
    let payload: Value = serde_json::from_slice(&status_body).expect("status JSON");
    assert_eq!(payload["runs_total"], 1);
    assert_eq!(payload["runs"][0]["run_id"], import_run_id);
    let operations = payload["operations"].as_array().expect("operations");
    for kind in ["stats.recipe", "stats.import", "stats.prune"] {
        assert!(
            operations.iter().any(|operation| operation["kind"] == kind),
            "missing {kind} in status operations"
        );
    }

    let (status, _, body) = send(
        &env.router,
        get_with_jar("/analytics?notice=prune_queued", &jar),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body)
        .expect("page html")
        .contains("Stats run prune queued"));

    env.shutdown().await;
}
