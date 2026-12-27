//! Integration tests for the Specs role public compatibility API, SSR page,
//! operator-protected fetch actions and safe static archive serving.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_3gpp::{
    DownloadOptions, DownloadOutcome, DownloadStatus, RemoteEntry, RemoteMetadata, RemoteTransport,
    TransportError,
};
use glue_core::config::Config;
use glue_specs::{
    FetchState, SpecsRuntime, SpecsSettings, DEFAULT_REMOTE_ARCHIVE_ROOT, DEFAULT_REMOTE_PDF_ROOT,
    DEFAULT_TRANSPORT_BASE_URL,
};
use glue_web::{build_role_app, build_role_app_with_specs, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-specs-test-operator-token";

const PDF_H10: &[u8] = b"%PDF-1.4 h10\n";
const PDF_I00: &[u8] = b"%PDF-1.4 i00\n";
const DOCX_J00: &[u8] = b"PK docx fallback\n";
const PDF_33116: &[u8] = b"%PDF-1.4 33116\n";
const PDF_33116_DUP: &[u8] = b"%PDF-1.4 33116 duplicate\n";
const DOC_33115: &[u8] = b"legacy doc body\n";
const PDF_MISC: &[u8] = b"%PDF-1.4 unparsed misc\n";
const PDF_ODD: &[u8] = b"%PDF-1.4 odd name\n";

fn write_archive(archive_dir: &Path) -> PathBuf {
    fs::create_dir_all(archive_dir).expect("create archive dir");
    fs::create_dir_all(archive_dir.join("nested")).expect("create nested dir");
    let files: [(&str, &[u8]); 8] = [
        ("33328-h10.pdf", PDF_H10),
        ("33328-i00.pdf", PDF_I00),
        ("33328-j00.docx", DOCX_J00),
        ("33116-h00.pdf", PDF_33116),
        ("33116-h00 (1).pdf", PDF_33116_DUP),
        ("33115-h00.doc", DOC_33115),
        ("misc.pdf", PDF_MISC),
        ("odd name.pdf", PDF_ODD),
    ];
    for (name, bytes) in files {
        fs::write(archive_dir.join(name), bytes).expect("write archive fixture");
    }
    fs::write(archive_dir.join("readme.txt"), b"ignored").expect("write ignored file");
    archive_dir.to_path_buf()
}

fn write_catalog(catalog_path: &Path) {
    let catalog = json!({
        "generated_at": "2026-01-01T00:00:00+00:00",
        "source": "test",
        "specs": {
            "33.328": {
                "type": "TS",
                "number": "33.328",
                "title": "IP Multimedia Subsystem (IMS) media plane security"
            },
            "33.116": {
                "type": "TS",
                "number": "33.116",
                "title": "Security Assurance Specification (SCAS) for the MME network product class"
            },
            "33.115": {
                "type": "TR",
                "number": "33.115",
                "title": "Fallback document title"
            }
        }
    });
    fs::write(
        catalog_path,
        serde_json::to_vec(&catalog).expect("serialize catalog"),
    )
    .expect("write catalog");
}

struct BlockGate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl BlockGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, false)),
            changed: Condvar::new(),
        })
    }

    fn block(&self) {
        let mut state = self.state.lock().expect("gate lock");
        state.0 = true;
        self.changed.notify_all();
        while !state.1 {
            state = self.changed.wait(state).expect("gate wait");
        }
    }

    fn wait_entered(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().expect("gate lock");
        loop {
            if state.0 {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, wait) = self
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .expect("gate wait");
            state = guard;
            if wait.timed_out() && !state.0 {
                return false;
            }
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("gate lock");
        state.1 = true;
        self.changed.notify_all();
    }
}

struct FakeTransport {
    dirs: HashMap<String, Vec<String>>,
    block_dir: Option<String>,
    gate: Option<Arc<BlockGate>>,
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn empty() -> Arc<Self> {
        Arc::new(Self {
            dirs: HashMap::new(),
            block_dir: None,
            gate: None,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn blocking(block_dir: &str, gate: Arc<BlockGate>) -> Arc<Self> {
        Arc::new(Self {
            dirs: HashMap::new(),
            block_dir: Some(block_dir.to_owned()),
            gate: Some(gate),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl RemoteTransport for FakeTransport {
    fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>, TransportError> {
        self.calls
            .lock()
            .expect("calls lock")
            .push(format!("list:{remote_dir}"));
        if self.block_dir.as_deref() == Some(remote_dir) {
            if let Some(gate) = &self.gate {
                gate.block();
            }
        }
        Ok(self
            .dirs
            .get(remote_dir)
            .into_iter()
            .flat_map(|names| names.iter())
            .map(|name| RemoteEntry {
                name: name.clone(),
                size: None,
                modified: None,
                is_dir: false,
            })
            .collect())
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        Err(TransportError::Protocol(format!(
            "unexpected metadata call for {remote_path}"
        )))
    }

    fn download(
        &self,
        _remote_path: &str,
        dest: &Path,
        _options: &DownloadOptions,
    ) -> Result<DownloadOutcome, TransportError> {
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

struct SpecsFixture {
    _dir: TempDir,
    app: RoleApp,
    archive_dir: PathBuf,
    catalog_path: PathBuf,
}

impl SpecsFixture {
    fn new() -> Self {
        Self::with_transport(None)
    }

    fn with_transport(transport: Option<Arc<dyn RemoteTransport>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let state_dir = root.join("state");
        let archive_dir = write_archive(&root.join("archive"));
        let catalog_path = root.join("catalog.json");
        write_catalog(&catalog_path);
        let secret_path = root.join("operator.token");
        fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write secret");
        let public_socket = root.join("run/public.sock");
        let internal_socket = root.join("run/internal.sock");
        let toml = format!(
            r#"role = "specs"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
cookie_name = "glue_session"
"#,
            state_dir.display(),
            public_socket.display(),
            internal_socket.display(),
            secret_path.display()
        );
        let config = Config::from_toml_str(&toml).expect("valid specs fixture config");
        let settings = SpecsSettings {
            state_dir: state_dir.clone(),
            archive_dir: archive_dir.clone(),
            catalog_path: catalog_path.clone(),
            scan_interval: 60.0,
            watcher_enabled: false,
            fetch_enabled: false,
            major_versions: Vec::new(),
            fetch_timeout: Duration::from_secs(3600),
            archive_root: DEFAULT_REMOTE_ARCHIVE_ROOT.to_owned(),
            pdf_root: DEFAULT_REMOTE_PDF_ROOT.to_owned(),
            transport_base_url: DEFAULT_TRANSPORT_BASE_URL.to_owned(),
            seed_catalog_on_startup: false,
            log_level: None,
        };
        let runtime =
            SpecsRuntime::from_settings(settings, transport, None).expect("specs runtime");
        let app = build_role_app_with_specs(config, Some(runtime)).expect("build specs app");
        Self {
            _dir: dir,
            app,
            archive_dir,
            catalog_path,
        }
    }

    fn router(&self) -> Router {
        self.app.public.clone().expect("Specs public router")
    }

    fn internal_router(&self) -> Router {
        self.app.internal.clone()
    }

    fn runtime(&self) -> Arc<SpecsRuntime> {
        self.app
            .state
            .specs_runtime()
            .expect("Specs runtime present")
            .clone()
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

fn post_json_with(
    path: &str,
    body: &str,
    jar: Option<&CookieJar>,
    csrf_header: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = jar.and_then(CookieJar::header_value) {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(csrf) = csrf_header {
        builder = builder.header("x-csrf-token", csrf);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("POST request")
}

fn post_json(path: &str, body: Value) -> Request<Body> {
    post_json_with(path, &body.to_string(), None, None)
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
        .expect("POST form")
}

fn get_with_jar(path: &str, jar: &CookieJar) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(cookie) = jar.header_value() {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder.body(Body::empty()).expect("GET with jar")
}

#[derive(Default)]
struct CookieJar {
    values: BTreeMap<String, String>,
}

impl CookieJar {
    fn absorb_headers(&mut self, headers: &HeaderMap) {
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

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf hidden field") + marker.len();
    let end = start + html[start..].find('"').expect("csrf value end");
    html[start..end].to_owned()
}

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("JSON body")
}

async fn login_operator(router: &Router, jar: &mut CookieJar) -> String {
    let (status, headers, body) = send(router, get("/login")).await;
    assert_eq!(status, StatusCode::OK);
    jar.absorb_headers(&headers);
    let csrf = extract_csrf(&String::from_utf8(body).expect("login html"));
    let request = post_form_with_jar(
        "/login",
        &format!("token={OPERATOR_TOKEN}&_csrf={csrf}"),
        jar,
    );
    let (status, headers, _) = send(router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb_headers(&headers);
    let (status, _, body) = send(router, get_with_jar("/", jar)).await;
    assert_eq!(status, StatusCode::OK);
    extract_csrf(&String::from_utf8(body).expect("authenticated home html"))
}

async fn poll_fetch_status(router: &Router, deadline: Instant) -> Value {
    loop {
        let (status, _, body) = send(router, get("/api/fetch/status")).await;
        assert_eq!(status, StatusCode::OK);
        let fetch = body_json(&body);
        if fetch["status"] != "running" {
            return fetch;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fetch status: {fetch}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn post_fetch_until_accepted(
    router: &Router,
    payload: &str,
    jar: &CookieJar,
    csrf_header: Option<&str>,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let request = post_json_with("/api/fetch", payload, Some(jar), csrf_header);
        let (status, _, body) = send(router, request).await;
        if status == StatusCode::ACCEPTED {
            return body_json(&body);
        }
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "unexpected fetch response {status}: {}",
            String::from_utf8_lossy(&body)
        );
        assert!(Instant::now() < deadline, "fetch resource stayed busy");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn search_and_specs_aliases_parse_legacy_parameters() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();

    let (status, headers, body) = send(&router, get("/api/search?q=33.328")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json")));
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    let result = body_json(&body);
    assert_eq!(result["query"], "33.328");
    assert_eq!(result["count"], 3);
    assert_eq!(result["total"], 8);
    assert_eq!(result["latest_only"], false);
    assert!(result["release"].is_null());
    assert_eq!(result["specs"].as_array().expect("specs array").len(), 3);
    for spec in result["specs"].as_array().expect("specs array") {
        for key in [
            "filename",
            "format",
            "fallback",
            "doc_key",
            "doc_number",
            "doc_type",
            "title",
            "display_title",
            "release",
            "release_label",
            "version",
            "version_label",
            "version_code",
            "series",
            "latest",
            "duplicate",
            "size",
            "mtime",
            "url",
        ] {
            assert!(spec.get(key).is_some(), "spec missing `{key}`: {spec}");
        }
        assert!(spec["url"]
            .as_str()
            .expect("url string")
            .starts_with("/static/"));
    }
    let search_status = &result["status"];
    assert_eq!(search_status["count"], 8);
    assert_eq!(search_status["pdf_count"], 6);
    assert_eq!(search_status["docx_count"], 2);
    assert_eq!(search_status["spec_count"], 3);
    assert_eq!(search_status["releases"], json!([17, 18, 19]));
    assert_eq!(search_status["catalog"]["count"], 3);
    assert_eq!(search_status["catalog"]["source"], "test");
    assert!(search_status["last_scan"].is_string());
    assert!(search_status["last_error"].is_null());

    let (_, _, specs_body) = send(&router, get("/api/specs?q=33.328")).await;
    assert_eq!(body_json(&specs_body), result);

    let (_, _, fallback_body) = send(&router, get("/api/search?search_input=33.328")).await;
    assert_eq!(body_json(&fallback_body), result);

    // `q` is present but empty, so the legacy fallback is not used.
    let (_, _, empty_q_body) = send(&router, get("/api/search?q=&search_input=33.328")).await;
    let empty_q = body_json(&empty_q_body);
    assert_eq!(empty_q["query"], "");
    assert_eq!(empty_q["count"], 8);

    for (token, expected_count) in [
        ("1", 1),
        ("true", 1),
        ("TRUE", 1),
        ("yes", 1),
        ("on", 1),
        ("  On  ", 1),
        ("0", 3),
        ("false", 3),
        ("no", 3),
        ("off", 3),
        ("2", 3),
        ("", 3),
    ] {
        let path = format!("/api/search?q=33.328&latest={}", token.replace(' ', "%20"));
        let (_, _, body) = send(&router, get(&path)).await;
        let value = body_json(&body);
        assert_eq!(value["count"], expected_count, "latest token {token:?}");
        assert_eq!(value["latest_only"], expected_count == 1, "{token:?}");
    }
    let (_, _, latest_body) = send(&router, get("/api/search?q=33.328&latest=1")).await;
    let latest = body_json(&latest_body);
    assert_eq!(latest["specs"][0]["filename"], "33328-j00.docx");
    assert_eq!(latest["specs"][0]["latest"], true);

    for release in ["all", "ALL", "", "bogus"] {
        let (_, _, body) = send(
            &router,
            get(&format!("/api/search?q=33.328&release={release}")),
        )
        .await;
        let value = body_json(&body);
        assert!(value["release"].is_null(), "release {release:?}");
        assert_eq!(value["count"], 3, "release {release:?}");
    }
    let (_, _, release_body) = send(&router, get("/api/search?q=33.328&release=17")).await;
    let release = body_json(&release_body);
    assert_eq!(release["release"], 17);
    assert_eq!(release["count"], 1);
    assert_eq!(release["specs"][0]["filename"], "33328-h10.pdf");
    let (_, _, missing_release) = send(&router, get("/api/search?q=33.328&release=99")).await;
    let missing_release = body_json(&missing_release);
    assert_eq!(missing_release["release"], 99);
    assert_eq!(missing_release["count"], 0);

    let post = json!({"search_term": "33.328", "latest": "yes"});
    let (status, _, body) = send(
        &router,
        post_json_with("/api/search", &post.to_string(), None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let post_result = body_json(&body);
    assert_eq!(post_result["query"], "33.328");
    assert_eq!(post_result["latest_only"], true);
    assert!(post_result["release"].is_null());
    assert_eq!(post_result["count"], 1);
    assert_eq!(post_result["specs"][0]["filename"], "33328-j00.docx");
    let (_, _, specs_post_body) = send(
        &router,
        post_json_with("/api/specs", &post.to_string(), None, None),
    )
    .await;
    assert_eq!(body_json(&specs_post_body), post_result);

    let post_release = json!({"search_term": "33.328", "latest": "no", "release": 17});
    let (_, _, body) = send(
        &router,
        post_json_with("/api/search", &post_release.to_string(), None, None),
    )
    .await;
    let post_release = body_json(&body);
    assert_eq!(post_release["latest_only"], false);
    assert_eq!(post_release["release"], 17);
    assert_eq!(post_release["count"], 1);
    assert_eq!(post_release["specs"][0]["filename"], "33328-h10.pdf");

    let priority = json!({
        "query": "33.328",
        "search_term": "Fallback document",
        "latest_only": false,
        "latest": true,
        "release": "not-a-number"
    });
    let (_, _, priority_body) = send(
        &router,
        post_json_with("/api/search", &priority.to_string(), None, None),
    )
    .await;
    let priority = body_json(&priority_body);
    assert_eq!(priority["query"], "33.328");
    assert_eq!(priority["latest_only"], false);
    assert!(priority["release"].is_null());
    assert_eq!(priority["count"], 3);

    let only_latest = json!({"query": "33.328", "latest_only": true, "latest": false});
    let (_, _, only_latest_body) = send(
        &router,
        post_json_with("/api/search", &only_latest.to_string(), None, None),
    )
    .await;
    assert_eq!(body_json(&only_latest_body)["count"], 1);

    for raw in ["not json", "[]", "42", ""] {
        let (status, _, body) = send(&router, post_json_with("/api/search", raw, None, None)).await;
        assert_eq!(status, StatusCode::OK, "raw body {raw:?}");
        let value = body_json(&body);
        assert_eq!(value["query"], "", "raw body {raw:?}");
        assert_eq!(value["count"], 8, "raw body {raw:?}");
    }

    let long = format!("  {}  ", "é".repeat(205));
    let (_, _, body) = send(
        &router,
        post_json_with(
            "/api/search",
            &json!({"query": long}).to_string(),
            None,
            None,
        ),
    )
    .await;
    let truncated = body_json(&body);
    let query = truncated["query"].as_str().expect("query string");
    assert_eq!(query.chars().count(), 200);
    assert!(query.chars().all(|ch| ch == 'é'));
}

#[tokio::test]
async fn filter_aliases_match_legacy_map_shape() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();

    let (status, _, body) = send(&router, get("/filter?search_input=33.328")).await;
    assert_eq!(status, StatusCode::OK);
    let map = body_json(&body);
    let object = map.as_object().expect("filter object");
    let expected_keys: std::collections::BTreeSet<&str> =
        ["33328-h10.pdf", "33328-i00.pdf", "33328-j00.docx"]
            .into_iter()
            .collect();
    let actual_keys: std::collections::BTreeSet<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(actual_keys, expected_keys);
    for value in object.values() {
        assert_eq!(value, "IP Multimedia Subsystem (IMS) media plane security");
    }

    // GET only reads `search_input`; `q` is ignored and the empty query
    // returns the whole index map.
    let (_, _, ignored_q_body) = send(&router, get("/filter?q=33.328")).await;
    let ignored_q = body_json(&ignored_q_body);
    assert_eq!(ignored_q.as_object().expect("object").len(), 8);
    assert_eq!(ignored_q["misc.pdf"], "misc.pdf");
    assert_eq!(ignored_q["33115-h00.doc"], "Fallback document title");

    let request = post_json("/filter", json!({"search_term": "33.328"}));
    let (_, _, post_body) = send(&router, request).await;
    let post_map = body_json(&post_body);
    assert_eq!(
        post_map
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        expected_keys.iter().map(|key| (*key).to_owned()).collect()
    );

    // POST missing/non-object JSON falls back to query `search_input`.
    for raw in [
        r#"{"other":1}"#.to_owned(),
        "[\"33.328\"]".to_owned(),
        "not json".to_owned(),
        "".to_owned(),
    ] {
        let request = post_json_with("/filter?search_input=33.328", &raw, None, None);
        let (status, _, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "raw {raw:?}");
        let value = body_json(&body);
        assert_eq!(value.as_object().expect("object").len(), 3, "raw {raw:?}");
    }

    // Present empty `search_term` suppresses the query fallback.
    let request = post_json_with(
        "/filter?search_input=33.328",
        r#"{"search_term":""}"#,
        None,
        None,
    );
    let (_, _, body) = send(&router, request).await;
    assert_eq!(body_json(&body).as_object().expect("object").len(), 8);

    // `query` is not a legacy `/filter` key.
    let request = post_json("/filter", json!({"query": "33.328"}));
    let (_, _, body) = send(&router, request).await;
    assert_eq!(body_json(&body).as_object().expect("object").len(), 8);
}

#[tokio::test]
async fn status_and_health_shapes_ok_catalog_error_and_degraded_archive() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();

    let (status, _, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = body_json(&body);
    assert_eq!(manifest["count"], 8);
    assert_eq!(manifest["pdf_count"], 6);
    assert_eq!(manifest["docx_count"], 2);
    assert_eq!(manifest["spec_count"], 3);
    assert_eq!(manifest["releases"], json!([17, 18, 19]));
    assert_eq!(manifest["series"], json!(["33"]));
    assert_eq!(manifest["last_error"], Value::Null);
    assert!(manifest["last_scan"].is_string());
    assert!(manifest["last_scan_epoch"].is_number());
    assert_eq!(manifest["scanning"], false);
    assert_eq!(manifest["revision"], 1);
    assert_eq!(
        manifest["static_dir"],
        fixture.archive_dir.display().to_string()
    );
    assert_eq!(manifest["catalog"]["count"], 3);
    assert_eq!(manifest["catalog"]["source"], "test");
    assert!(manifest["catalog"]["error"].is_null());

    assert_eq!(manifest["name"], "Spec Butler");
    assert_eq!(manifest["role"], "specs");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        manifest["health"],
        json!({"ok": true, "detail": "Index is healthy"})
    );
    assert_eq!(manifest["data"]["updated_at"], manifest["last_scan"]);
    assert_eq!(
        manifest["data"]["counts"],
        json!({"pdfs": 6, "docx": 2, "specs": 3, "releases": 3})
    );
    assert_eq!(manifest["capabilities"], json!([]));
    assert_eq!(
        manifest["links"],
        json!({
            "home": "/",
            "search": "/api/search",
            "health": "/healthz",
            "status": "/api/status"
        })
    );

    let internal_router = fixture.internal_router();
    let (status, _, body) = send(&internal_router, get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let internal = body_json(&body);
    assert_eq!(internal["name"], "Spec Butler");
    assert_eq!(internal["role"], "specs");
    assert_eq!(internal["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(internal["health"]["ok"], true);
    assert_eq!(internal["health"]["detail"], "Index is healthy");
    assert_eq!(internal["data"]["updated_at"], manifest["last_scan"]);
    assert_eq!(internal["data"]["counts"], manifest["data"]["counts"]);
    assert_eq!(internal["capabilities"], json!([]));
    assert_eq!(
        internal["links"],
        json!({"home": "/", "health": "/healthz", "status": "/api/status"})
    );

    let (status, _, body) = send(&router, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let health = body_json(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "specs");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["count"], 8);
    assert_eq!(health["revision"], 1);

    let (status, _, body) = send(&internal_router, get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_health = body_json(&body);
    assert_eq!(
        internal_health,
        json!({
            "status": "ok",
            "role": "specs",
            "version": env!("CARGO_PKG_VERSION")
        })
    );

    // A malformed catalog records catalog.error but never degrades health.
    fs::write(&fixture.catalog_path, "{not json").expect("write malformed catalog");
    fixture.runtime().index().scan();
    let (_, _, body) = send(&router, get("/api/status")).await;
    let catalog_error = body_json(&body);
    assert_eq!(catalog_error["health"]["ok"], true);
    assert!(catalog_error["catalog"]["error"].as_str().is_some());
    assert_eq!(catalog_error["last_error"], Value::Null);
    let (_, _, body) = send(&router, get("/healthz")).await;
    assert_eq!(body_json(&body)["status"], "ok");

    // Archive failure keeps the previous snapshot and degrades health with
    // HTTP 200 on both status and health endpoints.
    let degraded = SpecsFixture::new();
    let degraded_router = degraded.router();
    let degraded_internal = degraded.internal_router();
    fs::remove_dir_all(&degraded.archive_dir).expect("remove archive dir");
    degraded.runtime().index().scan();
    let (status, _, body) = send(&degraded_router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let degraded_status = body_json(&body);
    let last_error = degraded_status["last_error"]
        .as_str()
        .expect("last_error string");
    assert!(last_error.contains("ArchiveError::ReadDir"), "{last_error}");
    assert_eq!(degraded_status["health"]["ok"], false);
    assert_eq!(degraded_status["health"]["detail"], last_error);
    assert_eq!(degraded_status["count"], 8);

    let (status, _, body) = send(&degraded_internal, get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_degraded = body_json(&body);
    assert_eq!(internal_degraded["health"]["ok"], false);
    assert_eq!(internal_degraded["health"]["detail"], last_error);

    let (status, _, body) = send(&degraded_router, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let degraded_health = body_json(&body);
    assert_eq!(degraded_health["status"], "degraded");
    assert_eq!(degraded_health["role"], "specs");
    assert_eq!(degraded_health["count"], 8);
}

#[tokio::test]
async fn fetch_auth_csrf_validation_and_capabilities() {
    let fixture = SpecsFixture::with_transport(Some(FakeTransport::empty()));
    let router = fixture.router();
    let mut jar = CookieJar::default();

    // Read status shows the fetch capability in both legacy and manifest shapes.
    let (_, _, body) = send(&router, get("/api/status")).await;
    let manifest = body_json(&body);
    assert_eq!(
        manifest["capabilities"],
        json!([{
            "id": "fetch_documents",
            "label": "Fetch documents",
            "method": "POST",
            "path": "/api/fetch",
            "input": "documents"
        }])
    );
    let internal = fixture.internal_router();
    let (_, _, body) = send(&internal, get("/internal/v1/status")).await;
    assert_eq!(body_json(&body)["capabilities"], json!(["fetch_documents"]));

    // Unauthenticated requests are 401; authenticated requests without or with
    // a wrong CSRF token are 403.
    let request = post_json("/api/fetch", json!({"documents": "33.328"}));
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(&body),
        json!({"error": "operator authentication required"})
    );

    let csrf = login_operator(&router, &mut jar).await;

    let request = post_json_with("/api/fetch", r#"{"documents":"33.328"}"#, Some(&jar), None);
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(&body),
        json!({"error": "invalid or missing CSRF token"})
    );
    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.328"}"#,
        Some(&jar),
        Some("wrong-csrf"),
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(&body),
        json!({"error": "invalid or missing CSRF token"})
    );

    // Read fetch status requires no auth and exposes the exact legacy keys.
    let (status, _, body) = send(&router, get("/api/fetch/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body_json(&body),
        json!({
            "status": "idle",
            "documents": [],
            "started": null,
            "finished": null,
            "output": "",
            "error": null
        })
    );

    // Input validation errors.
    for (payload, expected) in [
        (
            "{}".to_owned(),
            "documents must be a list or comma-separated string",
        ),
        (
            r#"{"documents":123}"#.to_owned(),
            "documents must be a list or comma-separated string",
        ),
        (
            r#"{"documents":""}"#.to_owned(),
            "no document numbers given",
        ),
        (
            r#"{"documents":" , "}"#.to_owned(),
            "no document numbers given",
        ),
        (
            r#"{"documents":["   ",""]}"#.to_owned(),
            "no document numbers given",
        ),
        (
            r#"{"documents":"24.04U"}"#.to_owned(),
            "invalid document number(s): 24.04U",
        ),
        (
            r#"{"documents":["33.328","bad; rm"]}"#.to_owned(),
            "invalid document number(s): bad; rm",
        ),
        (
            "not json".to_owned(),
            "documents must be a list or comma-separated string",
        ),
        (
            "[1]".to_owned(),
            "documents must be a list or comma-separated string",
        ),
    ] {
        let request = post_json_with("/api/fetch", &payload, Some(&jar), Some(&csrf));
        let (status, _, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "payload {payload}");
        assert_eq!(body_json(&body), json!({"error": expected}), "{payload}");
    }
    let (_, _, body) = send(&router, get("/api/fetch/status")).await;
    assert_eq!(body_json(&body)["status"], "idle");

    // Successful fetch with sorted documents, polling to completion.
    let accepted = post_fetch_until_accepted(
        &router,
        r#"{"documents":"33.117, 33.116"}"#,
        &jar,
        Some(&csrf),
    )
    .await;
    assert_eq!(accepted["documents"], json!(["33.116", "33.117"]));
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["error"], Value::Null);
    assert_eq!(finished["documents"], json!(["33.116", "33.117"]));
    assert!(finished["started"].is_string());
    assert!(finished["finished"].is_string());
    assert!(finished["output"].is_string());

    // JSON `_csrf` field is accepted without the header, as is `document`
    // (singular) and array input.
    let body_with_csrf = json!({
        "documents": "33.117",
        "_csrf": csrf
    });
    post_fetch_until_accepted(&router, &body_with_csrf.to_string(), &jar, None).await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["documents"], json!(["33.117"]));

    post_fetch_until_accepted(
        &router,
        r#"{"document":[" 33.116 ","33.117"]}"#,
        &jar,
        Some(&csrf),
    )
    .await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["documents"], json!(["33.116", "33.117"]));

    // Logout requires CSRF, clears the session and re-locks fetch.
    let request = post_form_with_jar("/logout", "", &jar);
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let request = post_form_with_jar("/logout", &format!("_csrf={csrf}"), &jar);
    let (status, headers, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    jar.absorb_headers(&headers);
    assert!(jar.get("glue_session").is_none());
    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.117"}"#,
        Some(&jar),
        Some(&csrf),
    );
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn fetch_without_downloader_returns_legacy_503() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();
    let mut jar = CookieJar::default();
    let csrf = login_operator(&router, &mut jar).await;
    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.328"}"#,
        Some(&jar),
        Some(&csrf),
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_json(&body),
        json!({"error": "no downloader configured (set SPEC_DOWNLOADER)"})
    );
}

#[tokio::test]
async fn fetch_busy_returns_legacy_409_and_recovers() {
    let gate = BlockGate::new();
    let transport = FakeTransport::blocking("/ftp/Specs/PDF", Arc::clone(&gate));
    let fixture = SpecsFixture::with_transport(Some(transport));
    let router = fixture.router();
    let mut jar = CookieJar::default();
    let csrf = login_operator(&router, &mut jar).await;

    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.117"}"#,
        Some(&jar),
        Some(&csrf),
    );
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        gate.wait_entered(Duration::from_secs(5)),
        "background fetch did not reach the fake transport"
    );

    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.116"}"#,
        Some(&jar),
        Some(&csrf),
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let busy = body_json(&body);
    for key in [
        "status",
        "documents",
        "started",
        "finished",
        "output",
        "error",
    ] {
        assert!(busy.get(key).is_some(), "busy body missing {key}: {busy}");
    }
    assert_eq!(busy["status"], "running");
    assert_eq!(busy["documents"], json!(["33.117"]));
    // Legacy 409 quirk preserved: the fetch status dict overwrites the busy
    // message in `error`, so a running fetch reports null here.
    assert_eq!(busy["error"], Value::Null);

    gate.release();
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["documents"], json!(["33.117"]));

    // The runner releases the single-run resource just after the terminal
    // status row is persisted, so retry briefly on 409.
    post_fetch_until_accepted(&router, r#"{"documents":"33.116"}"#, &jar, Some(&csrf)).await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert_eq!(finished["documents"], json!(["33.116"]));
    let runtime = fixture.runtime();
    let history = runtime
        .operations()
        .fetch_history(10)
        .expect("fetch history");
    assert_eq!(history.len(), 2);
    assert_eq!(runtime.operations().fetch_status().status, FetchState::Ok);
}

#[tokio::test]
async fn home_ssr_search_filters_badges_and_escaping() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();

    let (status, _, body) = send(&router, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("3GPP Spec Butler"));
    assert!(html.contains("class=\"skip-link\" href=\"#main\""));
    assert!(html.contains("main id=\"main\""));
    assert!(html.contains("aria-current=\"page\""));
    assert!(html.contains("/static/app.css"));
    assert!(html.contains("/static/app.js"));
    assert!(html.contains(
        "<img class=\"page-title-icon\" src=\"/static/logos/spec-butler.svg\" alt=\"\" width=\"32\" height=\"32\">"
    ));
    assert!(html.contains(
        "<link rel=\"icon\" type=\"image/svg+xml\" href=\"/static/logos/spec-butler.svg\">"
    ));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(html.contains("method=\"get\" action=\"/\""));
    assert!(html.contains("name=\"q\""));
    assert!(html.contains("name=\"release\""));
    assert!(html.contains("name=\"latest\""));
    assert!(html.contains("8 documents"));
    assert!(html.contains("6 PDF"));
    assert!(html.contains("3 specs"));
    assert!(html.contains("3 releases"));
    assert!(html.contains("3 titles"));
    assert!(html.contains("Document fetching is not configured."));
    assert!(html.contains("Operator login"));
    assert!(html.contains("/static/33328-h10.pdf"));
    assert!(html.contains("/static/33328-j00.docx"));
    assert!(html.contains("misc.pdf"));

    let (_, _, body) = send(&router, get("/?q=33.328")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("3 shown · 8 indexed"));
    assert!(html.contains("value=\"33.328\""));
    assert!(html.contains("/static/33328-h10.pdf"));
    assert!(html.contains("/static/33328-i00.pdf"));
    assert!(html.contains("/static/33328-j00.docx"));
    assert!(html.contains("docx fallback"));
    assert!(html.contains("latest"));
    assert!(!html.contains("/static/33116-h00.pdf"));

    let (_, _, body) = send(&router, get("/?q=33.328&latest=1")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("1 shown · 8 indexed"));
    assert!(html.contains("name=\"latest\" value=\"1\" checked"));
    assert!(html.contains("/static/33328-j00.docx"));
    assert!(!html.contains("/static/33328-h10.pdf"));

    let (_, _, body) = send(&router, get("/?q=33.328&release=17")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("1 shown · 8 indexed"));
    assert!(html.contains("value=\"17\" selected"));
    assert!(html.contains("/static/33328-h10.pdf"));
    assert!(!html.contains("/static/33328-j00.docx"));

    let (_, _, body) = send(&router, get("/?q=33.116")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("/static/33116-h00.pdf"));
    assert!(html.contains("/static/33116-h00%20%281%29.pdf"));
    assert!(html.contains("duplicate"));

    let (_, _, body) = send(&router, get("/?q=Fallback%20document")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("/static/33115-h00.doc"));
    assert!(html.contains("docx fallback"));

    let (_, _, body) = send(&router, get("/?q=nevermatchzzz")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("No specifications match"));
    assert!(!html.contains("<table"));

    let (_, _, body) = send(&router, get("/?q=%3Cscript%3Ealert(1)%3C%2Fscript%3E")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    // Fetch-enabled fixtures show the capability note; logged-in operators
    // also see the logout form inherited from the shared shell.
    let enabled = SpecsFixture::with_transport(Some(FakeTransport::empty()));
    let enabled_router = enabled.router();
    let (_, _, body) = send(&enabled_router, get("/")).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("Document fetching is configured"));
    let mut jar = CookieJar::default();
    login_operator(&enabled_router, &mut jar).await;
    let (_, _, body) = send(&enabled_router, get_with_jar("/", &jar)).await;
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("action=\"/logout\""));
    assert!(html.contains(">operator<"));
}

#[tokio::test]
async fn static_archive_serving_security_assets_and_symlink_escape() {
    let fixture = SpecsFixture::new();
    let router = fixture.router();

    let secret_path = fixture
        .archive_dir
        .parent()
        .expect("fixture root")
        .join("secret.txt");
    fs::write(&secret_path, b"TOP-SECRET-OUTSIDE-ARCHIVE").expect("write outside secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&secret_path, fixture.archive_dir.join("escape.pdf"))
            .expect("create escaping symlink");
        symlink(
            fixture.archive_dir.parent().expect("fixture root"),
            fixture.archive_dir.join("escape-dir"),
        )
        .expect("create escaping dir symlink");
    }

    let cases: [(&str, &str, &[u8]); 4] = [
        ("/static/33328-h10.pdf", "application/pdf", PDF_H10),
        (
            "/static/33328-j00.docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            DOCX_J00,
        ),
        ("/static/33115-h00.doc", "application/msword", DOC_33115),
        ("/static/odd%20name.pdf", "application/pdf", PDF_ODD),
    ];
    for (path, content_type, expected) in cases {
        let (status, headers, body) = send(&router, get(path)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(content_type),
            "{path}"
        );
        assert_eq!(
            headers
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(expected.len().to_string().as_str()),
            "{path}"
        );
        assert_eq!(body, expected, "{path}");
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            headers
                .get("x-frame-options")
                .and_then(|value| value.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            headers
                .get("referrer-policy")
                .and_then(|value| value.to_str().ok()),
            Some("same-origin")
        );
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|value| value.to_str().ok()),
            Some("default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'")
        );
    }

    let web_dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist");
    let expected_css = fs::read(web_dist.join("app.css")).expect("app.css");
    let expected_js = fs::read(web_dist.join("app.js")).expect("app.js");
    let (status, headers, body) = send(&router, get("/static/app.css")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(body, expected_css);
    let (status, headers, body) = send(&router, get("/static/app.js")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(body, expected_js);

    let (status, headers, body) = send(&router, get("/static/logos/spec-butler.svg")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/svg+xml")
    );
    assert!(String::from_utf8(body).unwrap().contains("<svg"));
    let (status, _, _) = send(&router, get("/static/logos/missing.svg")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let rejected = [
        "/static/missing.pdf",
        "/static/nested",
        "/static/nested/",
        "/static/../secret.txt",
        "/static/..%2f..%2fsecret.txt",
        "/static/%2e%2e/%2e%2e/secret.txt",
        "/static/%2Fetc%2Fpasswd",
        "/static/%00.pdf",
        "/static/%ZZ",
        "/static/escape.pdf",
        "/static/escape-dir/secret.txt",
    ];
    for path in rejected {
        let (status, _, body) = send(&router, get(path)).await;
        assert!(
            status == StatusCode::NOT_FOUND || status == StatusCode::BAD_REQUEST,
            "{path} unexpectedly returned {status}"
        );
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("TOP-SECRET-OUTSIDE-ARCHIVE"),
            "{path} leaked outside secret: {text}"
        );
    }
}

#[tokio::test]
async fn default_runtime_assembly_seeds_catalog_and_serves_status() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let state_dir = root.join("state");
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write secret");
    let public_socket = root.join("run/public.sock");
    let internal_socket = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "specs"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
cookie_name = "glue_session"
"#,
        state_dir.display(),
        public_socket.display(),
        internal_socket.display(),
        secret_path.display()
    );
    let config = Config::from_toml_str(&toml).expect("valid config");
    let app = build_role_app(config).expect("build specs app with default runtime");
    assert!(app.state.specs_runtime().is_some());
    let router = app.public.clone().expect("Specs public router");

    let (status, _, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = body_json(&body);
    assert_eq!(manifest["name"], "Spec Butler");
    assert_eq!(manifest["role"], "specs");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["health"]["ok"], true);
    assert!(manifest["data"]["updated_at"].is_string());
    assert!(manifest["data"]["counts"].is_object());
    assert_eq!(manifest["count"], 0);
    assert_eq!(manifest["pdf_count"], 0);
    assert!(manifest["catalog"]["count"].as_u64().unwrap_or(0) > 0);
    assert!(state_dir.join("catalog.json").is_file());

    let (status, _, body) = send(&router, get("/api/search?q=33.328")).await;
    assert_eq!(status, StatusCode::OK);
    let search = body_json(&body);
    assert_eq!(search["query"], "33.328");
    assert_eq!(search["count"], 0);
    assert_eq!(search["total"], 0);

    let (status, _, body) = send(&router, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let health = body_json(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "specs");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["count"], 0);

    let (status, _, body) = send(&router, get("/")).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).expect("html");
    assert!(html.contains("3GPP Spec Butler"));
    assert!(html.contains("No specifications are indexed yet."));

    drop(router);
    drop(app);
}

async fn latest_operation_params(fixture: &SpecsFixture) -> Value {
    let operations = fixture
        .runtime()
        .operations()
        .list_operations(20)
        .expect("list operations");
    let operation = operations.first().expect("operation row");
    serde_json::from_str(
        operation
            .params_json
            .as_deref()
            .expect("operation params_json"),
    )
    .expect("valid params JSON")
}

#[tokio::test]
async fn fetch_accepts_optional_flag_overrides_and_rejects_bad_flag_types() {
    let transport = FakeTransport::empty();
    let fixture =
        SpecsFixture::with_transport(Some(Arc::clone(&transport) as Arc<dyn RemoteTransport>));
    let router = fixture.router();
    let mut jar = CookieJar::default();
    let csrf = login_operator(&router, &mut jar).await;

    // Absent flags keep configured defaults: purge=true, others false.
    post_fetch_until_accepted(&router, r#"{"documents":"33.117"}"#, &jar, Some(&csrf)).await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    let params = latest_operation_params(&fixture).await;
    assert_eq!(params["documents"], json!(["33.117"]));
    assert_eq!(params["purge"], true);
    assert_eq!(params["prefer_pdf"], false);
    assert_eq!(params["force"], false);
    assert_eq!(params["dry_run"], false);

    // Explicit booleans override config; null keeps default; unknown fields
    // are ignored for legacy compatibility. Dry-run makes no transport calls.
    let calls_before = transport.calls.lock().expect("calls lock").len();
    post_fetch_until_accepted(
        &router,
        r#"{"documents":"33.116","purge":null,"prefer_pdf":true,"force":false,"dry_run":true,"extra":1}"#,
        &jar,
        Some(&csrf),
    )
    .await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    assert!(finished["output"]
        .as_str()
        .is_some_and(|output| output.contains("Dry run")));
    assert_eq!(
        transport.calls.lock().expect("calls lock").len(),
        calls_before
    );
    let params = latest_operation_params(&fixture).await;
    assert_eq!(params["documents"], json!(["33.116"]));
    assert_eq!(params["purge"], true);
    assert_eq!(params["prefer_pdf"], true);
    assert_eq!(params["force"], false);
    assert_eq!(params["dry_run"], true);

    // Truthy/falsy strings and numbers map through the legacy helper rules.
    post_fetch_until_accepted(
        &router,
        r#"{"documents":"33.117","purge":"no","prefer_pdf":"yes","force":1,"dry_run":0}"#,
        &jar,
        Some(&csrf),
    )
    .await;
    let finished = poll_fetch_status(&router, Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(finished["status"], "ok");
    let params = latest_operation_params(&fixture).await;
    assert_eq!(params["purge"], false);
    assert_eq!(params["prefer_pdf"], true);
    assert_eq!(params["force"], true);
    assert_eq!(params["dry_run"], false);

    // Invalid flag JSON types are rejected with a single legacy error key.
    for flag in ["purge", "prefer_pdf", "force", "dry_run"] {
        for invalid in ["[]", "{}"] {
            let payload = format!(r#"{{"documents":"33.117","{flag}":{invalid}}}"#);
            let request = post_json_with("/api/fetch", &payload, Some(&jar), Some(&csrf));
            let (status, _, body) = send(&router, request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
            assert_eq!(
                body_json(&body),
                json!({"error": format!("invalid flag {flag}")}),
                "{payload}"
            );
        }
    }

    // Legacy documents validation and auth/CSRF still apply with flags present.
    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":123,"dry_run":true}"#,
        Some(&jar),
        Some(&csrf),
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(&body),
        json!({"error": "documents must be a list or comma-separated string"})
    );

    let request = post_json("/api/fetch", json!({"documents":"33.117","dry_run":true}));
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let request = post_json_with(
        "/api/fetch",
        r#"{"documents":"33.117","dry_run":true}"#,
        Some(&jar),
        None,
    );
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
