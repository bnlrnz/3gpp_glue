//! Integration tests for the SCAS public compatibility routes, SSR views,
//! exports, compare UI, aliases and real status/health reporting.

use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_scas::compare::{compare_docs_with_specs_base, CompareOptions};
use glue_scas::export::{export_compare, export_document_for_doc, ExportFormat};
use glue_scas::{ScasDb, ScasPaths};
use glue_web::{build_role_app_with_scas, RoleApp};
use http_body_util::BodyExt;
use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-scas-test-operator-token";

const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

const CORE_SCHEMA: &str = r#"
CREATE TABLE doc(
    doc_id PRIMARY KEY,
    doc_number,
    nf_name,
    release,
    mid_v,
    min_v,
    UNIQUE(doc_id)
);
CREATE TABLE test(
    test_id PRIMARY KEY,
    section_nr,
    section_title,
    threat_refs,
    test_name,
    req_name,
    req_ref,
    req_desc,
    purpose,
    pre_conditions,
    exec_steps,
    exp_results,
    evidence_form,
    UNIQUE(test_id)
);
CREATE TABLE test_to_doc(doc_id, test_id, UNIQUE(doc_id, test_id));
"#;

const FULL_AIS_SCHEMA: &str = r#"
CREATE TABLE ais_doc(
    ais_version, ais_date, source_file, sha256, ingested_at
);
CREATE TABLE ais_refinement(
    ais_version, sha256, refinement_id, doc_number, section_nr, occurrence,
    section_title, valid_as_of, test_name
);
CREATE TABLE ais_refinement_field(
    ais_version, sha256, refinement_id, field, baseline_text, refined_text,
    plain_text
);
CREATE TABLE ais_refinement_span(
    ais_version, sha256, refinement_id, field, kind, text, baseline_start,
    baseline_end, seq_no, token_start
);
CREATE TABLE ais_refinement_link(
    ais_version, sha256, refinement_id, doc_id, test_id, match_method,
    match_ratio, field_ratios
);
"#;

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    db_path: PathBuf,
}

impl Fixture {
    fn router(&self) -> Router {
        self.app.public.clone().expect("SCAS public router")
    }

    fn internal(&self) -> Router {
        self.app.internal.clone()
    }
}

fn insert_doc(
    conn: &Connection,
    doc_id: &str,
    doc_number: &str,
    nf_name: &str,
    release: i64,
    mid_v: i64,
    min_v: i64,
) {
    conn.execute(
        "INSERT INTO doc VALUES(?,?,?,?,?,?)",
        params![doc_id, doc_number, nf_name, release, mid_v, min_v],
    )
    .expect("insert doc");
}

fn insert_test_row(
    conn: &Connection,
    test_id: &str,
    section_nr: &str,
    section_title: &str,
    test_name: &str,
    purpose: &str,
) {
    conn.execute(
        "INSERT INTO test VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            test_id,
            section_nr,
            section_title,
            "TR 33.926",
            test_name,
            "Requirement",
            "TS 33.501",
            "Requirement description",
            purpose,
            "Pre-condition",
            "Execution step",
            "Expected result",
            "Evidence",
        ],
    )
    .expect("insert test");
}

fn link_test(conn: &Connection, doc_id: &str, test_id: &str) {
    conn.execute(
        "INSERT INTO test_to_doc VALUES(?,?)",
        params![doc_id, test_id],
    )
    .expect("link test");
}

fn build_dataset(db_path: &Path, with_ais: bool) {
    let conn = Connection::open(db_path).expect("open scas database");
    conn.execute_batch(CORE_SCHEMA).expect("core schema");
    if with_ais {
        conn.execute_batch(FULL_AIS_SCHEMA).expect("ais schema");
    }
    // Families and releases: 17/18/19 plus <17 collapsed into Other.
    insert_doc(&conn, "10000-a00", "10000", "TestNF", 17, 0, 0);
    insert_doc(&conn, "10000-b00", "10000", "TestNF", 18, 1, 2);
    insert_doc(&conn, "10000-c00", "10000", "TestNF", 19, 0, 0);
    insert_doc(&conn, "20000-a00", "20000", "OtherNF", 16, 4, 1);
    insert_doc(&conn, "20000-b00", "20000", "OtherNF", 0, 0, 5);
    insert_doc(&conn, "30000-a00", "30000", "Escape <NF>", 18, 0, 0);

    insert_test_row(
        &conn,
        "test-a",
        "1.1",
        "Alpha",
        "TC_A",
        "Purpose A **bold** with 33.116",
    );
    link_test(&conn, "10000-a00", "test-a");
    insert_test_row(&conn, "test-z", "1.9", "Zeta", "TC_Z", "Purpose Z");
    link_test(&conn, "10000-a00", "test-z");
    insert_test_row(
        &conn,
        "test-shared",
        "1.3",
        "Gamma",
        "TC_SHARED",
        "Shared purpose",
    );
    link_test(&conn, "10000-a00", "test-shared");

    insert_test_row(&conn, "test-b", "1.1", "Alpha", "TC_A", "Purpose B");
    link_test(&conn, "10000-b00", "test-b");
    link_test(&conn, "10000-b00", "test-shared");
    insert_test_row(&conn, "test-e", "1.5", "Epsilon", "TC_E", "Purpose E");
    link_test(&conn, "10000-b00", "test-e");

    insert_test_row(&conn, "test-c", "1.2", "Beta", "TC_B", "Purpose C");
    link_test(&conn, "10000-c00", "test-c");

    if with_ais {
        conn.execute_batch(
            r#"
            INSERT INTO ais_doc VALUES('2.1.1','01.09.2026','AIS_N2.pdf','sha-test','2026-01-01 00:00:00');
            INSERT INTO ais_doc VALUES('0.0.1','01.01.2020','old.pdf','sha-old','2020-01-01 00:00:00');
            INSERT INTO ais_refinement VALUES('2.1.1','sha-test','R_test_1.1','10000','1.1',NULL,'','18.0.0','TC_A');
            INSERT INTO ais_refinement VALUES('2.1.1','sha-test','R_test_1.3','10000','1.3',1,'','','TC_OTHER');
            INSERT INTO ais_refinement VALUES('0.0.1','sha-old','R_stale','10000','1.1',NULL,'','','TC_A');
            INSERT INTO ais_refinement_field VALUES('2.1.1','sha-test','R_test_1.1','test_name','TC_A','TC_A','TC_A');
            INSERT INTO ais_refinement_field VALUES('2.1.1','sha-test','R_test_1.1','purpose','Purpose A old and new','Purpose A old and new','Purpose A old and new');
            INSERT INTO ais_refinement_field VALUES('2.1.1','sha-test','R_test_1.3','purpose','Purpose D new','Purpose D new','Purpose D new');
            INSERT INTO ais_refinement_span VALUES('2.1.1','sha-test','R_test_1.1','purpose','strike','old',0,0,1,2);
            INSERT INTO ais_refinement_span VALUES('2.1.1','sha-test','R_test_1.1','purpose','underline','new',0,0,2,4);
            INSERT INTO ais_refinement_span VALUES('2.1.1','sha-test','R_test_1.3','purpose','underline','new',0,0,1,2);
            INSERT INTO ais_refinement_link VALUES('2.1.1','sha-test','R_test_1.1','10000-b00','test-b','test_name',1.0,NULL);
            INSERT INTO ais_refinement_link VALUES('2.1.1','sha-test','R_test_1.3','10000-c00','test-c','section',0.8,NULL);
            "#,
        )
        .expect("insert AIS fixture");
    }
}

fn build_app(root: &Path, state_dir: &Path, db_path: PathBuf, log_path: PathBuf) -> RoleApp {
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("write operator token");
    let public_socket = root.join("run/public.sock");
    let internal_socket = root.join("run/internal.sock");
    let toml = format!(
        r#"role = "scas"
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
    let config = Config::from_toml_str(&toml).expect("valid SCAS config");
    let paths = ScasPaths {
        state_dir: state_dir.to_path_buf(),
        archive_dir: state_dir.join("archive"),
        database_path: db_path,
        update_log_path: log_path,
        reports_dir: state_dir.join("reports"),
    };
    build_role_app_with_scas(config, Some(paths)).expect("build SCAS app")
}

fn fixture_with(build: impl FnOnce(&Path, &Path)) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");
    let db_path = state_dir.join("scas.db");
    let log_path = state_dir.join("update.log");
    build(&db_path, &log_path);
    let app = build_app(dir.path(), &state_dir, db_path.clone(), log_path.clone());
    Fixture {
        _dir: dir,
        app,
        db_path,
    }
}

fn main_fixture() -> Fixture {
    fixture_with(|db_path, log_path| {
        build_dataset(db_path, true);
        fs::write(
            log_path,
            "oldest line\n<script>alert('log')</script>\nnewest line\n",
        )
        .expect("write update log");
    })
}

fn core_only_fixture() -> Fixture {
    fixture_with(|db_path, _log_path| {
        build_dataset(db_path, false);
    })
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

async fn get_text(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, body) = send(router, get(path)).await;
    (
        status,
        headers,
        String::from_utf8(body).expect("utf-8 body"),
    )
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json body")
}

fn assert_security_headers(headers: &HeaderMap, label: &str) {
    assert_eq!(
        headers
            .get("x-content-type-options")
            .unwrap_or_else(|| panic!("{label}: missing nosniff"))
            .to_str()
            .unwrap(),
        "nosniff",
        "{label}"
    );
    assert_eq!(
        headers
            .get("x-frame-options")
            .unwrap_or_else(|| panic!("{label}: missing frame header"))
            .to_str()
            .unwrap(),
        "DENY",
        "{label}"
    );
    assert_eq!(
        headers
            .get("referrer-policy")
            .unwrap_or_else(|| panic!("{label}: missing referrer policy"))
            .to_str()
            .unwrap(),
        "same-origin",
        "{label}"
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .unwrap_or_else(|| panic!("{label}: missing CSP"))
            .to_str()
            .unwrap(),
        CSP,
        "{label}"
    );
}

fn assert_self_contained_html(body: &str, label: &str) {
    assert!(
        !body.contains("http://") && !body.contains("https://"),
        "{label}: external URL in HTML"
    );
    assert!(!body.contains("cdnjs"), "{label}: CDN reference");
    assert!(
        !body.contains("fontawesome"),
        "{label}: FontAwesome reference"
    );
    assert!(!body.contains("<style"), "{label}: inline style element");
    assert!(!body.contains(" style="), "{label}: inline style attribute");
    assert!(!body.contains("<script>"), "{label}: inline script element");
    assert!(!body.contains("onclick="), "{label}: inline event handler");
}

#[tokio::test]
async fn matrix_route_filters_badges_mobile_and_empty_state() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "matrix");
    assert_self_contained_html(&html, "matrix");
    assert!(html.contains("document_matrix"));
    assert!(html.contains("TestNF"));
    assert!(html.contains("OtherNF"));
    assert!(html.contains("Escape &lt;NF&gt;"));
    assert!(!html.contains("Escape <NF>"));
    for label in ["Other", "Rel 17", "Rel 18", "Rel 19"] {
        assert!(html.contains(label), "matrix column {label} missing");
    }
    assert!(html.contains("href=\"/10000\""));
    assert!(html.contains("href=\"/10000/10000-a00\""));
    assert!(html.contains("AIS N2 ×2"));
    // Both the desktop table and the mobile accordion carry the badge ids.
    assert_eq!(html.matches("AIS N2 ×2").count(), 2);
    assert!(html.contains("R_test_1.1"));
    assert!(html.contains("R_test_1.3"));
    assert!(!html.contains("R_stale"));
    assert!(html.contains("<details"));
    assert!(html.contains("family_details"));
    assert!(html.contains("2 editions"));
    assert!(html.contains("name=\"q\""));
    assert!(html.contains("method=\"get\""));

    let (status, _, filtered) = get_text(&router, "/?q=testnf").await;
    assert_eq!(status, StatusCode::OK);
    assert!(filtered.contains("TestNF"));
    assert!(!filtered.contains("OtherNF"));
    assert!(!filtered.contains("Escape"));

    let (status, _, by_number) = get_text(&router, "/?q=20000").await;
    assert_eq!(status, StatusCode::OK);
    assert!(by_number.contains("OtherNF"));
    assert!(!by_number.contains("TestNF"));

    let (status, _, none) = get_text(&router, "/?q=no-such-family").await;
    assert_eq!(status, StatusCode::OK);
    assert!(none.contains("No documents match"));
    assert!(none.contains("no-such-family"));

    let empty = fixture_with(|db_path, _| {
        let conn = Connection::open(db_path).expect("open empty db");
        conn.execute_batch(CORE_SCHEMA).expect("core schema");
    });
    let (status, _, empty_html) = get_text(&empty.router(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(empty_html.contains("No SCAS documents are available."));
    assert!(!empty_html.contains("document_matrix"));
}

#[tokio::test]
async fn updates_route_newest_first_and_escapes_html() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/updates").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "updates");
    assert_self_contained_html(&html, "updates");
    assert!(html.contains("Update Log"));
    let newest = html.find("newest line").expect("newest line");
    let middle = html
        .find("&lt;script&gt;alert")
        .expect("escaped script line");
    let oldest = html.find("oldest line").expect("oldest line");
    assert!(
        newest < middle && middle < oldest,
        "updates must be newest first"
    );
    assert!(!html.contains("<script>alert('log')</script>"));
    assert!(!html.contains("<script>alert"));

    let empty = fixture_with(|db_path, _| {
        build_dataset(db_path, true);
    });
    let (status, _, empty_html) = get_text(&empty.router(), "/updates").await;
    assert_eq!(status, StatusCode::OK);
    assert!(empty_html.contains("No update log available."));
}

#[tokio::test]
async fn search_route_query_release_badges_and_empty_states() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/search?q=Alpha").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "search");
    assert_self_contained_html(&html, "search");
    assert!(html.contains("TestNF"));
    assert!(html.contains("/10000/10000-a00#1.1"));
    assert!(html.contains("/10000/10000-b00#1.1"));
    assert!(html.contains("AIS N2 ×2"));
    assert!(html.contains("R_test_1.1"));
    assert!(html.contains("name=\"q\""));
    assert!(html.contains("name=\"release\""));
    assert!(html.contains("<option value=\"17\">Rel 17</option>"));

    let (status, _, release) = get_text(&router, "/search?q=Alpha&release=17").await;
    assert_eq!(status, StatusCode::OK);
    assert!(release.contains("/10000/10000-a00#1.1"));
    assert!(!release.contains("/10000/10000-b00#1.1"));
    assert!(release.contains("<option value=\"17\" selected>Rel 17</option>"));
    assert!(release.contains("<option value=\"0\">Other</option>"));
    assert!(release.contains("name=\"release\""));
    assert!(!release.contains("<option value=\"\" selected>"));

    // Invalid release values clear the filter (legacy behavior).
    let (status, _, invalid_release) =
        get_text(&router, "/search?q=Alpha&release=not-a-number").await;
    assert_eq!(status, StatusCode::OK);
    assert!(invalid_release.contains("/10000/10000-a00#1.1"));
    assert!(invalid_release.contains("/10000/10000-b00#1.1"));
    assert!(invalid_release.contains("<option value=\"\" selected>All releases</option>"));

    let (status, _, empty_query) = get_text(&router, "/search").await;
    assert_eq!(status, StatusCode::OK);
    assert!(empty_query.contains("Enter a test name"));
    assert!(!empty_query.contains("results_table"));

    let (status, _, none) = get_text(&router, "/search?q=no-such-test").await;
    assert_eq!(status, StatusCode::OK);
    assert!(none.contains("No test cases match this search."));

    // Old search route is GET only.
    let request = Request::builder()
        .method("POST")
        .uri("/search?q=Alpha")
        .body(Body::empty())
        .expect("POST search");
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn family_page_editions_ais_compare_picker_and_not_found() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/10000").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "family");
    assert_self_contained_html(&html, "family");
    assert!(html.contains("TestNF"));
    assert!(html.contains("10000"));
    assert!(html.contains("3 editions"));
    for label in ["Rel 17", "Rel 18", "Rel 19"] {
        assert!(html.contains(label), "family section {label} missing");
    }
    assert!(html.contains("17.0.0"));
    assert!(html.contains("18.1.2"));
    assert!(html.contains("19.0.0"));
    assert!(html.contains("href=\"/10000/10000-a00\""));
    assert!(html.contains("href=\"/10000/10000-b00\""));
    assert!(html.contains("AIS N2 ×2"));
    assert!(html.contains("R_test_1.1"));
    assert!(html.contains("R_test_1.3"));
    assert!(!html.contains("R_stale"));
    assert!(html.contains("18.0.0"));
    assert!(html.contains("TC_A"));
    assert!(html.contains("href=\"/10000/10000-b00#1.1\""));
    assert!(html.contains("href=\"/10000/10000-c00#1.3\""));
    assert!(html.contains("action=\"/compare/10000\""));
    assert!(html.contains("name=\"doc_id1\""));
    assert!(html.contains("name=\"doc_id2\""));
    assert!(html.contains("?search_input=10000"));

    let (status, _, plain) = get_text(&router, "/20000").await;
    assert_eq!(status, StatusCode::OK);
    assert!(plain.contains("OtherNF"));
    assert!(!plain.contains("AIS N2 refinements"));
    assert!(plain.contains("?search_input=20000"));
    assert!(plain.contains("Compare previous"));
    assert!(plain.contains("href=\"/20000/20000-a00/20000-b00\""));

    let (status, headers, missing) = get_text(&router, "/99999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(missing.contains("Document not found"));
    assert_security_headers(&headers, "404 family");
}

#[tokio::test]
async fn edition_page_html_markdown_chain_ais_and_not_found() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/10000/10000-a00").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "edition");
    assert_self_contained_html(&html, "edition a00");
    assert!(html.contains("TestNF"));
    assert!(html.contains("17.0.0"));
    assert!(html.contains("id=\"1.1\""));
    assert!(html.contains("Alpha"));
    assert!(html.contains("test-a"));
    assert!(html.contains("test-z"));
    // Markdown rendered to trusted HTML plus Specs links.
    assert!(html.contains("<strong>bold</strong>"));
    assert!(html.contains(
        "<a target='_blank' rel='noopener noreferrer' href='/?search_input=33116'>33.116</a>"
    ));
    // Version chain links and older->newer compare icon ordering.
    assert!(html.contains("href=\"/10000/10000-b00#1.1\""));
    assert!(html.contains("href=\"/10000/10000-a00/10000-b00#1.1\""));
    assert!(!html.contains("href=\"/10000/10000-b00/10000-a00#1.1\""));
    assert!(html.contains("compare-link"));
    assert!(html.contains("?search_input=10000"));
    // AIS refinement attached by test name.
    assert!(html.contains("AIS N2 refinement R_test_1.1"));
    assert!(html.contains("(valid as of 18.0.0)"));
    assert!(html.contains("<del class=\"ais-del\">old</del>"));
    assert!(html.contains("<ins class=\"ais-ins\">new</ins>"));
    assert!(html.contains("href=\"/10000/10000-b00#1.1\""));
    assert!(!html.contains("R_stale"));
    // Tests are ordered by section number.
    let first = html.find("id=\"1.1\"").unwrap();
    let shared = html.find("id=\"1.3\"").unwrap();
    let last = html.find("id=\"1.9\"").unwrap();
    assert!(first < shared && shared < last);

    let (status, _, b00) = get_text(&router, "/10000/10000-b00").await;
    assert_eq!(status, StatusCode::OK);
    assert!(b00.contains("18.1.2"));
    assert!(b00.contains("href=\"/10000/10000-a00#1.1\""));
    // Compare icon always keeps the older edition on the left.
    assert!(b00.contains("href=\"/10000/10000-a00/10000-b00#1.1\""));
    assert!(!b00.contains("href=\"/10000/10000-b00/10000-a00#1.1\""));

    let (status, _, c00) = get_text(&router, "/10000/10000-c00").await;
    assert_eq!(status, StatusCode::OK);
    assert!(c00.contains("Beta"));
    assert!(c00.contains("TC_B"));

    for path in ["/10000/unknown", "/20000/10000-a00", "/99999/anything"] {
        let (status, _, _) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn edition_exports_exact_payloads_headers_and_fallback() {
    let fixture = main_fixture();
    let router = fixture.router();
    let db = ScasDb::new(&fixture.db_path);

    for (query, format) in [
        ("csv", ExportFormat::Csv),
        ("json", ExportFormat::Json),
        ("markdown", ExportFormat::Markdown),
        ("CSV", ExportFormat::Csv),
    ] {
        let expected = export_document_for_doc(&db, "10000", "10000-a00", format)
            .expect("export")
            .expect("edition exists");
        let (status, headers, body) =
            send(&router, get(&format!("/10000/10000-a00?format={query}"))).await;
        assert_eq!(status, StatusCode::OK, "format {query}");
        assert_security_headers(&headers, "edition export");
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
            format!("{}; charset=utf-8", expected.content_type)
        );
        assert_eq!(
            headers
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap(),
            expected.content_disposition()
        );
        assert_eq!(String::from_utf8(body).unwrap(), expected.body);
        assert_eq!(
            expected.filename,
            format!("TestNF_10000-a00.{}", query_ext(format))
        );
    }

    // Spot-check raw database export semantics.
    let (_, _, csv) = send(&router, get("/10000/10000-a00?format=csv")).await;
    let csv = String::from_utf8(csv).unwrap();
    assert!(csv.starts_with("test_id,section_nr,section_title,threat_refs,test_name,req_name,req_ref,req_desc,purpose,pre_conditions,exec_steps,exp_results,evidence_form\r\n"));
    let (_, _, json) = send(&router, get("/10000/10000-a00?format=json")).await;
    let json = json_body(&json);
    assert_eq!(json["document"]["doc_id"], "10000-a00");
    assert!(json["tests"][0].get("evidence_form").is_some());
    assert!(json["tests"][0].get("evidence_for").is_none());

    // Unknown format falls back to the HTML edition page.
    let (status, headers, html) = get_text(&router, "/10000/10000-a00?format=xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert!(html.contains("test-a"));

    // Missing/mismatched editions are 404 even when requesting an export.
    for path in [
        "/10000/unknown?format=csv",
        "/20000/10000-a00?format=json",
        "/99999/nope?format=markdown",
    ] {
        let (status, _, _) = send(&router, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

fn query_ext(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Csv => "csv",
        ExportFormat::Json => "json",
        ExportFormat::Markdown => "md",
    }
}

#[tokio::test]
async fn compare_page_visibility_anchors_diffs_and_pickers() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, headers, html) = get_text(&router, "/10000/10000-a00/10000-b00").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "compare");
    assert_self_contained_html(&html, "compare");
    assert!(html.contains("17.0.0 → 18.1.2"));
    assert!(html.contains("1 changed"));
    assert!(html.contains("1 added"));
    assert!(html.contains("1 removed"));
    assert!(html.contains("1 unchanged"));
    assert!(html.contains("Show only changed"));
    assert!(html.contains("Show AIS N2 only"));
    assert!(html.contains("action=\"/compare/10000\""));
    assert!(html.contains("name=\"doc_id1\""));
    assert!(html.contains("name=\"doc_id2\""));
    assert!(html.contains("selected>17.0.0 (10000-a00)"));
    assert!(html.contains("selected>18.1.2 (10000-b00)"));
    assert!(html.contains("swap_sides_button"));
    assert!(html.contains("href=\"/10000/10000-b00/10000-a00\""));
    assert!(html.contains("?format=csv"));
    assert!(html.contains("?format=json"));
    assert!(html.contains("?format=markdown"));

    // Change panel links match the rendered anchor ids and only one
    // previous/next arrow pair is rendered in the page.
    for index in 0..3 {
        let id = format!("change_{index}");
        assert!(
            html.contains(&format!("id='{id}'")),
            "missing diff anchor {id}"
        );
        assert!(
            html.contains(&format!("href=\"#{id}\"")),
            "missing anchor link {id}"
        );
        assert!(
            html.contains(&format!("data-diff-anchor-id=\"{id}\"")),
            "missing change nav anchor {id}"
        );
    }
    assert_eq!(html.matches("aria-label=\"Previous change\"").count(), 1);
    assert_eq!(html.matches("aria-label=\"Next change\"").count(), 1);
    assert!(html.contains("scas-compare-sticky"));
    assert!(html.contains("data-diff-nav"));
    assert!(html.contains("data-diff-prev-link"));
    assert!(html.contains("data-diff-next-link"));
    assert!(!html.contains("data-change=\"0\""));
    assert!(html.contains("<details"));
    assert!(html.contains("3 changes"));

    // Side-by-side diff HTML, changed field labels and added/removed warnings.
    assert!(html.contains("<p id='change_0'><span class='diff-mark diff'>Purpose B</span></p>"));
    assert!(!html.contains("<div id='change_0' class='diff'>"));
    assert!(html.contains("<strong>bold</strong>"));
    assert!(html.contains("Test purpose"));
    assert!(html.contains(
        "BEWARE: This could be caused by a parsing error. Please check original document!"
    ));
    assert!(html.contains("Does not exist in this document version<br>"));
    assert!(html.contains("only in 17.0.0"));
    assert!(html.contains("only in 18.1.2"));
    assert!(html.contains("id=\"1.1\""));
    assert!(html.contains("id=\"1.1-10000-b00\""));
    assert!(html.contains("id=\"1.9\""));
    assert!(html.contains("id=\"1.5-10000-b00\""));

    // Attached AIS refinements with spans and links.
    assert!(html.contains("AIS N2 refinement R_test_1.1"));
    assert!(html.contains("<del class=\"ais-del\">old</del>"));
    assert!(html.contains("<ins class=\"ais-ins\">new</ins>"));
    assert!(html.contains("AIS N2 refinement R_test_1.3"));
    assert!(!html.contains("R_stale"));

    let only_changed = "/10000/10000-a00/10000-b00?only_changed=1";
    let (status, _, only_changed_html) = get_text(&router, only_changed).await;
    assert_eq!(status, StatusCode::OK);
    assert!(only_changed_html.contains("Show all"));
    assert!(!only_changed_html.contains("TC_SHARED"));
    assert!(only_changed_html.contains("TC_A"));
    assert!(only_changed_html.contains("TC_E"));
    assert!(only_changed_html.contains("TC_Z"));
    assert!(only_changed_html.contains("?format=csv&amp;only_changed=1"));
    // Counts stay full even when filtered.
    assert!(only_changed_html.contains("1 unchanged"));

    let (status, _, truthy) =
        get_text(&router, "/10000/10000-a00/10000-b00?only_changed=YES").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!truthy.contains("TC_SHARED"));
    let (status, _, on_value) =
        get_text(&router, "/10000/10000-a00/10000-b00?only_changed=on").await;
    assert_eq!(status, StatusCode::OK);
    assert!(on_value.contains("TC_SHARED"));

    let (status, _, ais_only_html) =
        get_text(&router, "/10000/10000-a00/10000-b00?ais_only=1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(ais_only_html.contains("TC_SHARED"));
    assert!(ais_only_html.contains("TC_A"));
    assert!(!ais_only_html.contains("TC_E"));
    assert!(!ais_only_html.contains("TC_Z"));
    assert!(!ais_only_html.contains("Show AIS N2 only"));
    assert!(ais_only_html.contains("Show all"));

    let (status, _, both) = get_text(
        &router,
        "/10000/10000-a00/10000-b00?ais_only=true&only_changed=yes",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(both.contains("TC_A"));
    assert!(!both.contains("TC_SHARED"));

    // Reversed direct request renders as requested, with swap back to A/B.
    let (status, _, reversed) = get_text(&router, "/10000/10000-b00/10000-a00").await;
    assert_eq!(status, StatusCode::OK);
    assert!(reversed.contains("18.1.2 → 17.0.0"));
    assert!(reversed.contains("swap_sides_button"));
    assert!(reversed.contains("href=\"/10000/10000-a00/10000-b00\""));

    // Missing/mismatched edition pairs are 404.
    for path in [
        "/10000/10000-a00/99999",
        "/20000/10000-a00/10000-b00",
        "/99999/10000-a00/10000-b00",
    ] {
        let (status, _, _) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn compare_exports_and_picker_redirect_errors() {
    let fixture = main_fixture();
    let router = fixture.router();
    let db = ScasDb::new(&fixture.db_path);
    let result = compare_docs_with_specs_base(
        &db,
        "10000",
        "10000-a00",
        "10000-b00",
        CompareOptions::default(),
        "/",
    )
    .expect("compare query")
    .expect("editions exist");

    for (query, format) in [
        ("csv", ExportFormat::Csv),
        ("json", ExportFormat::Json),
        ("markdown", ExportFormat::Markdown),
    ] {
        let expected = export_compare(&result, format);
        let (status, headers, body) = send(
            &router,
            get(&format!("/10000/10000-a00/10000-b00?format={query}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "compare export {query}");
        assert_security_headers(&headers, "compare export");
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
            format!("{}; charset=utf-8", expected.content_type)
        );
        assert_eq!(
            headers
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap(),
            expected.content_disposition()
        );
        assert_eq!(String::from_utf8(body).unwrap(), expected.body);
    }
    let expected_csv = export_compare(&result, ExportFormat::Csv).body;
    let (_, _, csv) = send(&router, get("/10000/10000-a00/10000-b00?format=csv")).await;
    assert_eq!(String::from_utf8(csv).unwrap(), expected_csv);
    assert!(expected_csv.starts_with(
        "status,section_nr,section_title,test_name,changed_fields,doc1_id,doc2_id\r\n"
    ));
    assert!(!expected_csv.contains("unchanged"));

    // Visibility flags never alter comparison export content.
    for suffix in [
        "&only_changed=1",
        "&ais_only=1",
        "&only_changed=1&ais_only=1",
    ] {
        let (_, _, flagged) = send(
            &router,
            get(&format!("/10000/10000-a00/10000-b00?format=csv{suffix}")),
        )
        .await;
        assert_eq!(String::from_utf8(flagged).unwrap(), expected_csv);
    }

    // Unknown format falls back to the HTML compare view.
    let (status, _, html) = get_text(&router, "/10000/10000-a00/10000-b00?format=xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("changed"));

    for path in [
        "/10000/unknown/10000-b00?format=csv",
        "/20000/10000-a00/10000-b00?format=json",
    ] {
        let (status, _, _) = send(&router, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }

    // Picker redirect and validation.
    let (status, headers, _) = send(
        &router,
        get("/compare/10000?doc_id1=10000-a00&doc_id2=10000-b00"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/10000/10000-a00/10000-b00"
    );

    // Legacy picker redirect drops visibility flags.
    let (status, headers, _) = send(
        &router,
        get("/compare/10000?doc_id1=10000-a00&doc_id2=10000-b00&only_changed=1"),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/10000/10000-a00/10000-b00"
    );

    for path in [
        "/compare/10000",
        "/compare/10000?doc_id1=10000-a00",
        "/compare/10000?doc_id1=10000-a00&doc_id2=unknown",
        "/compare/10000?doc_id1=10000-a00&doc_id2=20000-a00",
        "/compare/99999?doc_id1=10000-a00&doc_id2=10000-b00",
        "/compare/not-a-doc?doc_id1=x&doc_id2=y",
    ] {
        let (status, headers, body) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_security_headers(&headers, "picker 400");
        assert!(body.contains("Invalid comparison request"));
    }
}

#[tokio::test]
async fn aliases_and_unknown_paths() {
    let fixture = main_fixture();
    let router = fixture.router();

    let (status, _, primary) = get_text(&router, "/10000").await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers, alias) = get_text(&router, "/doc/10000").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "doc alias");
    assert!(alias.contains("TestNF"));
    assert!(alias.contains("action=\"/compare/10000\""));
    assert_eq!(primary.lines().count(), alias.lines().count());

    let (status, _, _) = get_text(&router, "/doc/99999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, headers, _) = send(&router, get("/scas/10000")).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/doc/10000"
    );
    let (status, headers, _) = send(&router, get("/scas/33%2E511")).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/doc/33.511"
    );

    for path in [
        "/99999",
        "/10000/unknown",
        "/20000/10000-a00",
        "/10000/10000-a00/99999",
        "/a/b/c/d",
        "/api/nope",
        "/doc",
    ] {
        let (status, _, _) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn status_health_manifests_healthy_and_degraded() {
    let fixture = main_fixture();
    let router = fixture.router();
    let internal = fixture.internal();

    let (status, headers, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "api status");
    let manifest = json_body(&body);
    assert_eq!(manifest["name"], "SCAS Browser");
    assert_eq!(manifest["role"], "scas");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["health"]["ok"], true);
    assert!(manifest["health"]["detail"]
        .as_str()
        .is_some_and(|d| !d.is_empty()));
    assert_eq!(manifest["capabilities"], serde_json::json!([]));
    assert_eq!(
        manifest["links"],
        serde_json::json!({
            "home": "/",
            "health": "/healthz",
            "status": "/api/status",
            "updates": "/updates",
            "search": "/search",
        })
    );
    assert_eq!(
        manifest["data"]["counts"],
        serde_json::json!({
            "documents": 6,
            "tests": 6,
            "links": 7,
            "ais_refinements": 3,
        })
    );
    let updated_at = manifest["data"]["updated_at"].as_str().expect("updated_at");
    let parsed = chrono::DateTime::parse_from_rfc3339(updated_at).expect("rfc3339 timestamp");
    assert_eq!(parsed.offset().local_minus_utc(), 0);
    assert!(updated_at.ends_with('Z'));

    let (status, headers, body) = send(&router, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "healthz");
    let health = json_body(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["role"], "scas");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["detail"].as_str().is_some_and(|d| !d.is_empty()));
    assert_eq!(health["counts"], manifest["data"]["counts"]);

    // Internal status carries the same real snapshot and P0 manifest keys.
    let (status, _, body) = send(&internal, get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_manifest = json_body(&body);
    assert_eq!(internal_manifest, manifest);
    for (key, _) in manifest.as_object().expect("manifest object") {
        assert!(
            internal_manifest.get(key).is_some(),
            "internal manifest missing {key}"
        );
    }
    let (status, _, body) = send(&internal, get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_health = json_body(&body);
    assert_eq!(
        internal_health,
        serde_json::json!({
            "status": "ok",
            "role": "scas",
            "version": env!("CARGO_PKG_VERSION"),
        })
    );

    // Missing database degrades to HTTP 200 with zero counts; an existing
    // update log still supplies updated_at.
    let degraded = fixture_with(|_db_path, log_path| {
        fs::write(log_path, "log line\n").expect("write update log");
    });
    let degraded_payload = |body: &[u8]| json_body(body);
    let (status, _, body) = send(&degraded.router(), get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = degraded_payload(&body);
    assert_eq!(manifest["role"], "scas");
    assert_eq!(manifest["health"]["ok"], false);
    assert!(manifest["health"]["detail"]
        .as_str()
        .is_some_and(|d| !d.is_empty()));
    assert_eq!(
        manifest["data"]["counts"],
        serde_json::json!({
            "documents": 0,
            "tests": 0,
            "links": 0,
            "ais_refinements": 0,
        })
    );
    assert!(manifest["data"]["updated_at"].is_string());
    assert_eq!(manifest["links"]["updates"], "/updates");
    assert_eq!(manifest["links"]["search"], "/search");

    let (status, _, body) = send(&degraded.router(), get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    let health = degraded_payload(&body);
    assert_eq!(health["status"], "degraded");
    assert_eq!(health["role"], "scas");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["detail"].as_str().is_some_and(|d| !d.is_empty()));
    assert_eq!(health["counts"]["documents"], 0);

    let (status, _, body) = send(&degraded.internal(), get("/internal/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let internal_manifest = degraded_payload(&body);
    assert_eq!(internal_manifest["health"]["ok"], false);
    assert_eq!(internal_manifest["data"]["counts"]["documents"], 0);
    let (status, _, body) = send(&degraded.internal(), get("/internal/v1/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["status"], "ok");

    // Degraded read pages still render without error.
    for path in ["/", "/search?q=Alpha", "/updates"] {
        let (status, headers, html) = get_text(&degraded.router(), path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_security_headers(&headers, "degraded page");
        assert!(html.contains("SCAS"));
    }
    let (_status, _, html) = get_text(&degraded.router(), "/").await;
    assert!(html.contains("SCAS database degraded"));
    assert!(html.contains("No SCAS documents are available."));
}

#[tokio::test]
async fn no_ais_tables_still_work() {
    let fixture = core_only_fixture();
    let router = fixture.router();

    let (status, _, matrix) = get_text(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!matrix.contains("AIS N2"));

    let (status, _, family) = get_text(&router, "/10000").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!family.contains("AIS N2 refinements"));

    let (status, _, edition) = get_text(&router, "/10000/10000-a00").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!edition.contains("AIS N2 refinement"));

    let (status, _, compare) = get_text(&router, "/10000/10000-a00/10000-b00?ais_only=1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(compare.contains("No test cases to show for this selection."));

    let (status, _, body) = send(&router, get("/api/status")).await;
    assert_eq!(status, StatusCode::OK);
    let manifest = json_body(&body);
    assert_eq!(manifest["health"]["ok"], true);
    assert_eq!(manifest["data"]["counts"]["ais_refinements"], 0);
    assert_eq!(manifest["data"]["counts"]["documents"], 6);
}

#[tokio::test]
async fn internal_route_separation_assets_login_and_security_headers() {
    let fixture = main_fixture();
    let router = fixture.router();

    for path in [
        "/internal/v1/health",
        "/internal/v1/status",
        "/internal/v1/events",
        "/internal/v1/operations",
    ] {
        let (status, _, _) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak: {path}");
    }

    let (status, headers, css) = send(&router, get("/static/app.css")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "app.css");
    assert!(headers
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/css"));
    assert!(!css.is_empty());

    let (status, headers, js) = send(&router, get("/static/app.js")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "app.js");
    assert!(headers
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/javascript"));
    assert!(!js.is_empty());

    let (status, headers, login) = get_text(&router, "/login").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, "login");
    assert!(login.contains("name=\"_csrf\""));
    assert!(login.contains("type=\"password\""));

    // Every page carries the shared shell and security headers, with no
    // external assets or inline script/style.
    for path in [
        "/",
        "/search",
        "/updates",
        "/10000",
        "/10000/10000-a00",
        "/10000/10000-a00/10000-b00",
    ] {
        let (status, headers, html) = get_text(&router, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_security_headers(&headers, path);
        assert_self_contained_html(&html, path);
        assert!(
            html.contains("class=\"skip-link\" href=\"#main\""),
            "{path}"
        );
        assert!(html.contains("main id=\"main\""), "{path}");
        assert!(html.contains("/static/app.css"), "{path}");
        assert!(html.contains("/static/app.js"), "{path}");
        assert!(html.contains("aria-current=\"page\""), "{path}");
    }
}

#[tokio::test]
async fn environment_fallbacks_resolve_scas_paths_without_injection() {
    // Default construction (no injected paths) uses the canonical state dir
    // layout and serves degraded when that database does not exist.
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let secret_path = dir.path().join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("token");
    let toml = format!(
        r#"role = "scas"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
secure_cookie = false
"#,
        state_dir.display(),
        dir.path().join("run/public.sock").display(),
        dir.path().join("run/internal.sock").display(),
        secret_path.display()
    );
    let config = Config::from_toml_str(&toml).expect("config");
    let app = glue_web::build_role_app(config).expect("build default SCAS app");
    assert!(app.state.scas_paths().is_some());
    assert_eq!(
        app.state.scas_paths().unwrap().database_path,
        state_dir.join("scas.db")
    );
    assert_eq!(
        app.state.scas_paths().unwrap().update_log_path,
        state_dir.join("update.log")
    );
    let router = app.public.expect("public");
    let (status, _, html) = get_text(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("SCAS database degraded"));
}
