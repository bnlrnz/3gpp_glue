//! Integration tests for the SCAS internal report/operation API (S3-11).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use glue_core::config::Config;
use glue_core::lock::ResourceLock;
use glue_scas::operations::{
    AIS_PDF_FILENAME, LATEST_JSON_FILENAME, LATEST_MARKDOWN_FILENAME, SCAS_DATABASE_RESOURCE,
    VERZEICHNISSE_FILENAME,
};
use glue_scas::ScasPaths;
use glue_web::{build_role_app_with_scas, RoleApp};
use http_body_util::BodyExt;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

const OPERATOR_TOKEN: &str = "glue-scas-internal-test-token";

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

struct Fixture {
    _dir: TempDir,
    app: RoleApp,
    state_dir: PathBuf,
    reports_dir: PathBuf,
}

fn build_app(root: &Path) -> Fixture {
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let secret_path = root.join("operator.token");
    fs::write(&secret_path, format!("{OPERATOR_TOKEN}\n")).expect("operator token");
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
        root.join("run/public.sock").display(),
        root.join("run/internal.sock").display(),
        secret_path.display()
    );
    let config = Config::from_toml_str(&toml).expect("valid SCAS config");
    let paths = ScasPaths {
        state_dir: state_dir.clone(),
        archive_dir: state_dir.join("archive"),
        database_path: state_dir.join("scas.db"),
        update_log_path: state_dir.join("update.log"),
        reports_dir: state_dir.join("reports"),
    };
    let app = build_role_app_with_scas(config, Some(paths)).expect("build SCAS app");
    assert!(app.state.scas_runtime().is_some());
    assert_eq!(
        app.state.scas_paths().expect("paths").database_path,
        state_dir.join("scas.db")
    );
    let reports_dir = state_dir.join("reports");
    Fixture {
        _dir: TempDir::new().expect("unused"),
        app,
        state_dir,
        reports_dir,
    }
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let mut fx = build_app(&root);
    fx._dir = dir;
    fx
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

fn post_json(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("POST")
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON body")
}

fn report_fixture() -> Value {
    json!({
        "generated_at": "2026-12-15T10:00:00+00:00",
        "inputs": {
            "verz_old": "/srv/state/ais/Verzeichnisse.pdf",
            "verz_new": null,
            "new_source": "latest",
            "ais_version": "AIS-N2-2026-04"
        },
        "specs": [],
        "refinements": [
            {
                "refinement_id": "AIS-33117-001",
                "doc_number": "33.117",
                "db_doc_number": "33117",
                "section_nr": "4.2.3",
                "test_name": "TC, \"quoted\"\nline",
                "valid_as_of": "2026-04-01",
                "old_ver": "17.0.0",
                "new_ver": "17.1.0",
                "old_doc": "33117-k10",
                "new_doc": "33117-k20",
                "baseline_changed": true,
                "verdict": "still_open",
                "truncated": false
            },
            {
                "refinement_id": "AIS-33117-002",
                "baseline_changed": false,
                "verdict": "covered_different",
                "truncated": true
            }
        ],
        "non_scas": [],
        "warnings": ["one warning"]
    })
}

#[tokio::test]
async fn internal_report_endpoints_serve_json_markdown_and_csv() {
    let fx = fixture();
    fs::create_dir_all(&fx.reports_dir).expect("reports dir");
    let report = report_fixture();
    let json_text = serde_json::to_string(&report).expect("serialize report");
    fs::write(fx.reports_dir.join(LATEST_JSON_FILENAME), &json_text).expect("write json");
    let markdown = "# AIS report\n\nbody\n";
    fs::write(fx.reports_dir.join(LATEST_MARKDOWN_FILENAME), markdown).expect("write md");

    let (status, headers, body) = send(
        &fx.app.internal,
        get("/internal/v1/scas/reports/latest.json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    assert_eq!(String::from_utf8(body).unwrap(), json_text);

    let (status, headers, body) =
        send(&fx.app.internal, get("/internal/v1/scas/reports/latest.md")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/markdown; charset=utf-8"
    );
    assert_eq!(String::from_utf8(body).unwrap(), markdown);

    let (status, headers, body) = send(
        &fx.app.internal,
        get("/internal/v1/scas/reports/refinements.csv"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"ais-n2-refinements.csv\""
    );
    let csv = String::from_utf8(body).unwrap();
    let expected = concat!(
        "refinement_id,doc_number,db_doc_number,section_nr,test_name,valid_as_of,old_ver,new_ver,old_doc,new_doc,baseline_changed,verdict,verdict_label,truncated\r\n",
        "AIS-33117-001,33.117,33117,4.2.3,\"TC, \"\"quoted\"\"\nline\",2026-04-01,17.0.0,17.1.0,33117-k10,33117-k20,true,still_open,KEEP_AS_IS,false\r\n",
        "AIS-33117-002,,,,,,,,,,false,covered_different,covered_different,true\r\n",
    );
    assert_eq!(csv, expected);
}

#[tokio::test]
async fn internal_report_endpoints_404_on_missing_or_invalid_files() {
    let fx = fixture();
    let router = &fx.app.internal;
    for path in [
        "/internal/v1/scas/reports/latest.json",
        "/internal/v1/scas/reports/latest.md",
        "/internal/v1/scas/reports/refinements.csv",
    ] {
        let (status, _, _) = send(router, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "missing {path}");
    }

    fs::create_dir_all(&fx.reports_dir).expect("reports dir");
    fs::write(fx.reports_dir.join(LATEST_JSON_FILENAME), "{not json").expect("invalid json");
    fs::write(fx.reports_dir.join(LATEST_MARKDOWN_FILENAME), [0xff, 0xfe]).expect("invalid utf8");
    for path in [
        "/internal/v1/scas/reports/latest.json",
        "/internal/v1/scas/reports/latest.md",
        "/internal/v1/scas/reports/refinements.csv",
    ] {
        let (status, _, _) = send(router, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "invalid {path}");
    }

    fs::write(fx.reports_dir.join(LATEST_JSON_FILENAME), "[]").expect("array json");
    let (status, _, _) = send(router, get("/internal/v1/scas/reports/latest.json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(router, get("/internal/v1/scas/reports/refinements.csv")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn internal_scas_routes_are_not_mounted_publicly() {
    let fx = fixture();
    let public = fx.app.public.clone().expect("SCAS public router");
    for path in [
        "/internal/v1/scas/reports/latest.json",
        "/internal/v1/scas/reports/latest.md",
        "/internal/v1/scas/reports/refinements.csv",
        "/internal/v1/scas/operations",
    ] {
        let (status, _, _) = send(&public, get(path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public leak {path}");
    }
    let (status, _, _) = send(
        &public,
        post_json("/internal/v1/scas/operations/ais-report-update", "{}"),
    )
    .await;
    assert_ne!(status, StatusCode::ACCEPTED);
    assert_ne!(status, StatusCode::OK);
}

fn create_report_db(path: &Path) {
    let conn = Connection::open(path).expect("open db");
    conn.execute_batch(CORE_SCHEMA).expect("schema");
    for (doc_id, mid) in [("33999-j10", 1), ("33999-j20", 2)] {
        conn.execute(
            "INSERT INTO doc VALUES(?1,?2,?3,?4,?5,?6)",
            params![doc_id, "33999", "FictionalNF", 19, mid, 0],
        )
        .expect("doc");
    }
    let rows = [
        (
            "t-old-fancy",
            "33999-j10",
            "4.2.9.1",
            "TC_FANCY",
            "Verify the old thing works and the",
        ),
        (
            "t-new-fancy",
            "33999-j20",
            "4.2.9.1",
            "TC_FANCY",
            "Verify the extra thing helps.",
        ),
        (
            "t-old-other",
            "33999-j10",
            "4.2.9.2",
            "TC_OTHER",
            "Verify the other old thing.",
        ),
        (
            "t-new-other",
            "33999-j20",
            "4.2.9.2",
            "TC_OTHER",
            "Verify the other old thing.",
        ),
    ];
    for (test_id, doc_id, section, name, purpose) in rows {
        conn.execute(
            "INSERT INTO test VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                test_id,
                section,
                "Title",
                "",
                name,
                "Req",
                "TS 33.999",
                "desc",
                purpose,
                "None.",
                "Do it.",
                "Works.",
                "Shot."
            ],
        )
        .expect("test");
        conn.execute(
            "INSERT INTO test_to_doc VALUES(?1,?2)",
            params![doc_id, test_id],
        )
        .expect("link");
    }
}

fn pdf_text(y: f64, text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    format!("BT /F3 11 Tf 1 0 0 1 72 {y} Tm ({escaped}) Tj ET\n")
}

fn raw_pdf_bytes(pages: &[String]) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        Vec::new(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    ];
    let mut page_ids = Vec::new();
    for content in pages {
        let page_id = objects.len() + 1;
        let content_id = page_id + 1;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] \
                 /Resources << /Font << /F1 3 0 R /F2 4 0 R /F3 5 0 R >> >> \
                 /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content.len(),
                content
            )
            .into_bytes(),
        );
        page_ids.push(page_id);
    }
    let kids = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    objects[1] = format!(
        "<< /Type /Pages /Kids [{kids}] /Count {} >>",
        page_ids.len()
    )
    .into_bytes();
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = vec![0usize];
    for (index, object) in objects.iter().enumerate() {
        let id = index + 1;
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(object);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_offset = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets.iter().skip(1) {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn filler_pages() -> Vec<String> {
    let mut pages = Vec::new();
    for page in 0..28 {
        let mut content = String::new();
        for line in 0..4 {
            content.push_str(&pdf_text(
                800.0 - (line as f64) * 40.0,
                &format!("padding filler page {page}-{line} lorem ipsum dolor sit amet consectetur adipiscing elit"),
            ));
        }
        pages.push(content);
    }
    pages
}

fn ais_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    let lines = [
        "AIS-N2 Version 9.9 vom 01.01.2030",
        "2.3 SCAS refinements",
        "2.3.1 TS 33.999 (Fictional)",
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
        "Section 4.2.9.1 Fancy things",
        "Valid as of SCAS version: 19.1.0",
        "Test Name: TC_FANCY",
        "Purpose:",
        "Verify the old thing works and the extra thing helps.",
        "Pre-Conditions: None.",
        "Execution Steps: 1) Do the step.",
        "Expected Results: It works.",
        "Expected format of evidence: Screenshot.",
        "2.3.1.2 Refinement ID R_33.999_4.2.9.2",
        "Section 4.2.9.2 Other things",
        "Valid as of SCAS version: 19.1.0",
        "Test Name: TC_OTHER",
        "Purpose:",
        "Verify the other old thing.",
        "Execution Steps: 1) Do other step.",
        "2.4 Definitionen des Evaluierungsprozesses",
    ];
    let mut y = 800.0;
    for line in lines {
        content.push_str(&pdf_text(y, line));
        y -= 18.0;
    }
    let mut pages = vec![content];
    pages.extend(filler_pages());
    raw_pdf_bytes(&pages)
}

fn verz_pdf_bytes() -> Vec<u8> {
    let mut content = String::new();
    let lines = [
        "3.1.2.5.5 VB-Produkte.PD Technische Spezifikationen, SCAS-Tests",
        "TS 33.999 Fictional SCAS 19.1.0 https://www.3gpp.org/ftp/Specs/archive/33_series/33.999",
        "3.1.3 Verzeichnis",
    ];
    let mut y = 790.0;
    for line in lines {
        content.push_str(&pdf_text(y, line));
        y -= 24.0;
    }
    let mut pages = vec![content];
    pages.extend(filler_pages());
    raw_pdf_bytes(&pages)
}

#[tokio::test]
async fn internal_operation_endpoints_validate_submit_persist_and_report_status() {
    let fx = fixture();
    create_report_db(&fx.state_dir.join("scas.db"));
    fs::create_dir_all(fx.state_dir.join("ais")).expect("ais dir");
    fs::write(
        fx.state_dir.join("ais").join(AIS_PDF_FILENAME),
        ais_pdf_bytes(),
    )
    .expect("ais pdf");
    fs::write(
        fx.state_dir.join("ais").join(VERZEICHNISSE_FILENAME),
        verz_pdf_bytes(),
    )
    .expect("verz pdf");

    let router = &fx.app.internal;
    let (status, _, body) = send(
        router,
        post_json(
            "/internal/v1/scas/operations/ais-report-update",
            r#"{"unknown":true}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_request");

    let (status, _, _) = send(
        router,
        post_json("/internal/v1/scas/operations/ais-report-update", "{bad"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A held resource lock returns a typed 409 busy response.
    let runtime = fx.app.state.scas_runtime().expect("runtime").clone();
    let lock = ResourceLock::try_acquire(runtime.runner().lock_dir(), SCAS_DATABASE_RESOURCE)
        .expect("lock")
        .expect("lock acquired");
    let (status, _, body) = send(
        router,
        post_json(
            "/internal/v1/scas/operations/ais-report-update",
            r#"{"download":false,"check_latest":false}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let busy = json_body(&body);
    assert_eq!(busy["error"], "busy");
    assert_eq!(busy["resource"], SCAS_DATABASE_RESOURCE);
    drop(lock);

    let (status, _, body) = send(
        router,
        post_json(
            "/internal/v1/scas/operations/ais-report-update",
            r#"{"download":false,"check_latest":false,"generated_at":"2026-12-15T10:00:00+00:00"}"#,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let operation = json_body(&body);
    let id = operation["id"].as_i64().expect("operation id");
    assert!(id > 0);
    assert_eq!(operation["kind"], "scas.ais_report_update");
    assert!(operation["status"].is_string());

    let finished = runtime
        .wait(id, Duration::from_secs(20))
        .expect("wait")
        .expect("terminal operation");
    assert_eq!(finished.status.as_str(), "succeeded", "{finished:?}");
    assert!(fx.reports_dir.join(LATEST_JSON_FILENAME).is_file());
    assert!(fx.reports_dir.join(LATEST_MARKDOWN_FILENAME).is_file());
    assert!(fx.state_dir.join("update.log").is_file());

    let (status, _, body) = send(router, get(&format!("/internal/v1/scas/operations/{id}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(&body)["id"], id);

    let (status, _, body) = send(router, get("/internal/v1/scas/operations?limit=10")).await;
    assert_eq!(status, StatusCode::OK);
    let listed = json_body(&body);
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["operations"][0]["id"], id);

    let (status, _, _) = send(router, get("/internal/v1/scas/operations/99999")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(router, get("/internal/v1/scas/operations/nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let events = runtime
        .events_for_operation(id, 100)
        .expect("operation events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ais_report.succeeded"));

    // The report endpoints now serve the generated report.
    let (status, _, _) = send(router, get("/internal/v1/scas/reports/latest.json")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(router, get("/internal/v1/scas/reports/refinements.csv")).await;
    assert_eq!(status, StatusCode::OK);

    // The update endpoint rejects unknown fields with a typed 400.
    let (status, _, body) = send(
        router,
        post_json("/internal/v1/scas/operations/update", r#"{"bogus":1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&body)["error"], "invalid_request");
}
