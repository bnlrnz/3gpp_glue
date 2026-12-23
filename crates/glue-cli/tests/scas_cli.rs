//! Offline process-level tests for `glue scas ...` CLI commands.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use glue_3gpp::downloader::archive::{extract_spec, ZipLimits};
use glue_core::OperationStatus;
use glue_scas::control::ScasControlStore;
use glue_scas::parser::{parse_ir_with_doc_file, parse_text, ScasDocument};
use glue_scas::tables::{
    ais_table, details_table, overview_table, pytest_stubs, render_export, ExportKind,
};
use glue_scas::zip_ingest::select_document;
use glue_scas::{parse_docx_file, parse_pdf_file, DocumentIr};
use tempfile::tempdir;

fn glue() -> &'static str {
    env!("CARGO_BIN_EXE_glue")
}

fn fixture_zip() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/operations/33129-1-020.zip")
}

fn fixture_ir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/scas/ir")
        .join(name)
}

fn run_glue(args: &[&str]) -> Output {
    Command::new(glue()).args(args).output().expect("run glue")
}

const SAMPLE_MD: &str = "\
### 4.2.1 Registration
Requirement Name: Registration requirement
Requirement Reference: TS 33.501
Requirement Description: The UE shall register.
Threat Reference: TR 33.926
Test Name: TC_REG_001
Purpose: Check registration
Pre-Conditions: UE is powered on
Execution Steps: Step 1
Expected Results: Registration accepted
Expected format of evidence: PCAP
##### Annex A
";

fn sample_document(doc_file: &str) -> ScasDocument {
    parse_text(SAMPLE_MD, doc_file).document
}

fn fixture_zip_document(zip: &Path, stem: &str) -> ScasDocument {
    let work = tempdir().expect("tempdir for extraction");
    let extracted = extract_spec(zip, work.path(), &ZipLimits::default()).expect("extract zip");
    let names: Vec<String> = extracted
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && !entry.is_junk)
        .map(|entry| entry.name.clone())
        .collect();
    let chosen = select_document(&names, stem).expect("select document");
    let index = extracted
        .members
        .iter()
        .position(|member| member == &chosen)
        .expect("chosen member");
    let ir = parse_docx_file(&extracted.paths[index]).expect("parse docx");
    parse_ir_with_doc_file(&ir, format!("{stem}.md")).document
}

fn last_stub_map(document: &ScasDocument) -> BTreeMap<PathBuf, String> {
    let mut contents = BTreeMap::new();
    for stub in pytest_stubs(document).expect("generate stubs") {
        contents.insert(stub.relative_path, stub.contents);
    }
    contents
}

#[test]
fn scas_ingest_and_report_commands_write_role_state_and_logs() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let update_log = dir.path().join("update.log");
    let output = Command::new(glue())
        .args(["scas", "ingest", "-d"])
        .arg(fixture_zip())
        .arg("--db")
        .arg(&db_path)
        .arg("--update-log")
        .arg(&update_log)
        .output()
        .expect("run glue scas ingest");
    assert!(
        output.status.success(),
        "ingest failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ingested"), "stdout: {stdout}");
    assert!(stdout.contains("33129-1-020"), "stdout: {stdout}");
    assert!(
        stdout.contains("1 archive(s): 1 succeeded, 0 failed"),
        "{stdout}"
    );
    assert!(db_path.is_file());
    assert!(dir.path().join("operations.db").is_file());
    assert!(dir.path().join("locks").is_dir());
    let log_text = fs::read_to_string(&update_log).expect("read update log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("ingested"));

    // The CLI wrote a persisted succeeded operation and SCAS event.
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let operations = store.list_operations(10).expect("operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].kind, "scas.ingest");
    assert_eq!(operations[0].status, OperationStatus::Succeeded);
    let events = store.list_events_after(0, 100).expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.succeeded"));
    assert!(events.iter().all(|event| event.source == "scas"));

    let old_verz = dir.path().join("old.csv");
    fs::write(&old_verz, "spec,version\nTS 33.117,19.0.0\n").expect("write csv");
    let report_md = dir.path().join("reports").join("report.md");
    let report_json = dir.path().join("reports").join("report.json");
    let output = Command::new(glue())
        .args(["scas", "report", "--db"])
        .arg(&db_path)
        .arg("--verz-old")
        .arg(&old_verz)
        .arg("--no-check-latest")
        .arg("--out")
        .arg(&report_md)
        .arg("--json")
        .arg(&report_json)
        .arg("--update-log")
        .arg(&update_log)
        .output()
        .expect("run glue scas report");
    assert!(
        output.status.success(),
        "report failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("wrote"), "stdout: {stdout}");
    assert!(stdout.contains("warnings="), "stdout: {stdout}");
    assert!(report_md.is_file());
    let json_text = fs::read_to_string(&report_json).expect("read report json");
    assert!(json_text.ends_with('\n'));
    let log_text = fs::read_to_string(&update_log).expect("read update log");
    assert!(log_text.contains("wrote"));
}

#[test]
fn scas_update_command_rebuilds_database_and_creates_backup() {
    let dir = tempdir().expect("tempdir");
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir).expect("archive dir");
    fs::copy(fixture_zip(), archive_dir.join("33129-1-020.zip")).expect("copy fixture zip");
    let db_path = dir.path().join("scas.db");

    let run = || {
        Command::new(glue())
            .args(["scas", "update", "--db"])
            .arg(&db_path)
            .arg("--archive-dir")
            .arg(&archive_dir)
            .output()
            .expect("run glue scas update")
    };
    let output = run();
    assert!(
        output.status.success(),
        "update failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SCAS database rebuilt at"), "{stdout}");
    assert!(stdout.contains("documents=1"), "{stdout}");
    assert!(
        stdout.contains("zips: 1 processed, 1 succeeded, 0 failed"),
        "{stdout}"
    );
    assert!(db_path.is_file());
    assert!(!dir.path().join("scas.db.bak").exists());
    let log_text = fs::read_to_string(dir.path().join("update.log")).expect("read log");
    assert!(log_text.contains("[INFO ]"));
    assert!(log_text.contains("SCAS database rebuilt at"));

    let output = run();
    assert!(output.status.success());
    assert!(dir.path().join("scas.db.bak").is_file());
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let events = store.list_events_after(0, 100).expect("events");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "scas.update.succeeded")
            .count(),
        2
    );
}

#[test]
fn scas_cli_reports_typed_runtime_failures_and_usage_errors() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("scas.db");
    let missing = dir.path().join("missing.zip");
    let output = Command::new(glue())
        .args(["scas", "ingest", "-d"])
        .arg(&missing)
        .arg("--db")
        .arg(&db_path)
        .output()
        .expect("run failing ingest");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
    assert!(!db_path.exists());
    // Failed operation row/event persisted.
    let store = ScasControlStore::open(dir.path().join("operations.db")).expect("control store");
    let operations = store.list_operations(10).expect("operations");
    assert_eq!(operations[0].status, OperationStatus::Failed);
    let events = store.list_events_after(0, 100).expect("events");
    assert!(events
        .iter()
        .any(|event| event.kind == "scas.ingest.failed"));

    let output = Command::new(glue())
        .args(["scas", "ingest", "--db"])
        .arg(&db_path)
        .output()
        .expect("run usage error");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));

    let output = Command::new(glue())
        .args(["scas", "--help"])
        .output()
        .expect("run help");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("glue scas ingest"));
}

#[test]
fn scas_tables_exports_markdown_stdout_matches_library_and_flags() {
    let dir = tempdir().expect("tempdir");
    let md_path = dir.path().join("33511-h00.md");
    fs::write(&md_path, SAMPLE_MD).expect("write markdown fixture");
    let md = md_path.to_str().expect("utf8 path");
    let document = sample_document("33511-h00.md");

    for (flag, expected) in [
        ("-ot", overview_table(&document)),
        ("--overview_table", overview_table(&document)),
        ("--overview", overview_table(&document)),
        ("-dt", details_table(&document)),
        ("--detailed_table", details_table(&document)),
        ("-aist", ais_table(&document)),
        ("--ais_table", ais_table(&document)),
    ] {
        let output = run_glue(&["scas", "tables", flag, md]);
        assert!(
            output.status.success(),
            "flag {flag} failed: status={:?}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
        assert_eq!(stdout, expected, "output mismatch for {flag}");
    }

    // Multiple flags always emit in the legacy overview -> details -> AIS order.
    let output = run_glue(&["scas", "tables", "-aist", "-ot", "-dt", md]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let expected = format!(
        "{}{}{}",
        overview_table(&document),
        details_table(&document),
        ais_table(&document)
    );
    assert_eq!(stdout, expected);

    // Legacy alias with explicit flags prints to stdout unless --out-dir is set.
    let output = run_glue(&["scas", "zip2tables", "-ot", md]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("utf8 stdout"),
        overview_table(&document)
    );

    // With no flags the alias reproduces zip2tables.py: overview + detail
    // files written into the current directory.
    let alias_dir = tempdir().expect("tempdir");
    let alias_md = alias_dir.path().join("33511-h00.md");
    fs::write(&alias_md, SAMPLE_MD).expect("write alias markdown");
    let output = Command::new(glue())
        .current_dir(alias_dir.path())
        .args(["scas", "zip2tables", "33511-h00.md"])
        .output()
        .expect("run glue scas zip2tables");
    assert!(
        output.status.success(),
        "zip2tables alias failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(alias_dir.path().join("33511-h00_overview.md"))
            .expect("read alias overview file"),
        overview_table(&document)
    );
    assert_eq!(
        fs::read_to_string(alias_dir.path().join("33511-h00_detail.md"))
            .expect("read alias detail file"),
        details_table(&document)
    );
    assert!(!alias_dir.path().join("33511-h00_ais.md").exists());
}

#[test]
fn scas_tables_out_dir_writes_docx_exports_and_overwrites() {
    let dir = tempdir().expect("tempdir");
    let docx = dir.path().join("33511-h00.docx");
    fs::copy(fixture_ir("docx_sample.docx"), &docx).expect("copy docx fixture");
    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("create out dir");
    let ir = parse_docx_file(&docx).expect("parse docx");
    let document = parse_ir_with_doc_file(&ir, "33511-h00.md").document;

    let expected_files = [
        ("33511-h00_overview.md", ExportKind::OverviewTable),
        ("33511-h00_detail.md", ExportKind::DetailsTable),
        ("33511-h00_ais.md", ExportKind::AisTable),
    ];
    for (name, _) in expected_files {
        fs::write(out_dir.join(name), "stale contents\n").expect("write stale export");
    }

    let output = Command::new(glue())
        .args(["scas", "tables", "-ot", "-dt", "-aist", "--out-dir"])
        .arg(&out_dir)
        .arg(&docx)
        .output()
        .expect("run glue scas tables");
    assert!(
        output.status.success(),
        "tables --out-dir failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for (name, kind) in expected_files {
        let path = out_dir.join(name);
        assert!(stdout.contains("wrote"), "stdout: {stdout}");
        assert_eq!(
            fs::read_to_string(&path).expect("read export"),
            render_export(&document, kind),
            "mismatch for {name}"
        );
    }

    // Re-running deterministically overwrites the same files.
    let overview_path = out_dir.join("33511-h00_overview.md");
    fs::write(&overview_path, "mutated\n").expect("mutate export");
    let output = Command::new(glue())
        .args(["scas", "tables", "-ot", "--out_dir"])
        .arg(&out_dir)
        .arg(&docx)
        .output()
        .expect("rerun glue scas tables");
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(&overview_path).expect("read overwritten export"),
        overview_table(&document)
    );
}

#[test]
fn scas_debug_exports_accept_zip_and_directory_inputs() {
    let dir = tempdir().expect("tempdir");
    let zip = fixture_zip();
    let zip_stem = "33129-1-020";
    let expected_zip_document = fixture_zip_document(&zip, zip_stem);

    // ZIP archive with the legacy `-d`/`--zip` selector prints to stdout.
    let output = Command::new(glue())
        .args(["scas", "tables", "-d"])
        .arg(&zip)
        .arg("-ot")
        .output()
        .expect("run glue scas tables -d");
    assert!(
        output.status.success(),
        "tables zip failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("utf8 stdout"),
        overview_table(&expected_zip_document)
    );

    // pytest-stub from the ZIP archive writes the exact library stubs.
    let stub_out = dir.path().join("zip-stubs");
    let output = Command::new(glue())
        .args(["scas", "pytest-stub", "--zip"])
        .arg(&zip)
        .arg("--out-dir")
        .arg(&stub_out)
        .output()
        .expect("run glue scas pytest-stub -d");
    assert!(
        output.status.success(),
        "pytest-stub zip failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let expected_stubs = last_stub_map(&expected_zip_document);
    assert!(!expected_stubs.is_empty());
    for (relative, contents) in &expected_stubs {
        assert_eq!(
            fs::read_to_string(stub_out.join(relative)).expect("read generated stub"),
            *contents
        );
    }

    // Directory input (`-f`) processes every ZIP in sorted order.
    let zips_dir = dir.path().join("zips");
    fs::create_dir_all(&zips_dir).expect("create zips dir");
    for stem in [zip_stem, "33511-h00"] {
        fs::copy(&zip, zips_dir.join(format!("{stem}.zip"))).expect("copy zip fixture");
    }
    fs::write(zips_dir.join("ignored.txt"), "not a zip").expect("write ignored file");

    let tables_out = dir.path().join("dir-tables");
    let output = Command::new(glue())
        .args(["scas", "tables", "-ot", "--out-dir"])
        .arg(&tables_out)
        .arg("-f")
        .arg(&zips_dir)
        .output()
        .expect("run glue scas tables -f");
    assert!(
        output.status.success(),
        "tables dir failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    for stem in [zip_stem, "33511-h00"] {
        let expected_document = fixture_zip_document(&zips_dir.join(format!("{stem}.zip")), stem);
        assert_eq!(
            fs::read_to_string(tables_out.join(format!("{stem}_overview.md")))
                .expect("read directory table export"),
            overview_table(&expected_document)
        );
    }

    let dir_stubs = dir.path().join("dir-stubs");
    let output = Command::new(glue())
        .args(["scas", "zip2pyteststub", "-p", "-f"])
        .arg(&zips_dir)
        .arg("--out-dir")
        .arg(&dir_stubs)
        .output()
        .expect("run glue scas zip2pyteststub -f");
    assert!(
        output.status.success(),
        "pytest-stub dir failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected_dir_stubs = BTreeMap::new();
    // Directory archives are processed in sorted order; later writes win for
    // duplicate relative paths just like the legacy wrapper.
    for stem in [zip_stem, "33511-h00"] {
        let expected_document = fixture_zip_document(&zips_dir.join(format!("{stem}.zip")), stem);
        expected_dir_stubs.extend(last_stub_map(&expected_document));
    }
    assert!(!expected_dir_stubs.is_empty());
    for (relative, contents) in &expected_dir_stubs {
        assert_eq!(
            fs::read_to_string(dir_stubs.join(relative)).expect("read directory stub"),
            *contents
        );
    }
}

#[test]
fn scas_debug_exports_accept_pdf_and_ir_json_documents() {
    let dir = tempdir().expect("tempdir");
    let pdf = fixture_ir("etsi_sample.pdf");
    let pdf_ir = parse_pdf_file(&pdf).expect("parse pdf fixture");
    let expected_pdf = parse_ir_with_doc_file(&pdf_ir, "etsi_sample.md").document;
    let output = Command::new(glue())
        .args(["scas", "tables", "--ais"])
        .arg(&pdf)
        .output()
        .expect("run glue scas tables pdf");
    assert!(
        output.status.success(),
        "tables pdf failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("utf8 stdout"),
        ais_table(&expected_pdf)
    );

    let json = fixture_ir("docx_sample.ir.json");
    let json_ir: DocumentIr =
        serde_json::from_slice(&fs::read(&json).expect("read IR json")).expect("parse IR json");
    let expected_json = parse_ir_with_doc_file(&json_ir, "docx_sample.md").document;
    let out_dir = dir.path().join("json-out");
    let output = Command::new(glue())
        .args(["scas", "tables", "-ot", "--out-dir"])
        .arg(&out_dir)
        .arg(&json)
        .output()
        .expect("run glue scas tables json");
    assert!(
        output.status.success(),
        "tables json failed: status={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(out_dir.join("docx_sample_overview.md")).expect("read json export"),
        overview_table(&expected_json)
    );
}

#[test]
fn scas_pytest_stub_markdown_defaults_to_cwd_and_alias_writes_out_dir() {
    let dir = tempdir().expect("tempdir");
    fs::write(dir.path().join("33511-h00.md"), SAMPLE_MD).expect("write markdown fixture");
    let document = sample_document("33511-h00.md");
    let expected_stubs = last_stub_map(&document);

    let output = Command::new(glue())
        .current_dir(dir.path())
        .args(["scas", "pytest-stub", "-p", "33511-h00.md"])
        .output()
        .expect("run glue scas pytest-stub");
    assert!(
        output.status.success(),
        "pytest-stub failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for (relative, contents) in &expected_stubs {
        assert_eq!(
            fs::read_to_string(dir.path().join(relative)).expect("read default stub"),
            *contents
        );
    }
    assert!(
        relative_stub_path_present(&expected_stubs),
        "expected Rel_17/33511_gNB stub path"
    );

    let out_dir = dir.path().join("alias-out");
    let output = Command::new(glue())
        .current_dir(dir.path())
        .args(["scas", "zip2pyteststub", "33511-h00.md", "--out-dir"])
        .arg(&out_dir)
        .output()
        .expect("run glue scas zip2pyteststub");
    assert!(output.status.success());
    for (relative, contents) in &expected_stubs {
        assert_eq!(
            fs::read_to_string(out_dir.join(relative)).expect("read alias stub"),
            *contents
        );
    }
}

fn relative_stub_path_present(stubs: &BTreeMap<PathBuf, String>) -> bool {
    stubs.contains_key(&PathBuf::from("Rel_17/33511_gNB/test_33511_h00_4_2_1.py"))
}

#[cfg(unix)]
#[test]
fn scas_debug_exports_reject_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().expect("tempdir");
    let md_path = dir.path().join("33511-h00.md");
    fs::write(&md_path, SAMPLE_MD).expect("write markdown fixture");
    let outside = tempdir().expect("outside tempdir");

    let stub_out = dir.path().join("stub-out");
    fs::create_dir_all(&stub_out).expect("create stub out");
    symlink(outside.path(), stub_out.join("Rel_17")).expect("symlink parent escape");
    let output = Command::new(glue())
        .args(["scas", "pytest-stub", "--out-dir"])
        .arg(&stub_out)
        .arg(&md_path)
        .output()
        .expect("run symlink pytest-stub");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("error:"),
        "stderr should report the symlink escape"
    );
    assert!(!outside.path().join("33511_gNB").exists());

    let table_out = dir.path().join("table-out");
    fs::create_dir_all(&table_out).expect("create table out");
    let outside_target = outside.path().join("overview-target.md");
    fs::write(&outside_target, "untouched\n").expect("write outside file");
    symlink(&outside_target, table_out.join("33511-h00_overview.md"))
        .expect("symlink target escape");
    let output = Command::new(glue())
        .args(["scas", "tables", "-ot", "--out-dir"])
        .arg(&table_out)
        .arg(&md_path)
        .output()
        .expect("run symlink tables");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(&outside_target).expect("read outside target"),
        "untouched\n"
    );
}

#[test]
fn scas_debug_cli_help_usage_and_typed_errors() {
    for args in [
        &["--help"][..],
        &["scas", "--help"][..],
        &["scas", "tables", "--help"][..],
        &["scas", "pytest-stub", "--help"][..],
    ] {
        let output = run_glue(args);
        assert!(output.status.success(), "help failed for {args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("glue scas tables"), "help: {stdout}");
        assert!(stdout.contains("glue scas pytest-stub"), "help: {stdout}");
    }

    let dir = tempdir().expect("tempdir");
    let md_path = dir.path().join("33511-h00.md");
    fs::write(&md_path, SAMPLE_MD).expect("write markdown fixture");

    let output = run_glue(&["scas", "tables", "-ot"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("missing input"), "stderr: {stderr}");
    assert!(stderr.contains("usage:"), "stderr: {stderr}");

    let output = run_glue(&["scas", "tables", md_path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing table selection"));

    let output = run_glue(&["scas", "tables", "-sql", md_path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("glue scas ingest"));

    let output = run_glue(&["scas", "pytest-stub"]);
    assert_eq!(output.status.code(), Some(2));

    let output = run_glue(&[
        "scas",
        "pytest-stub",
        "--unknown",
        md_path.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown option"));

    let output = run_glue(&[
        "scas",
        "tables",
        "-ot",
        "--db",
        "scas.db",
        md_path.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not use --db"));

    let missing = dir.path().join("missing.md");
    let output = run_glue(&["scas", "tables", "-ot", missing.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not exist"));

    let unsupported = dir.path().join("notes.bin");
    fs::write(&unsupported, b"not a known document").expect("write unsupported");
    let output = run_glue(&["scas", "tables", "-ot", unsupported.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unsupported SCAS debug document"),
        "{stderr}"
    );

    let empty_dir = dir.path().join("empty-zips");
    fs::create_dir_all(&empty_dir).expect("create empty dir");
    let output = run_glue(&["scas", "tables", "-ot", "-f", empty_dir.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no .zip archives found"));

    let bad_zip = dir.path().join("bad.zip");
    fs::write(&bad_zip, b"not a zip archive").expect("write invalid zip");
    let output = run_glue(&["scas", "pytest-stub", "-d", bad_zip.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("SCAS ZIP archive error"));

    // Legacy .doc needs LibreOffice; with an empty PATH it returns a clear
    // typed runtime error instead of dummy output.
    let doc_path = dir.path().join("33511-h00.doc");
    fs::write(&doc_path, b"legacy doc placeholder").expect("write doc placeholder");
    let output = Command::new(glue())
        .env("PATH", "")
        .args(["scas", "tables", "-ot"])
        .arg(&doc_path)
        .output()
        .expect("run legacy doc export");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires LibreOffice (`soffice`)"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty(), "no dummy table output expected");
}
