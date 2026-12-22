//! Repeatable synthetic heavy-operation benchmark for the SCAS role (S3-12).
//!
//! Generates a deterministic synthetic corpus offline, then measures:
//! 1. `zip_update`: safe ZIP/DOCX parsing + SCAS field parser + append-only DB
//!    ingestion + atomic temp-DB rebuild/validation/backup (`run_scas_update`).
//! 2. `ais_report_build`: synthetic AIS refinement rows (fields, strike/
//!    underline spans, links) + NESAS Markdown/JSON report build (`run_report`).
//!
//! Run with:
//!
//! `cargo run --release -p glue-scas --example scas_bench`
//!
//! Output is one `key=value` summary line per operation. Peak RSS is read from
//! Linux `/proc/self/status` (`VmHWM`). No network, LibreOffice or Python is
//! used.

use std::error::Error;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::time::Instant;

use glue_scas::ais_ingest::{dotted_doc_number, ensure_ais_schema};
use glue_scas::nesas::{NewSource, ReportOptions};
use glue_scas::operations::{run_report, run_scas_update, ReportRunOptions, ScasUpdateOptions};
use rusqlite::{params, Connection};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const FAMILIES: &[&str] = &[
    "33511", "33512", "33513", "33514", "33515", "33516", "33517", "33518", "33519", "33520",
    "33521", "33522", "33523", "33524", "33526", "33527", "33528", "33529", "33530", "33531",
];
const EDITIONS: &[&str] = &["h00", "h10", "j00", "j10"];
const SECTION_GROUPS: usize = 8;
const TESTS_PER_GROUP: usize = 8;
const REFINEMENTS_PER_FAMILY: usize = 2;

const RSS_TARGET_MIB: f64 = 300.0;

fn main() -> Result<(), Box<dyn Error>> {
    let docs = FAMILIES.len() * EDITIONS.len();
    let tests_per_doc = SECTION_GROUPS * TESTS_PER_GROUP;
    let total_tests = docs * tests_per_doc;
    let refinements = FAMILIES.len() * REFINEMENTS_PER_FAMILY;

    let dir = tempdir()?;
    let archive_dir = dir.path().join("archive");
    fs::create_dir_all(&archive_dir)?;
    generate_zip_dataset(&archive_dir, docs, tests_per_doc)?;

    println!(
        "dataset=synthetic_scas_zip_ais docs={docs} tests={total_tests} families={} editions_per_family={} tests_per_doc={tests_per_doc} ais_refinements={refinements}",
        FAMILIES.len(),
        EDITIONS.len()
    );

    let db_path = dir.path().join("scas.db");
    let log_path = dir.path().join("update.log");
    let update_options = ScasUpdateOptions {
        archive_dir: archive_dir.clone(),
        update_log_path: Some(log_path),
        discover_soffice: false,
        ..ScasUpdateOptions::default()
    };
    let started = Instant::now();
    let update = run_scas_update(&db_path, &update_options)?;
    let zip_elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if update.validation.doc_count != docs as u64 || update.zip_failed != 0 {
        return Err(format!(
            "zip_update validation failed: docs={} expected_docs={docs} failed={} errors={:?}",
            update.validation.doc_count, update.zip_failed, update.warnings
        )
        .into());
    }
    if update.validation.test_count != total_tests as u64 {
        return Err(format!(
            "zip_update test count mismatch: tests={} expected={total_tests}",
            update.validation.test_count
        )
        .into());
    }
    let peak_after_zip = peak_rss_mib().ok_or("peak RSS unavailable from /proc/self/status")?;
    println!(
        "operation=zip_update docs={} tests={} elapsed_ms={zip_elapsed_ms:.2} peak_rss_mib={peak_after_zip:.2}",
        update.validation.doc_count, update.validation.test_count
    );

    seed_ais_refinements(&db_path, refinements)?;

    let verz_csv = dir.path().join("verzeichnisse.csv");
    write_verzeichnisse_csv(&verz_csv)?;
    let out_md = dir.path().join("reports").join("latest.md");
    let out_json = dir.path().join("reports").join("latest.json");
    let report_options = ReportRunOptions {
        report: ReportOptions {
            verz_old_path: verz_csv,
            new_source: NewSource::Latest,
            generated_at: Some("bench".to_owned()),
            ..ReportOptions::default()
        },
        out_path: out_md.clone(),
        json_path: Some(out_json.clone()),
        check_latest: false,
        latest_lookup: None,
        oneshot: None,
    };
    let started = Instant::now();
    let report = run_report(&db_path, &report_options)?;
    let report_elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if report.refinement_count != refinements {
        return Err(format!(
            "ais_report_build refinement count mismatch: got={} expected={refinements}",
            report.refinement_count
        )
        .into());
    }
    if report.spec_count != FAMILIES.len() {
        return Err(format!(
            "ais_report_build spec count mismatch: got={} expected={}",
            report.spec_count,
            FAMILIES.len()
        )
        .into());
    }
    if !out_md.is_file() || !out_json.is_file() {
        return Err("ais_report_build did not write Markdown and JSON outputs".into());
    }
    let peak_after_report = peak_rss_mib().ok_or("peak RSS unavailable from /proc/self/status")?;
    println!(
        "operation=ais_report_build docs={} tests={} refinements={} elapsed_ms={report_elapsed_ms:.2} peak_rss_mib={peak_after_report:.2} warnings={} verdicts={}",
        update.validation.doc_count,
        update.validation.test_count,
        report.refinement_count,
        report.warning_count,
        serde_json::to_string(&report.verdict_counts)?
    );

    let within_target = peak_after_report <= RSS_TARGET_MIB;
    println!(
        "rss_target_mib={RSS_TARGET_MIB:.0} final_peak_rss_mib={peak_after_report:.2} rss_within_target={within_target} benchmark_ok=true"
    );
    if !within_target {
        eprintln!(
            "warning: final peak RSS {peak_after_report:.2} MiB exceeds the {RSS_TARGET_MIB:.0} MiB heavy-operation target"
        );
    }
    Ok(())
}

fn test_name(doc_number: &str, group: usize, case: usize) -> String {
    format!("TC_F{}_G{group}_C{case}", &doc_number[2..])
}

fn section_nr(group: usize, case: usize) -> String {
    format!("4.{group}.{case}")
}

fn edition_is_old(edition: &str) -> bool {
    edition.starts_with('h')
}

fn purpose_text(doc_number: &str, edition: &str, group: usize, case: usize) -> String {
    let test_name = test_name(doc_number, group, case);
    let old = edition_is_old(edition);
    if group == 1 && case == 1 {
        if old {
            format!("Verify the old behaviour for {test_name} in edition {edition}.")
        } else {
            format!("Verify the new behaviour for {test_name} in edition {edition}.")
        }
    } else if group == 1 && case == 2 {
        if old {
            format!("Verify the old wording for {test_name} in edition {edition}.")
        } else {
            format!("Verify the refined wording for {test_name} in edition {edition}.")
        }
    } else {
        format!("Verify the benchmark scenario for {test_name} in edition {edition}.")
    }
}

fn expected_result(doc_number: &str, group: usize, case: usize) -> String {
    format!(
        "The check for {} passes.",
        test_name(doc_number, group, case)
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn paragraph(text: &str) -> String {
    format!(
        "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
        xml_escape(text)
    )
}

fn heading3(text: &str) -> String {
    format!(
        "<w:p><w:pPr><w:pStyle w:val=\"Heading3\"/></w:pPr><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
        xml_escape(text)
    )
}

fn zip_container(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(DateTime::default());
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        writer.start_file(*name, options).expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip container").into_inner()
}

fn synthetic_docx(body: &str) -> Vec<u8> {
    let document_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}</w:body></w:document>\n"
    );
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="xml" ContentType="application/xml"/>
</Types>
"#;
    zip_container(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
    ])
}

fn build_document_body(doc_number: &str, edition: &str) -> String {
    let mut body = String::new();
    for group in 1..=SECTION_GROUPS {
        for case in 1..=TESTS_PER_GROUP {
            let nr = section_nr(group, case);
            let test_name = test_name(doc_number, group, case);
            let purpose = purpose_text(doc_number, edition, group, case);
            body.push_str(&heading3(&format!("{nr} Synthetic section {group}-{case}")));
            body.push_str(&paragraph(&format!("Requirement Name: Requirement {nr}")));
            body.push_str(&paragraph(&format!(
                "Requirement Reference: TS 33.999 [1], clause {nr}"
            )));
            body.push_str(&paragraph(&format!(
                "Requirement Description: Description for section {nr}."
            )));
            body.push_str(&paragraph(&format!("Threat References: Threat {nr}")));
            body.push_str(&paragraph(&format!("Test Name: {test_name}")));
            body.push_str(&paragraph(&format!("Purpose: {purpose}")));
            body.push_str(&paragraph("Pre-Conditions: Synthetic device is prepared."));
            body.push_str(&paragraph(&format!(
                "Execution Steps: 1) Run step one for {test_name}."
            )));
            body.push_str(&paragraph(&format!(
                "Expected Results: {}",
                expected_result(doc_number, group, case)
            )));
            body.push_str(&paragraph("Expected format of evidence: Screenshot."));
        }
    }
    body.push_str(&paragraph("## End"));
    body
}

fn generate_zip_dataset(
    archive_dir: &Path,
    expected_docs: usize,
    expected_tests_per_doc: usize,
) -> Result<(), Box<dyn Error>> {
    let mut generated_docs = 0_usize;
    for doc_number in FAMILIES {
        for edition in EDITIONS {
            let doc_id = format!("{doc_number}-{edition}");
            let body = build_document_body(doc_number, edition);
            if body.matches("Test Name:").count() != expected_tests_per_doc {
                return Err(format!("generated test count mismatch for {doc_id}").into());
            }
            let docx = synthetic_docx(&body);
            let member_name = format!("{doc_id}.docx");
            let archive = zip_container(&[(&member_name, docx.as_slice())]);
            fs::write(archive_dir.join(format!("{doc_id}.zip")), &archive)?;
            generated_docs += 1;
        }
    }
    if generated_docs != expected_docs {
        return Err(
            format!("generated doc count mismatch: {generated_docs} != {expected_docs}").into(),
        );
    }
    Ok(())
}

fn write_verzeichnisse_csv(path: &Path) -> Result<(), Box<dyn Error>> {
    let mut csv = String::from("spec,version\n");
    for doc_number in FAMILIES {
        let dotted = dotted_doc_number(doc_number);
        csv.push_str(&format!("TS {dotted},17.1.0\n"));
    }
    fs::write(path, csv)?;
    Ok(())
}

fn seed_ais_refinements(db_path: &Path, expected_refinements: usize) -> Result<(), Box<dyn Error>> {
    let conn = Connection::open(db_path)?;
    ensure_ais_schema(&conn)?;
    let version = "9.9";
    let sha = "benchmark-synthetic-ais-sha-9-9";
    conn.execute(
        "INSERT OR REPLACE INTO ais_doc(ais_version, ais_date, source_file, sha256) \
         VALUES(?1, '01.01.2030', 'synthetic://bench/AIS_N2.pdf', ?2)",
        params![version, sha],
    )?;

    let mut inserted = 0_usize;
    for doc_number in FAMILIES {
        let dotted = dotted_doc_number(doc_number);
        let old_doc_id = format!("{doc_number}-h10");
        let old_edition = "h10";
        let new_edition = "j10";
        for (group, case, refinement_suffix) in [(1, 1, "behaviour"), (1, 2, "wording")] {
            let test_name = test_name(doc_number, group, case);
            let nr = section_nr(group, case);
            let title = format!("Synthetic section {group}-{case}");
            let refinement_id = format!("R_{dotted}_{nr}");
            let old_purpose = purpose_text(doc_number, old_edition, group, case);
            let new_purpose = purpose_text(doc_number, new_edition, group, case);
            let expected = expected_result(doc_number, group, case);

            conn.execute(
                "INSERT OR REPLACE INTO ais_refinement\
                 (ais_version, sha256, refinement_id, doc_number, section_nr, occurrence, \
                  section_title, valid_as_of, test_name) \
                 VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6, '17.1.0', ?7)",
                params![version, sha, refinement_id, dotted, nr, title, test_name],
            )?;

            let fields = [
                ("test_name", test_name.clone(), test_name.clone()),
                ("purpose", old_purpose.clone(), new_purpose.clone()),
                (
                    "pre_conditions",
                    "Synthetic device is prepared.".to_owned(),
                    "Synthetic device is prepared.".to_owned(),
                ),
                (
                    "exec_steps",
                    format!("1) Run step one for {test_name}."),
                    format!("1) Run step one for {test_name}."),
                ),
                ("exp_results", expected.clone(), expected.clone()),
                (
                    "evidence_form",
                    "Screenshot.".to_owned(),
                    "Screenshot.".to_owned(),
                ),
            ];
            for (field, baseline, refined) in fields {
                let plain = if baseline == refined {
                    baseline.clone()
                } else {
                    format!("{baseline} {refined}")
                };
                conn.execute(
                    "INSERT OR REPLACE INTO ais_refinement_field\
                     (ais_version, sha256, refinement_id, field, baseline_text, \
                      refined_text, plain_text) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![version, sha, refinement_id, field, baseline, refined, plain],
                )?;
            }

            let strike_text = format!("old {refinement_suffix}");
            conn.execute(
                "INSERT OR REPLACE INTO ais_refinement_span\
                 (ais_version, sha256, refinement_id, field, kind, text, \
                  baseline_start, baseline_end, seq_no, token_start) \
                 VALUES(?1, ?2, ?3, 'purpose', 'strike', ?4, 11, 24, 1, 2)",
                params![version, sha, refinement_id, strike_text],
            )?;
            if refinement_suffix == "behaviour" {
                conn.execute(
                    "INSERT OR REPLACE INTO ais_refinement_span\
                     (ais_version, sha256, refinement_id, field, kind, text, \
                      baseline_start, baseline_end, seq_no, token_start) \
                     VALUES(?1, ?2, ?3, 'purpose', 'underline', 'new behaviour', 0, 0, 2, 3)",
                    params![version, sha, refinement_id],
                )?;
            }

            let old_test_id: String = conn.query_row(
                "SELECT t.test_id FROM test t \
                 JOIN test_to_doc l ON l.test_id = t.test_id \
                 WHERE l.doc_id = ?1 AND t.section_nr = ?2 AND t.test_name = ?3",
                params![old_doc_id, nr, test_name],
                |row| row.get(0),
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO ais_refinement_link\
                 (ais_version, sha256, refinement_id, doc_id, test_id, match_method, \
                  match_ratio, field_ratios) \
                 VALUES(?1, ?2, ?3, ?4, ?5, 'valid_as_of=17.1.0; test_name', 0.92, \
                  '{\"purpose\": 0.92, \"test_name\": 1.0}')",
                params![version, sha, refinement_id, old_doc_id, old_test_id],
            )?;
            inserted += 1;
        }
    }
    if inserted != expected_refinements {
        return Err(format!(
            "seeded refinement count mismatch: {inserted} != {expected_refinements}"
        )
        .into());
    }
    Ok(())
}

fn peak_rss_mib() -> Option<f64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb = rest.split_whitespace().next()?.parse::<f64>().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}
