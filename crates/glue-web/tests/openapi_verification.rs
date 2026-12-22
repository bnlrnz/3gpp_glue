//! Offline cross-role OpenAPI verification (S7-25): structural validation of
//! the public SA3 and Mirko session OpenAPI 3.0.3 documents, route/path
//! consistency, gateway prefix resolution and SA3 MCP tool/metadata alignment.
//!
//! All fixtures are temporary synthetic role configs/folders; no network,
//! real services or real state are touched.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_meetings::folder::MeetingFolder;
use glue_sa3::mcp::{sa3_tool_definitions, McpServer, Sa3ToolBackend, SA3_TOOL_NAMES};
use glue_web::openapi;
use glue_web::{build_role_app, RoleApp};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const SA3_OPERATOR_TOKEN: &str = "s7-25-sa3-openapi-verification-token";
const SESSION_OPERATOR_TOKEN: &str = "s7-25-session-openapi-verification-token";

fn session_meeting_config(source_root: &Path) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#900",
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

struct VerificationFixture {
    _dir: TempDir,
    root: PathBuf,
    app: RoleApp,
}

fn build_sa3_app() -> VerificationFixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let state_dir = root.join("state");
    let secret = root.join("operator.token");
    fs::create_dir_all(&root).expect("role root");
    fs::write(&secret, format!("{SA3_OPERATOR_TOKEN}\n")).expect("write operator token");
    let toml = format!(
        r#"role = "sa3"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[sa3]
my_company = "BSI"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
cookie_name = "glue_session"
"#,
        state_dir.display(),
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        secret.display(),
    );
    let config = Config::from_toml_str(&toml).expect("valid SA3 config");
    let app = build_role_app(config).expect("build SA3 app");
    VerificationFixture {
        _dir: dir,
        root,
        app,
    }
}

fn build_session_app(prefix: &str) -> VerificationFixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let source_root = root.join("source");
    fs::create_dir_all(&source_root).expect("create source dir");
    let folder_root = root.join("folder");
    MeetingFolder::create(&folder_root, session_meeting_config(&source_root))
        .expect("create portable meeting folder");
    let secret = root.join("operator.token");
    fs::write(&secret, format!("{SESSION_OPERATOR_TOKEN}\n")).expect("write operator token");
    let internal_socket = root.join("run/internal.sock");
    let toml = format!(
        "role = \"session\"\nstate_dir = \"{}\"\ninternal_listener = \"{}\"\n\n[meetings]\nsession_id = \"SA3#900\"\nsession_prefix = \"{prefix}\"\n\n[auth]\noperator_credential = {{ file = \"{}\" }}\nsecure_cookie = false\ncookie_name = \"glue_session\"\n",
        folder_root.display(),
        internal_socket.display(),
        secret.display(),
    );
    let config = Config::from_toml_str(&toml).expect("valid session config");
    let app = build_role_app(config).expect("build session app");
    VerificationFixture {
        _dir: dir,
        root,
        app,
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

async fn get(
    router: &Router,
    path: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(router, builder.body(Body::empty()).expect("GET request")).await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{}", String::from_utf8_lossy(body)))
}

async fn login_session(router: &Router) -> String {
    let (status, headers, body) = get(router, "/login", None).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&body);
    let marker = "name=\"_csrf\" value=\"";
    let start = html.find(marker).expect("csrf marker") + marker.len();
    let end = start + html[start..].find('"').expect("csrf end");
    let csrf = &html[start..end];
    let anonymous = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .find(|pair| pair.starts_with("glue_session="))
        .expect("anonymous cookie")
        .to_owned();
    let form = format!("token={SESSION_OPERATOR_TOKEN}&_csrf={csrf}");
    let response = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, anonymous.as_str())
            .body(Body::from(form))
            .expect("login POST"),
    )
    .await;
    assert_eq!(response.0, StatusCode::SEE_OTHER);
    response
        .1
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .find(|pair| pair.starts_with("glue_session="))
        .expect("rotated cookie")
        .to_owned()
}

fn sorted_methods(item: &Value) -> Vec<String> {
    let mut methods: Vec<String> = item
        .as_object()
        .expect("path item")
        .keys()
        .filter(|key| *key != "parameters")
        .cloned()
        .collect();
    methods.sort();
    methods
}

fn assert_paths_match(document: &Value, expected: &[(&str, &[&str])]) {
    let paths = document["paths"].as_object().expect("paths object");
    let actual_paths: BTreeSet<&str> = paths.keys().map(String::as_str).collect();
    let expected_paths: BTreeSet<&str> = expected.iter().map(|(path, _)| *path).collect();
    assert_eq!(
        actual_paths, expected_paths,
        "documented paths must match the route list"
    );
    assert_eq!(paths.len(), expected.len());
    for (path, methods) in expected {
        let mut expected_methods: Vec<String> =
            methods.iter().map(|method| (*method).to_owned()).collect();
        expected_methods.sort();
        assert_eq!(
            sorted_methods(&paths[*path]),
            expected_methods,
            "methods for {path}"
        );
    }
}

fn session_paths() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("/api/v1/status", &["get", "put"]),
        ("/api/v1/meeting", &["get"]),
        ("/api/v1/tdocs", &["get"]),
        ("/api/v1/tdocs/{tdoc}", &["get"]),
        ("/api/v1/tdocs/{tdoc}/timeline", &["get"]),
        ("/api/v1/tdocs/{tdoc}/fetch", &["post"]),
        ("/api/v1/tdocs/{tdoc}/track", &["post", "delete"]),
        ("/api/v1/drafts/{id}", &["get"]),
        ("/api/v1/lineage", &["get"]),
        ("/api/v1/lineage/layout", &["get"]),
        ("/api/v1/lineage-views", &["get", "put"]),
        ("/api/v1/mail/settings", &["get", "put"]),
        ("/api/v1/mail/backfill", &["post"]),
        ("/api/v1/mail", &["get"]),
        ("/api/v1/mail/{id}", &["get"]),
        ("/api/v1/discovery", &["get"]),
        ("/api/v1/conflicts", &["get"]),
        ("/api/v1/conflicts/{id}/resolve", &["post"]),
        ("/api/v1/log", &["get"]),
        ("/api/v1/notifications", &["get"]),
        ("/api/v1/notifications/seen", &["post"]),
        ("/api/v1/sync/status", &["get"]),
        ("/api/v1/sync", &["post"]),
        ("/api/v1/settings", &["get", "put"]),
        ("/api/v1/assertions", &["post"]),
        ("/api/v1/assertions/{id}", &["patch"]),
        ("/api/v1/notes", &["post"]),
        ("/api/v1/notes/{id}", &["patch", "delete"]),
        ("/api/v1/hidden", &["put"]),
        ("/api/v1/import/excel", &["post"]),
        ("/api/v1/finalize", &["post"]),
        ("/api/v1/artifacts", &["get"]),
        ("/api/v1/artifacts/{id}", &["get"]),
        ("/api/v1/artifacts/{id}/content", &["get"]),
        ("/api/v1/artifacts/{id}/open", &["post"]),
        ("/api/v1/export/markdown", &["get", "post"]),
        ("/api/v1/events", &["get"]),
        ("/api/v1/openapi.json", &["get"]),
    ]
}

fn sa3_paths() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("/api/v1/status", &["get"]),
        ("/api/v1/health", &["get"]),
        ("/api/v1/meetings", &["get"]),
        ("/api/v1/meetings/refresh", &["post"]),
        ("/api/v1/indexes", &["get"]),
        (
            "/api/v1/meetings/{meeting}/index",
            &["get", "post", "delete"],
        ),
        ("/api/v1/meetings/{meeting}/index/upload", &["post"]),
        ("/api/v1/filter_options", &["get"]),
        ("/api/v1/meetings/{meeting}/filter_options", &["get"]),
        ("/api/v1/meetings/{meeting}/filter", &["post"]),
        ("/api/v1/meetings/{meeting}/tdocs", &["get"]),
        ("/api/v1/meetings/{meeting}/table", &["post"]),
        ("/api/v1/search", &["get"]),
        ("/api/v1/tdocs/{id}", &["get"]),
        ("/api/v1/meetings/{meeting}/downloads", &["post"]),
        ("/api/v1/operations", &["get"]),
        ("/api/v1/operations/{id}", &["get"]),
        ("/api/v1/events", &["get"]),
        ("/api/v1/openapi.json", &["get"]),
    ]
}

#[tokio::test]
async fn sa3_openapi_and_mcp_tools_are_consistent_and_deterministic() {
    let fixture = build_sa3_app();
    let public = fixture.app.public.clone().expect("SA3 public router");
    let (status, headers, first) = get(&public, "/api/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let document = json_body(&first);
    assert_eq!(document["openapi"], "3.0.3");
    assert_eq!(document["info"]["title"], "Glue SA3 API");
    assert_eq!(document["servers"], json!([{ "url": "/" }]));
    assert!(document.get("x-gateway-prefix").is_none());
    assert_eq!(
        document["x-internal-api"]["documentedInPublicOpenApi"],
        false
    );

    openapi::validate_openapi_document(&document).expect("valid SA3 OpenAPI");
    openapi::validate_no_forbidden_substrings(
        &document,
        &[
            "http://",
            "https://",
            "/home/",
            "/tmp/",
            "/var/",
            fixture.root.to_str().unwrap(),
            SA3_OPERATOR_TOKEN,
        ],
    )
    .expect("SA3 document has no URLs, host paths or secrets");

    assert_paths_match(&document, &sa3_paths());

    // The public SA3 routes behind the MCP tools are documented. Note the HTTP
    // paths are `/api/v1/meetings/{meeting}/table` and `/api/v1/tdocs/{id}`;
    // there are no separate `/api/v1/table` or `/api/v1/fetch` HTTP routes.
    let paths = document["paths"].as_object().expect("paths");
    for path in [
        "/api/v1/meetings",
        "/api/v1/meetings/refresh",
        "/api/v1/meetings/{meeting}/table",
        "/api/v1/search",
        "/api/v1/tdocs/{id}",
    ] {
        assert!(paths.contains_key(path), "missing SA3 path {path}");
    }

    // MCP metadata keys match the advertised tool list exactly.
    let tool_names: Vec<&str> = SA3_TOOL_NAMES.to_vec();
    let definitions = sa3_tool_definitions();
    let definition_names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    assert_eq!(definition_names, tool_names, "stable MCP tool order");
    assert_eq!(tool_names, vec!["meetings", "table", "search", "fetch"]);
    let metadata_tools = document["x-mcp-tools"]
        .as_object()
        .expect("x-mcp-tools object");
    let metadata_names: BTreeSet<&str> = metadata_tools.keys().map(String::as_str).collect();
    let expected_names: BTreeSet<&str> = tool_names.iter().copied().collect();
    assert_eq!(
        metadata_names, expected_names,
        "no missing/unknown MCP tools"
    );

    // `tools/list` over McpServer returns the same definitions in stable order.
    let runtime = fixture
        .app
        .state
        .sa3_runtime()
        .expect("SA3 runtime wired")
        .as_ref()
        .clone();
    let server = McpServer::new(Sa3ToolBackend::new(runtime));
    let response = server
        .handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }))
        .expect("tools/list response");
    let listed = response["result"]["tools"].as_array().expect("tools array");
    assert_eq!(
        serde_json::to_value(listed).unwrap(),
        serde_json::to_value(&definitions).unwrap(),
        "tools/list must equal sa3_tool_definitions()"
    );
    let listed_names: Vec<&str> = listed
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(listed_names, tool_names);

    // Per-tool input schemas match both the live definitions and expected
    // contract limits/required fields, and relatedOperations resolve in paths.
    let mut expected_fields: BTreeMap<&str, (&[&str], &[&str], &str)> = BTreeMap::new();
    expected_fields.insert(
        "meetings",
        (&["limit", "refresh"], &[], "McpMeetingsResponse"),
    );
    expected_fields.insert(
        "table",
        (
            &["filter", "meeting_number"],
            &["meeting_number"],
            "McpTableResponse",
        ),
    );
    expected_fields.insert(
        "search",
        (
            &["limit", "meeting", "query"],
            &["query"],
            "McpSearchResponse",
        ),
    );
    expected_fields.insert("fetch", (&["id", "meeting"], &["id"], "FetchOutcome"));
    for definition in &definitions {
        let metadata = &metadata_tools[definition.name.as_str()];
        assert_eq!(metadata["description"], definition.description);
        assert_eq!(
            metadata["inputSchema"], definition.input_schema,
            "{} inputSchema drift",
            definition.name
        );
        assert!(metadata["requestMapping"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        let related = metadata["relatedOperations"]
            .as_array()
            .expect("relatedOperations");
        assert!(!related.is_empty());
        for relation in related {
            let relation = relation.as_str().expect("relation string");
            let (method, path) = relation.split_once(' ').expect("METHOD /path");
            let method = method.to_ascii_lowercase();
            let item = paths
                .get(path)
                .unwrap_or_else(|| panic!("related path {path} not documented"));
            assert!(
                item.get(method.as_str()).is_some(),
                "related operation {relation} not documented"
            );
        }
        let (fields, required, expected_result) = expected_fields[definition.name.as_str()];
        let input = &metadata["inputSchema"];
        let mut properties: Vec<&str> = input["properties"]
            .as_object()
            .expect("input properties")
            .keys()
            .map(String::as_str)
            .collect();
        properties.sort();
        assert_eq!(properties, fields, "{} input fields", definition.name);
        let mut actual_required: Vec<&str> = input
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().expect("required string"))
                    .collect()
            })
            .unwrap_or_default();
        actual_required.sort();
        let mut expected_required = required.to_vec();
        expected_required.sort();
        assert_eq!(
            actual_required, expected_required,
            "{} required",
            definition.name
        );
        assert_eq!(
            metadata["resultSchema"]["$ref"],
            format!("#/components/schemas/{expected_result}")
        );
    }

    let meetings = &metadata_tools["meetings"]["inputSchema"];
    assert_eq!(meetings["properties"]["limit"]["type"], "integer");
    assert_eq!(meetings["properties"]["limit"]["minimum"], 0);
    assert_eq!(meetings["properties"]["limit"]["default"], 20);
    assert_eq!(meetings["properties"]["refresh"]["type"], "boolean");
    assert_eq!(meetings["properties"]["refresh"]["default"], false);

    let table = &metadata_tools["table"]["inputSchema"];
    assert_eq!(
        table["properties"]["meeting_number"]["type"],
        json!(["integer", "string"])
    );
    assert_eq!(table["properties"]["meeting_number"]["minimum"], 0);
    assert_eq!(table["properties"]["filter"]["type"], "string");
    assert_eq!(table["required"], json!(["meeting_number"]));

    let search = &metadata_tools["search"]["inputSchema"];
    assert_eq!(search["properties"]["query"]["type"], "string");
    assert_eq!(search["properties"]["meeting"]["type"], "string");
    assert_eq!(search["properties"]["limit"]["type"], "integer");
    assert_eq!(search["properties"]["limit"]["minimum"], 1);
    assert_eq!(search["properties"]["limit"]["maximum"], 100);
    assert_eq!(search["properties"]["limit"]["default"], 20);
    assert_eq!(search["required"], json!(["query"]));

    let fetch = &metadata_tools["fetch"]["inputSchema"];
    assert_eq!(fetch["properties"]["id"]["type"], "string");
    assert_eq!(fetch["properties"]["meeting"]["type"], "string");
    assert_eq!(fetch["required"], json!(["id"]));

    assert_eq!(
        metadata_tools["meetings"]["relatedOperations"],
        json!(["GET /api/v1/meetings", "POST /api/v1/meetings/refresh"])
    );
    assert_eq!(
        metadata_tools["table"]["relatedOperations"],
        json!(["POST /api/v1/meetings/{meeting}/table"])
    );
    assert_eq!(
        metadata_tools["search"]["relatedOperations"],
        json!(["GET /api/v1/search"])
    );
    assert_eq!(
        metadata_tools["fetch"]["relatedOperations"],
        json!(["GET /api/v1/tdocs/{id}"])
    );

    // The validator catches drift in operationIds and refs.
    let mut duplicate = document.clone();
    duplicate["paths"]["/api/v1/health"]["get"]["operationId"] = json!("sa3Meetings");
    assert!(openapi::validate_openapi_document(&duplicate).is_err());
    let mut bad_ref = document.clone();
    bad_ref["components"]["schemas"]["FetchOutcome"]["properties"]["id"] =
        json!({ "$ref": "#/components/schemas/Missing" });
    assert!(openapi::validate_openapi_document(&bad_ref).is_err());

    // Repeated calls return identical bytes.
    let (status, _, second) = get(&public, "/api/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first, second, "SA3 OpenAPI bytes must be deterministic");
}

#[tokio::test]
async fn session_openapi_is_valid_prefix_aware_and_matches_routes() {
    let prefix = "/verify-900";
    let fixture = build_session_app(prefix);
    let router = fixture.app.internal.clone();
    let cookie = login_session(&router).await;
    let (status, headers, first) = get(&router, "/api/v1/openapi.json", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let document = json_body(&first);
    assert_eq!(document["openapi"], "3.0.3");
    assert_eq!(document["info"]["title"], "Glue Mirko Session API");
    assert_eq!(document["servers"], json!([{ "url": prefix }]));
    assert_eq!(document["x-gateway-prefix"]["prefix"], prefix);
    assert_eq!(
        document["x-gateway-prefix"]["publicBasePath"],
        format!("{prefix}/api/v1")
    );
    assert_eq!(document["x-gateway-prefix"]["internalBasePath"], "/api/v1");
    assert_eq!(document["x-gateway-prefix"]["cookiePath"], prefix);
    assert_eq!(document["x-session-auth"]["cookieName"], "glue_session");
    assert_eq!(document["x-session-auth"]["cookiePath"], prefix);
    assert_eq!(
        document["components"]["securitySchemes"]["sessionCookie"]["name"],
        "glue_session"
    );

    openapi::validate_openapi_document(&document).expect("valid session OpenAPI");
    openapi::validate_no_forbidden_substrings(
        &document,
        &[
            "http://",
            "https://",
            "/home/",
            "/tmp/",
            "/var/",
            fixture.root.to_str().unwrap(),
            SESSION_OPERATOR_TOKEN,
        ],
    )
    .expect("session document has no URLs, host paths or secrets");
    assert_paths_match(&document, &session_paths());

    // Every path key stays root-relative and resolves through servers[0].url
    // to the public gateway path without double-prefixing.
    for path in document["paths"].as_object().expect("paths").keys() {
        assert!(path.starts_with("/api/v1/"), "{path}");
        assert!(!path.starts_with(prefix), "{path}");
        assert_eq!(
            openapi::resolve_document_path(&document, path).expect("resolve path"),
            format!("{prefix}{path}"),
            "public resolution for {path}"
        );
    }
    assert_eq!(
        openapi::resolve_document_path(&document, "/api/v1/openapi.json").unwrap(),
        format!("{prefix}/api/v1/openapi.json")
    );
    assert_eq!(
        openapi::resolve_document_path(&document, "/api/v1/mail/settings").unwrap(),
        format!("{prefix}/api/v1/mail/settings")
    );
    assert_eq!(
        openapi::resolve_document_path(&document, "/api/v1/mail/backfill").unwrap(),
        format!("{prefix}/api/v1/mail/backfill")
    );

    let (status, _, second) = get(&router, "/api/v1/openapi.json", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first, second, "session OpenAPI bytes must be deterministic");

    // Unauthenticated access remains rejected even at the resolved public path
    // shape (the session router itself is root-mounted after gateway stripping).
    let (status, _, unauth) = get(&router, "/api/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(&unauth)["error"], "unauthorized");
}

#[test]
fn gateway_prefix_metadata_normalization_is_strict() {
    assert_eq!(openapi::normalize_session_prefix("").unwrap(), "");
    assert_eq!(openapi::normalize_session_prefix("/").unwrap(), "");
    assert_eq!(
        openapi::normalize_session_prefix("/sa3-900").unwrap(),
        "/sa3-900"
    );
    for invalid in ["sa3", "/a/b", "/../evil", "/a b", "/a?b", "/a#b", "/a.b"] {
        assert!(
            openapi::normalize_session_prefix(invalid).is_err(),
            "{invalid}"
        );
    }
    assert_eq!(
        openapi::session_cookie_path("/sa3-900").unwrap(),
        "/sa3-900"
    );
    assert_eq!(openapi::session_cookie_path("").unwrap(), "/");
    assert_eq!(
        openapi::public_api_base_path("/sa3-900").unwrap(),
        "/sa3-900/api/v1"
    );
    assert_eq!(openapi::public_api_base_path("").unwrap(), "/api/v1");
    assert!(openapi::validate_cookie_name("glue_session").is_ok());
    assert!(openapi::validate_cookie_name("bad cookie").is_err());
}
