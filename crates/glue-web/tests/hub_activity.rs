//! Offline integration tests for Hub activity/operations UI and API (HUB-06).
//!
//! Fixtures use temp state directories, local Hub event logs, loopback-free
//! shell fixture commands and synthetic data only.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_core::db;
use glue_core::events::{EventLog, NewEvent, Severity};
use glue_web::hub_activity::{date_bounds, events_to_csv, EventView, FeedFilters, FeedQueryParams};
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::{json, Value};
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-hub-activity-test-operator-token";

fn hub_config(root: &Path, extra: &str) -> Config {
    fs::create_dir_all(root).expect("create root");
    let secret = root.join("operator.token");
    fs::write(&secret, format!("{OPERATOR_TOKEN}\n")).expect("write operator secret");
    let state = root.join("state");
    let public = root.join("run/public.sock");
    let internal = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
{extra}
"#,
        state.display(),
        public.display(),
        internal.display(),
        secret.display()
    );
    Config::from_toml_str(&toml).expect("valid hub fixture config")
}

fn build_hub(root: &Path, extra: &str) -> RoleApp {
    build_role_app(hub_config(root, extra)).expect("build hub app")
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

fn get_with_jar(path: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET request")
}

fn post_form_with_jar(path: &str, body: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("POST form request")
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

async fn login_operator(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = send(router, get("/login?next=/activity")).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    let login_csrf = extract_csrf(&String::from_utf8(body).expect("login html"));
    let form = encode_form(&[
        ("token", OPERATOR_TOKEN),
        ("_csrf", &login_csrf),
        ("next", "/activity"),
    ]);
    let (status, headers, _) = send(router, post_form_with_jar("/login", &form, jar)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb(&headers);
    let (status, headers, body) = send(router, get_with_jar("/activity", jar)).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb(&headers);
    extract_csrf(&String::from_utf8(body).expect("activity html"))
}

fn append_events(app: &RoleApp, events: &[NewEvent]) {
    let runtime = app.state.hub().expect("hub runtime");
    let log = EventLog::open(runtime.db_path()).expect("open local event log");
    for event in events {
        log.append(event).expect("append local event");
    }
    let summary = runtime.pull_all();
    assert!(
        summary.sources.iter().all(|source| source.error.is_none()),
        "local pull unexpectedly failed: {summary:?}"
    );
}

#[allow(clippy::too_many_arguments)]
fn update_hub_event(
    app: &RoleApp,
    kind: &str,
    source: Option<&str>,
    severity: Option<&str>,
    created_at: Option<&str>,
) {
    let runtime = app.state.hub().expect("hub runtime");
    let conn = db::open(runtime.db_path()).expect("open hub db");
    if let Some(source) = source {
        conn.execute(
            "UPDATE hub_events SET source = ?1 WHERE kind = ?2",
            params![source, kind],
        )
        .expect("update source");
    }
    if let Some(severity) = severity {
        conn.execute(
            "UPDATE hub_events SET severity = ?1 WHERE kind = ?2",
            params![severity, kind],
        )
        .expect("update severity");
    }
    if let Some(created_at) = created_at {
        conn.execute(
            "UPDATE hub_events SET created_at = ?1 WHERE kind = ?2",
            params![created_at, kind],
        )
        .expect("update created_at");
    }
}

async fn fetch_operations_status(router: &Router) -> Value {
    let (status, _, body) = send(router, get("/operations/status")).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).expect("operations status JSON")
}

async fn wait_operation_view(router: &Router, name: &str, expected: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let payload = fetch_operations_status(router).await;
        if let Some(view) = payload["operations"].get(name) {
            if view
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status == expected)
            {
                return view.clone();
            }
        }
        if Instant::now() >= deadline {
            panic!("operation {name} did not reach status {expected:?}; last payload: {payload}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn parse_csv(input: &str) -> Vec<Vec<String>> {
    let chars: Vec<char> = input.chars().collect();
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if in_quotes {
            if ch == '"' {
                if chars.get(index + 1) == Some(&'"') {
                    field.push('"');
                    index += 2;
                } else {
                    in_quotes = false;
                    index += 1;
                }
            } else {
                field.push(ch);
                index += 1;
            }
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                index += 1;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                index += 1;
            }
            '\r' => {
                if chars.get(index + 1) == Some(&'\n') {
                    index += 1;
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                index += 1;
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                index += 1;
            }
            other => {
                field.push(other);
                index += 1;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

#[test]
fn filter_and_csv_helpers_are_bounded_and_parse_dates() {
    let params = FeedQueryParams {
        kind: Some(" spec.new_pdf ".to_owned()),
        source: None,
        severity: Some("warn".to_owned()),
        q: Some("a,b c".to_owned()),
        from: Some("2026-02-03".to_owned()),
        to: Some("not-a-date".to_owned()),
        limit: Some("0".to_owned()),
        offset: Some("-5".to_owned()),
        notice: None,
        notice_kind: None,
    };
    let filters = FeedFilters::from_params(&params);
    assert_eq!(filters.kind, "spec.new_pdf");
    assert_eq!(filters.severity, "warn");
    assert_eq!(filters.date_from, "2026-02-03");
    assert_eq!(filters.date_to, "");
    assert_eq!(filters.limit, 1);
    assert_eq!(filters.offset, 0);
    assert_eq!(
        filters.query_string(),
        "kind=spec.new_pdf&severity=warn&q=a%2Cb+c&from=2026-02-03"
    );
    let query = filters.export_query();
    assert_eq!(query.limit, 5000);
    assert_eq!(query.offset, 0);
    assert_eq!(query.date_from.as_deref(), Some("2026-02-03T00:00:00.000Z"));
    assert_eq!(query.date_to, None);

    let (start, end) = date_bounds(Some("2026-02-03"), Some("2026-02-03"));
    assert_eq!(start.as_deref(), Some("2026-02-03T00:00:00.000Z"));
    assert_eq!(end.as_deref(), Some("2026-02-04T00:00:00.000Z"));
    assert_eq!(date_bounds(Some("bad"), Some("2026-13-99")), (None, None));

    let view = EventView {
        id: 1,
        created_at: "2026-02-03T00:00:00Z".to_owned(),
        source: "hub".to_owned(),
        severity: "info".to_owned(),
        kind: "kind".to_owned(),
        key: None,
        subject: "33.511".to_owned(),
        title: "Title, with \"quote\"".to_owned(),
        detail: "line1\nline2".to_owned(),
        url: "/doc".to_owned(),
        operation_id: None,
        payload: json!({}),
    };
    let csv = events_to_csv(&[view]);
    assert!(csv.ends_with("\r\n"));
    let rows = parse_csv(&csv);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], "id");
    assert_eq!(rows[1][6], "Title, with \"quote\"");
    assert_eq!(rows[1][7], "line1\nline2");
}

#[tokio::test]
async fn activity_page_filters_escapes_and_shows_notices() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(
        root,
        r#"
[hub.jobs.page_job]
type = "command"
timeout = 5
command = ["sh", "-c", "printf ok"]
"#,
    );
    let router = app.public.as_ref().expect("public router");
    append_events(
        &app,
        &[
            NewEvent::new(
                "spec.new_pdf",
                "specs",
                Severity::Info,
                json!({
                    "title": "<script>alert(1)</script> PDF",
                    "detail": "unique detail alpha",
                    "subject": "33511-k00",
                    "url": "/docs/33511"
                }),
            )
            .with_key("spec-key"),
            NewEvent::new(
                "scas.new_document",
                "scas",
                Severity::Warning,
                json!({
                    "title": "SCAS 33511-k00",
                    "detail": "unique detail beta",
                    "url": "javascript:alert(1)"
                }),
            )
            .with_key("<b>key</b>"),
            NewEvent::new(
                "job.failed",
                "hub",
                Severity::Error,
                json!({"title": "Job failed", "detail": "boom unique gamma"}),
            )
            .with_key("job-key"),
        ],
    );
    update_hub_event(&app, "spec.new_pdf", Some("specs"), None, None);
    update_hub_event(&app, "scas.new_document", Some("scas"), None, None);
    update_hub_event(&app, "job.failed", Some("stats"), None, None);

    let (status, headers, body) = send(router, get("/activity")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("<h1>Activity</h1>"));
    assert!(html.contains("Operations"));
    assert!(html.contains("Changes"));
    assert!(!html.contains("<caption>Recent Hub operations, newest first</caption>"));
    assert!(html.contains("No operations yet"));
    assert!(html.contains("<caption>Aggregated events across roles, newest first</caption>"));
    assert!(html.contains("scope=\"col\""));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("/static/app.css"));
    assert!(html.contains("/static/app.js"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(!html.contains("<img src=x"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; PDF"));
    assert!(html.contains("&lt;b&gt;key&lt;/b&gt;"));
    assert!(!html.contains("href=\"javascript:alert(1)\""));
    assert!(html.contains("Log in to run"));
    assert!(!html.contains("data-op-run"));
    assert!(html.contains("for=\"filter-kind\""));
    assert!(html.contains("for=\"filter-source\""));
    assert!(html.contains("for=\"filter-severity\""));
    assert!(html.contains("for=\"filter-from\""));
    assert!(html.contains("for=\"filter-to\""));
    assert!(html.contains("for=\"filter-q\""));
    assert!(html.contains("Clear filters"));
    assert!(html.contains("href=\"/activity\""));
    assert!(html.contains("/activity/export.csv"));
    assert!(html.contains("/activity/export.json"));
    assert!(html.contains("/changes/export.csv"));
    assert!(html.contains("/changes/export.json"));
    assert!(html.contains("Showing 3 of 3 matching events"));
    assert_eq!(
        headers
            .get("content-security-policy")
            .expect("CSP header")
            .to_str()
            .unwrap(),
        "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
    );

    // Kind filter selects the option and limits the event rows.
    let (status, _, body) = send(router, get("/activity?kind=spec.new_pdf")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("value=\"spec.new_pdf\" selected"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; PDF"));
    assert!(!html.contains("SCAS 33511-k00"));
    assert!(!html.contains("Job failed"));
    assert!(html.contains("Showing 1 of 1 matching events"));
    assert!(html.contains("Filters active"));

    // Source filter works against aggregate source.
    let (_, _, body) = send(router, get("/activity?source=scas")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("SCAS 33511-k00"));
    assert!(!html.contains("Job failed"));
    assert!(html.contains("value=\"scas\" selected"));

    // Severity filter.
    let (_, _, body) = send(router, get("/activity?severity=error")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Job failed"));
    assert!(!html.contains("SCAS 33511-k00"));
    assert!(html.contains("value=\"error\" selected"));

    // Search filter matches payload text.
    let (_, _, body) = send(router, get("/activity?q=boom")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Job failed"));
    assert!(!html.contains("SCAS 33511-k00"));

    // Combined filters with no matches show the no-results state.
    let (_, _, body) = send(router, get("/activity?kind=job.failed&source=specs")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("No events match these filters."));
    assert!(html.contains("Showing 0 of 0 matching events"));

    // Invalid dates are ignored rather than producing errors.
    let (status, _, body) = send(router, get("/activity?from=bad&to=2026-13-40")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 3 of 3 matching events"));
    assert!(html.contains("Job failed"));

    // Filter notice is escaped and bounded.
    let long_notice = "n".repeat(500);
    let (status, _, body) = send(
        router,
        get(&format!(
            "/activity?notice=%3Cscript%3Ealert(1)%3C%2Fscript%3E+{long_notice}&notice_kind=error"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("data-notice"));
    assert!(html.contains("data-notice-kind=\"error\""));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("..."));
}

#[tokio::test]
async fn activity_date_filters_and_pagination_preserve_filters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, "");
    let router = app.public.as_ref().expect("public router");
    let dates = [
        "2026-02-01T12:00:00.000Z",
        "2026-02-02T12:00:00.000Z",
        "2026-02-03T12:00:00.000Z",
        "2026-02-04T12:00:00.000Z",
        "2026-02-05T12:00:00.000Z",
    ];
    let events: Vec<NewEvent> = (0..5)
        .map(|index| {
            NewEvent::new(
                format!("page.event.{index}"),
                "hub",
                Severity::Info,
                json!({
                    "title": format!("Page event title {index}"),
                    "detail": format!("page detail {index}")
                }),
            )
        })
        .collect();
    append_events(&app, &events);
    for (index, date) in dates.iter().enumerate() {
        update_hub_event(
            &app,
            &format!("page.event.{index}"),
            Some("hub"),
            None,
            Some(date),
        );
    }

    // First page: 2 newest events, Load more but no Previous.
    let (status, _, body) = send(router, get("/activity?limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 2 of 5 matching events"));
    assert!(html.contains("Page event title 4"));
    assert!(html.contains("Page event title 3"));
    assert!(!html.contains("Page event title 2"));
    assert!(html.contains("Load more"));
    assert!(html.contains("data-next-offset=\"2\""));
    assert!(html.contains("offset=2&amp;limit=2"));
    assert!(!html.contains("rel=\"prev\""));

    // Middle page with a filter preserves filter in both links.
    let (_, _, body) = send(router, get("/activity?source=hub&limit=2&offset=2")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 2 of 5 matching events"));
    assert!(html.contains("rel=\"prev\""));
    assert!(html.contains("source=hub&amp;offset=0&amp;limit=2"));
    assert!(html.contains("source=hub&amp;offset=4&amp;limit=2"));
    assert!(html.contains("value=\"hub\" selected"));

    // Last page has Previous but no Load more.
    let (_, _, body) = send(router, get("/activity?limit=2&offset=4")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 1 of 5 matching events"));
    assert!(html.contains("Page event title 0"));
    assert!(html.contains("rel=\"prev\""));
    assert!(!html.contains("Load more"));

    // Inclusive date range: 2026-02-02 through 2026-02-04.
    let (status, _, body) = send(router, get("/activity?from=2026-02-02&to=2026-02-04")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 3 of 3 matching events"));
    assert!(html.contains("Page event title 3"));
    assert!(html.contains("Page event title 2"));
    assert!(html.contains("Page event title 1"));
    assert!(!html.contains("Page event title 4"));
    assert!(!html.contains("Page event title 0"));

    // Single-day inclusive end bound.
    let (_, _, body) = send(router, get("/activity?from=2026-02-05&to=2026-02-05")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 1 of 1 matching events"));
    assert!(html.contains("Page event title 4"));
    assert!(!html.contains("Page event title 3"));

    // Reversed bounds naturally match nothing.
    let (_, _, body) = send(router, get("/activity?from=2026-02-04&to=2026-02-02")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("No events match these filters."));
    assert!(html.contains("Showing 0 of 0 matching events"));

    // Invalid dates ignored.
    let (_, _, body) = send(router, get("/activity?from=2026-99-99&to=bad")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Showing 5 of 5 matching events"));
}

#[tokio::test]
async fn exports_compatibility_aliases_and_events_api_filters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let app = build_hub(root, "");
    let router = app.public.as_ref().expect("public router");
    append_events(
        &app,
        &[
            NewEvent::new(
                "csv.event",
                "hub",
                Severity::Info,
                json!({
                    "title": "Spec \"A\", version 1",
                    "detail": "line one, with \"quotes\"\nline two",
                    "subject": "33511-k00",
                    "url": "/docs/a"
                }),
            )
            .with_key("csv-key-1"),
            NewEvent::new(
                "csv.event2",
                "hub",
                Severity::Warning,
                json!({
                    "title": "Second event",
                    "detail": "plain detail, with comma",
                    "subject": "33128-g30",
                    "url": "https://example.test/x"
                }),
            )
            .with_key("csv-key-2"),
            NewEvent::new(
                "csv.event3",
                "hub",
                Severity::Info,
                json!({"title": "Third event", "detail": "plain third"}),
            ),
        ],
    );
    update_hub_event(
        &app,
        "csv.event",
        Some("specs"),
        Some("info"),
        Some("2026-03-01T10:00:00.000Z"),
    );
    update_hub_event(
        &app,
        "csv.event2",
        Some("scas"),
        Some("warning"),
        Some("2026-03-02T10:00:00.000Z"),
    );
    update_hub_event(
        &app,
        "csv.event3",
        Some("scas"),
        Some("info"),
        Some("2026-03-03T10:00:00.000Z"),
    );

    // CSV export: headers, disposition, quoting and filtering.
    let (status, headers, body) = send(router, get("/activity/export.csv?source=specs")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).expect("csv content-type"),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("csv disposition"),
        "attachment; filename=\"feed.csv\""
    );
    let csv = String::from_utf8(body.clone()).expect("csv utf8");
    assert!(csv.contains("\r\n"));
    let rows = parse_csv(&csv);
    assert_eq!(rows.len(), 2, "header + 1 filtered row: {csv:?}");
    assert_eq!(
        rows[0],
        vec![
            "id",
            "created_at",
            "kind",
            "source",
            "severity",
            "subject",
            "title",
            "detail",
            "url"
        ]
    );
    assert_eq!(rows[1][1], "2026-03-01T10:00:00Z");
    assert_eq!(rows[1][2], "csv.event");
    assert_eq!(rows[1][3], "specs");
    assert_eq!(rows[1][4], "info");
    assert_eq!(rows[1][5], "33.511");
    assert_eq!(rows[1][6], "Spec \"A\", version 1");
    assert_eq!(rows[1][7], "line one, with \"quotes\"\nline two");
    assert_eq!(rows[1][8], "/docs/a");
    assert!(rows[1][0].parse::<i64>().is_ok());

    // Compatibility CSV alias returns the same body.
    let (status, headers, compat_body) =
        send(router, get("/changes/export.csv?source=specs")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"feed.csv\""
    );
    assert_eq!(compat_body, body);

    // JSON export with source + severity filter.
    let (status, headers, body) = send(
        router,
        get("/activity/export.json?source=scas&severity=warning"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .expect("json content-type"),
        "application/json"
    );
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .expect("json disposition"),
        "attachment; filename=\"feed.json\""
    );
    let exported: Vec<Value> = serde_json::from_slice(&body).expect("json export array");
    assert_eq!(exported.len(), 1);
    let view = &exported[0];
    assert_eq!(view["kind"], "csv.event2");
    assert_eq!(view["source"], "scas");
    assert_eq!(view["severity"], "warning");
    assert_eq!(view["subject"], "33.128");
    assert_eq!(view["title"], "Second event");
    assert_eq!(view["detail"], "plain detail, with comma");
    assert_eq!(view["url"], "https://example.test/x");
    assert_eq!(view["key"], "csv-key-2");
    assert_eq!(view["created_at"], "2026-03-02T10:00:00Z");
    assert!(view.get("payload").is_some());
    assert!(view.get("operation_id").is_some());

    let (status, _, compat_json) = send(router, get("/changes/export.json?source=scas")).await;
    assert_eq!(status, StatusCode::OK);
    let compat_views: Vec<Value> = serde_json::from_slice(&compat_json).expect("compat json");
    assert_eq!(compat_views.len(), 2);
    assert_eq!(compat_views[0]["kind"], "csv.event3");
    assert_eq!(compat_views[1]["kind"], "csv.event2");

    // /changes/data legacy array with paging and ignoring invalid limit.
    let (status, _, body) = send(router, get("/changes/data?source=scas&limit=1&offset=1")).await;
    assert_eq!(status, StatusCode::OK);
    let data: Vec<Value> = serde_json::from_slice(&body).expect("data array");
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["title"], "Second event");
    assert_eq!(data[0]["subject"], "33.128");
    let (status, _, body) = send(router, get("/changes/data?limit=not-a-number")).await;
    assert_eq!(status, StatusCode::OK);
    let data: Vec<Value> = serde_json::from_slice(&body).expect("data array");
    assert_eq!(data.len(), 3);

    // /api/v1/events keeps existing response keys and adds date/offset filters.
    let (status, _, body) = send(
        router,
        get("/api/v1/events?from=2026-03-01&to=2026-03-02&limit=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_slice(&body).expect("events API json");
    assert_eq!(payload["count"], 2);
    assert!(payload.get("next_after").is_some());
    let events = payload["events"].as_array().expect("events array");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "csv.event2");
    assert_eq!(events[1]["kind"], "csv.event");
    assert!(events[0].get("source_event_id").is_some());
    assert!(events[0].get("payload").is_some());
    assert!(events[0].get("ingested_at").is_some());

    let (_, _, body) = send(router, get("/api/v1/events?offset=1&limit=1")).await;
    let payload: Value = serde_json::from_slice(&body).expect("events API json");
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["events"][0]["kind"], "csv.event2");

    let (_, _, body) = send(router, get("/api/v1/events?from=bad&to=bad")).await;
    let payload: Value = serde_json::from_slice(&body).expect("events API json");
    assert_eq!(payload["count"], 3);

    let (_, _, body) = send(router, get("/api/v1/events?source=scas")).await;
    let payload: Value = serde_json::from_slice(&body).expect("events API json");
    assert_eq!(payload["count"], 2);
}

#[tokio::test]
async fn refresh_requires_operator_and_csrf_and_pulls_new_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let dead_socket = root.join("run/dead-peer.sock");
    let extra = format!("\n[hub.peers]\ndead = \"{}\"\n", dead_socket.display());
    let app = build_hub(root, &extra);
    let router = app.public.as_ref().expect("public router");

    // Unauthenticated refresh redirects to login.
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/refresh", "", &CookieJar::default()),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = extract_location(&headers);
    assert!(location.contains("/login"), "{location}");
    assert!(location.contains("next=%2Factivity"), "{location}");

    let mut jar = CookieJar::default();
    let csrf = login_operator(router, &mut jar).await;

    // Authenticated but missing/invalid CSRF fails closed.
    let missing = post_form_with_jar("/activity/refresh", "", &jar);
    let (status, _, _) = send(router, missing).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let wrong = post_form_with_jar(
        "/activity/refresh",
        &encode_form(&[("_csrf", "wrong-csrf"), ("next", "/activity")]),
        &jar,
    );
    let (status, _, _) = send(router, wrong).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Append a new local event, then refresh with a safe next path.
    append_event_only(
        &app,
        NewEvent::new(
            "refresh.event",
            "hub",
            Severity::Info,
            json!({"title": "Refreshed event one"}),
        ),
    );
    let form = encode_form(&[("_csrf", &csrf), ("next", "/activity?source=hub")]);
    let (status, headers, _) =
        send(router, post_form_with_jar("/activity/refresh", &form, &jar)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity?source=hub");

    // Dead peer failure is non-fatal: page shows warning and the pulled event.
    let (status, _, body) = send(router, get_with_jar("/activity?source=hub", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Some event sources could not be refreshed"));
    assert!(html.contains("Refreshed event one"));

    // /changes/refresh alias, unsafe next rejected to /activity, second event pulled.
    append_event_only(
        &app,
        NewEvent::new(
            "refresh.event2",
            "hub",
            Severity::Info,
            json!({"title": "Refreshed event two"}),
        ),
    );
    let form = encode_form(&[("_csrf", &csrf), ("next", "//evil.example")]);
    let (status, headers, _) =
        send(router, post_form_with_jar("/changes/refresh", &form, &jar)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let (_, _, body) = send(router, get_with_jar("/activity", &jar)).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Refreshed event two"));

    // Compatibility redirects remain.
    let (status, headers, _) = send(router, get("/changes")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let (status, headers, _) = send(router, get("/actions")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
}

fn append_event_only(app: &RoleApp, event: NewEvent) {
    let runtime = app.state.hub().expect("hub runtime");
    let log = EventLog::open(runtime.db_path()).expect("open local event log");
    log.append(&event).expect("append local event");
}

#[tokio::test]
async fn operations_run_buttons_confirm_csrf_busy_and_status_polling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let release = root.join("slow.release");
    let extra = format!(
        r#"
[hub.jobs.job_ok]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'job output'"]

[hub.jobs.job_fail]
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'bad output'; exit 2"]

[hub.jobs.wrapped_job]
type = "command"
schedule = "daily"
description = "Wrapped job description"
timeout = 5
command = ["sh", "-c", "printf 'wrapped job output'"]

[hub.actions.echo]
label = "Echo action"
type = "command"
timeout = 5
command = ["sh", "-c", "printf 'hello action'"]

[hub.actions.danger]
label = "Danger action"
type = "command"
confirm = true
timeout = 5
command = ["sh", "-c", "printf 'confirmed output'"]

[hub.actions.wrap]
label = "Wrap action"
type = "job"
job = "wrapped_job"

[hub.actions.slow]
label = "Slow action"
type = "command"
timeout = 10
command = ["sh", "-c", "while [ ! -f '{}' ]; do sleep 0.02; done; printf 'slow done'"]
"#,
        release.display()
    );
    let app = build_hub(root, &extra);
    let router = app.public.as_ref().expect("public router");
    let runtime = app.state.hub().expect("hub runtime");

    // Configured rows exist before running; none has an operation yet.
    let payload = fetch_operations_status(router).await;
    let operations = payload["operations"]
        .as_object()
        .expect("operations object");
    let expected_keys: BTreeSet<&str> = ["danger", "echo", "job_fail", "job_ok", "slow", "wrap"]
        .into_iter()
        .collect();
    let actual_keys: BTreeSet<&str> = operations.keys().map(String::as_str).collect();
    assert_eq!(actual_keys, expected_keys);
    assert!(
        operations.values().all(Value::is_null),
        "never-run rows must be null: {payload}"
    );
    assert_eq!(payload.as_object().unwrap().len(), 1, "only operations key");

    // Configured row count matches rendered operator rows and live keys.
    let mut jar = CookieJar::default();
    let csrf = login_operator(router, &mut jar).await;
    let (status, _, body) = send(router, get_with_jar("/activity", &jar)).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("data-live-poll=\"/operations/status\""));
    assert!(html.contains("data-live-url=\"/operations/status\""));
    assert!(html.contains("data-live-interval-ms=\"2000\""));
    assert!(html.contains("data-live-operations"));
    for name in ["danger", "echo", "job_fail", "job_ok", "slow", "wrap"] {
        assert!(
            html.contains(&format!("data-operation=\"{name}\"")),
            "{name}"
        );
        assert!(
            html.contains(&format!("data-live-key=\"operations.{name}.status\"")),
            "{name}"
        );
        assert!(
            html.contains(&format!("data-live-key=\"operations.{name}.elapsed\"")),
            "{name}"
        );
    }
    assert!(html.contains("action=\"/activity/actions/echo/run\""));
    assert!(html.contains("action=\"/activity/jobs/job_ok/run\""));
    assert!(html.contains("action=\"/activity/actions/wrap/run\""));
    assert!(html.contains("action=\"/activity/actions/danger/run\""));
    assert!(html.contains("data-confirm=\"Run Danger action?\""));
    assert_eq!(html.matches("name=\"confirmed\"").count(), 1);
    assert!(html.contains("name=\"confirmed\" value=\"yes\""));
    assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));
    assert!(html.contains("data-op-run"));
    assert!(html.contains("data-op-status=\"never run\""));
    assert!(html.contains("Wrapped job description"));

    // Non-operator cannot run jobs/actions and no operation is created.
    let anonymous = CookieJar::default();
    for (path, name) in [
        ("/activity/jobs/job_ok/run", "job_ok"),
        ("/activity/actions/echo/run", "echo"),
    ] {
        let (status, headers, _) = send(
            router,
            post_form_with_jar(path, &encode_form(&[("next", "/activity")]), &anonymous),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}");
        assert!(extract_location(&headers).contains("/login"));
    }
    assert!(runtime.list_operations(50).expect("list ops").is_empty());

    // Authenticated operator still needs CSRF.
    for (path, form) in [
        ("/activity/jobs/job_ok/run", String::new()),
        (
            "/activity/actions/echo/run",
            encode_form(&[("_csrf", "wrong"), ("next", "/activity")]),
        ),
    ] {
        let (status, _, _) = send(router, post_form_with_jar(path, &form, &jar)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(runtime.list_operations(50).expect("list ops").is_empty());

    // Unknown job/action returns 404.
    for path in [
        "/activity/jobs/missing/run",
        "/activity/actions/missing/run",
    ] {
        let (status, _, _) = send(
            router,
            post_form_with_jar(path, &encode_form(&[("_csrf", &csrf)]), &jar),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }

    // Confirmation-gated action rejects missing/false confirmation without
    // creating any operation, redirecting with an error notice.
    for form_body in [
        encode_form(&[("_csrf", &csrf), ("next", "/activity")]),
        encode_form(&[("_csrf", &csrf), ("next", "/activity"), ("confirmed", "no")]),
        encode_form(&[
            ("_csrf", &csrf),
            ("next", "/activity"),
            ("confirmed", "false"),
        ]),
    ] {
        let (status, headers, _) = send(
            router,
            post_form_with_jar("/activity/actions/danger/run", &form_body, &jar),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let location = extract_location(&headers);
        assert!(location.starts_with("/activity?"), "{location}");
        assert!(location.contains("notice="), "{location}");
        assert!(location.contains("notice_kind=error"), "{location}");
        assert!(
            location.to_ascii_lowercase().contains("confirm"),
            "{location}"
        );
    }
    assert!(runtime.list_operations(50).expect("list ops").is_empty());
    assert!(fetch_operations_status(router).await["operations"]["danger"].is_null());
    let (status, _, body) = send(
        router,
        get_with_jar(
            "/activity?notice=Action+requires+confirmation&notice_kind=error",
            &jar,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Action requires confirmation"));
    assert!(html.contains("data-notice-kind=\"error\""));

    // Confirmed action runs and reports success/output through polling.
    let form = encode_form(&[
        ("_csrf", &csrf),
        ("next", "/activity"),
        ("confirmed", "yes"),
    ]);
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/actions/danger/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let danger = wait_operation_view(router, "danger", "ok").await;
    assert_eq!(danger["raw_status"], "succeeded");
    assert_eq!(danger["run_kind"], "action");
    assert_eq!(danger["run_path"], "/activity/actions/danger/run");
    assert_eq!(danger["type"], "command");
    assert_eq!(danger["confirm"], true);
    assert!(danger["operation_id"].as_i64().is_some());
    assert!(danger["started"].as_str().is_some());
    assert!(danger["finished"].as_str().is_some());
    assert!(danger["duration_s"].as_f64().is_some());
    assert!(danger["elapsed"].as_str().unwrap().ends_with('s'));
    assert!(danger["output"]
        .as_str()
        .unwrap()
        .contains("confirmed output"));
    assert!(danger["error"].is_null());
    assert_eq!(
        runtime.list_operations(1).expect("ops")[0].kind,
        "hub.action"
    );

    // Direct job run honors safe next "/" and creates a hub.job operation.
    let form = encode_form(&[("_csrf", &csrf), ("next", "/")]);
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/jobs/job_ok/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/");
    let job_ok = wait_operation_view(router, "job_ok", "ok").await;
    assert_eq!(job_ok["raw_status"], "succeeded");
    assert_eq!(job_ok["run_kind"], "job");
    assert_eq!(job_ok["run_path"], "/activity/jobs/job_ok/run");
    assert_eq!(job_ok["type"], "job");
    assert_eq!(job_ok["confirm"], false);
    assert_eq!(job_ok["output"], "job output");
    let latest = runtime.list_operations(1).expect("ops").remove(0);
    assert_eq!(latest.kind, "hub.job");
    assert_eq!(latest.result.as_deref(), Some("job output"));

    // Failed job reports failed status, raw status and error.
    let form = encode_form(&[("_csrf", &csrf), ("next", "/activity")]);
    send(
        router,
        post_form_with_jar("/activity/jobs/job_fail/run", &form, &jar),
    )
    .await;
    let failed = wait_operation_view(router, "job_fail", "failed").await;
    assert_eq!(failed["raw_status"], "failed");
    assert!(failed["error"].as_str().unwrap().contains("exited with 2"));
    assert!(failed["error"].as_str().unwrap().contains("bad output"));

    // Standalone command action; unsafe next falls back to /activity.
    let form = encode_form(&[("_csrf", &csrf), ("next", "//evil.example")]);
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/actions/echo/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let echo = wait_operation_view(router, "echo", "ok").await;
    assert_eq!(echo["output"], "hello action");
    assert_eq!(echo["run_kind"], "action");
    assert_eq!(echo["run_path"], "/activity/actions/echo/run");
    assert_eq!(
        runtime
            .list_operations(1)
            .expect("ops")
            .first()
            .expect("latest")
            .kind,
        "hub.action"
    );

    // Wrapped job action is de-duplicated under the action name and falls back
    // to the wrapped job's latest operation when needed.
    let form = encode_form(&[("_csrf", &csrf), ("next", "/activity")]);
    let (status, _, _) = send(
        router,
        post_form_with_jar("/activity/actions/wrap/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let wrap = wait_operation_view(router, "wrap", "ok").await;
    assert_eq!(wrap["label"], "Wrap action");
    assert_eq!(wrap["type"], "job");
    assert_eq!(wrap["schedule"], "daily");
    assert_eq!(wrap["description"], "Wrapped job description");
    assert_eq!(wrap["run_kind"], "action");
    assert_eq!(wrap["run_path"], "/activity/actions/wrap/run");
    assert_eq!(wrap["confirm"], false);
    assert_eq!(wrap["output"], "wrapped job output");
    let payload = fetch_operations_status(router).await;
    assert!(!payload["operations"]
        .as_object()
        .unwrap()
        .contains_key("wrapped_job"));

    // Deterministic busy action: keep the command running until released.
    let form = encode_form(&[("_csrf", &csrf), ("next", "/activity")]);
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/actions/slow/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(extract_location(&headers), "/activity");
    let running_view = wait_operation_view(router, "slow", "running").await;
    let first_operation_id = running_view["operation_id"].as_i64().expect("op id");
    assert!(running_view["raw_status"] == "running" || running_view["raw_status"] == "queued");
    assert!(running_view["elapsed"].as_str().unwrap().ends_with('s'));

    // Live running markup.
    let (_, _, body) = send(router, get_with_jar("/activity", &jar)).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("data-op-status=\"running\""));
    assert!(html.contains("data-op-started=\"20"));
    assert!(html.contains("data-live-key=\"operations.slow.status\""));

    // Second run while busy: redirects with error notice, no duplicate operation.
    let (status, headers, _) = send(
        router,
        post_form_with_jar("/activity/actions/slow/run", &form, &jar),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = extract_location(&headers);
    assert!(location.contains("notice_kind=error"), "{location}");
    assert!(location.contains("busy"), "{location}");
    let slow_operations = runtime
        .list_operations(50)
        .expect("ops")
        .into_iter()
        .filter(|operation| operation.resource.as_deref() == Some("hub.action:slow"))
        .collect::<Vec<_>>();
    assert_eq!(slow_operations.len(), 1);
    assert_eq!(slow_operations[0].id, first_operation_id);
    let still_one = fetch_operations_status(router).await;
    assert_eq!(
        still_one["operations"]["slow"]["operation_id"].as_i64(),
        Some(first_operation_id)
    );

    fs::write(&release, "go").expect("release slow action");
    let slow = wait_operation_view(router, "slow", "ok").await;
    assert_eq!(slow["output"], "slow done");
    assert_eq!(slow["operation_id"].as_i64(), Some(first_operation_id));
}
