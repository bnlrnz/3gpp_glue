#![forbid(unsafe_code)]
//! Golden replay tests for the synthetic SCAS fixture database.
//!
//! All fixture data under `fixtures/scas/` is synthetic; see
//! `fixtures/scas/README.md` for provenance, schema coverage and regeneration
//! instructions.

use std::fs;
use std::path::{Path, PathBuf};

use glue_scas::{status_snapshot, Capabilities, ScasDb};
use serde_json::{json, Map, Value};
use tempfile::{tempdir, TempDir};

#[path = "support/fixture.rs"]
mod fixture;

const EXPECTED_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/scas/expected_read_model.json"
));
const EXPECTED_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/scas/expected_read_model.json"
);

struct VariantParts {
    capabilities: Value,
    core: Value,
    ais: Value,
    status: Value,
}

fn capabilities_json(capabilities: &Capabilities) -> Value {
    json!({
        "has_doc": capabilities.has_doc,
        "has_test": capabilities.has_test,
        "has_test_to_doc": capabilities.has_test_to_doc,
        "has_ais_doc": capabilities.has_ais_doc,
        "has_ais_refinement": capabilities.has_ais_refinement,
        "has_ais_refinement_field": capabilities.has_ais_refinement_field,
        "has_ais_refinement_span": capabilities.has_ais_refinement_span,
        "has_ais_refinement_link": capabilities.has_ais_refinement_link,
        "has_ais_doc_ingested_at": capabilities.has_ais_doc_ingested_at,
        "has_ais_span_token_start": capabilities.has_ais_span_token_start,
        "has_field_ratios": capabilities.has_field_ratios,
        "has_ais_doc_sha256": capabilities.has_ais_doc_sha256,
        "has_ais_refinement_sha256": capabilities.has_ais_refinement_sha256,
        "has_ais_refinement_field_sha256": capabilities.has_ais_refinement_field_sha256,
        "has_ais_refinement_span_sha256": capabilities.has_ais_refinement_span_sha256,
        "has_ais_refinement_link_sha256": capabilities.has_ais_refinement_link_sha256,
        "has_sha256_columns": capabilities.has_sha256_columns,
    })
}

fn counts_json(db: &ScasDb) -> Value {
    json!({
        "documents": db.document_count().expect("document count"),
        "tests": db.test_count().expect("test count"),
        "links": db.link_count().expect("link count"),
        "ais_refinements": db.ais_refinement_count().expect("AIS refinement count"),
    })
}

fn core_queries_json(db: &ScasDb) -> Value {
    let documents = db.documents().expect("documents query");
    let doc_ids: Vec<String> = documents
        .iter()
        .map(|doc| doc.doc_id().to_owned())
        .collect();

    let mut numbers: Vec<String> = documents
        .iter()
        .map(|doc| doc.doc_number().to_owned())
        .collect();
    numbers.sort();
    numbers.dedup();
    let mut documents_by_number = Map::new();
    for number in &numbers {
        let rows = db
            .documents_by_number(number)
            .expect("documents_by_number query");
        documents_by_number.insert(
            number.clone(),
            serde_json::to_value(rows).expect("serialize documents_by_number rows"),
        );
    }

    let mut tests_for_doc = Map::new();
    for doc_id in &doc_ids {
        let tests = db.tests_for_doc(doc_id).expect("tests_for_doc query");
        tests_for_doc.insert(
            doc_id.clone(),
            serde_json::to_value(tests).expect("serialize tests_for_doc rows"),
        );
    }

    json!({
        "documents": serde_json::to_value(documents).expect("serialize documents"),
        "families": serde_json::to_value(db.families().expect("families query"))
            .expect("serialize families"),
        "documents_by_number": Value::Object(documents_by_number),
        "test_count_by_doc": serde_json::to_value(
            db.test_count_by_doc().expect("test_count_by_doc query")
        )
        .expect("serialize test_count_by_doc"),
        "tests_for_doc": Value::Object(tests_for_doc),
        "counts": counts_json(db),
    })
}

fn ais_queries_json(db: &ScasDb) -> Value {
    let older_version = Some(("9.8", Some("sha-ais-9-8")));
    json!({
        "latest_ais_version": serde_json::to_value(db.latest_ais_version())
            .expect("serialize latest_ais_version"),
        "ais_docs": serde_json::to_value(db.ais_docs().expect("ais_docs query"))
            .expect("serialize ais_docs"),
        "ais_refinements_latest": serde_json::to_value(
            db.ais_refinements(None).expect("latest AIS refinements query")
        )
        .expect("serialize latest AIS refinements"),
        "ais_refinements_for_doc_number_10000": serde_json::to_value(
            db.ais_refinements_for_doc_number("10000")
                .expect("AIS refinements for doc number query")
        )
        .expect("serialize AIS refinements for doc number"),
        "ais_refinements_9_8": serde_json::to_value(
            db.ais_refinements(older_version)
                .expect("older AIS refinements query")
        )
        .expect("serialize older AIS refinements"),
        "ais_fields_R_1": serde_json::to_value(
            db.ais_fields("R_1", None).expect("AIS fields R_1 query")
        )
        .expect("serialize AIS fields R_1"),
        "ais_fields_R_2": serde_json::to_value(
            db.ais_fields("R_2", None).expect("AIS fields R_2 query")
        )
        .expect("serialize AIS fields R_2"),
        "ais_spans_R_1": serde_json::to_value(
            db.ais_spans("R_1", None).expect("AIS spans R_1 query")
        )
        .expect("serialize AIS spans R_1"),
        "ais_spans_R_2": serde_json::to_value(
            db.ais_spans("R_2", None).expect("AIS spans R_2 query")
        )
        .expect("serialize AIS spans R_2"),
        "ais_links_latest": serde_json::to_value(
            db.ais_links_for_version(None)
                .expect("latest AIS links query")
        )
        .expect("serialize latest AIS links"),
        "ais_links_9_8": serde_json::to_value(
            db.ais_links_for_version(older_version)
                .expect("older AIS links query")
        )
        .expect("serialize older AIS links"),
    })
}

fn variant_parts(db_path: &Path, update_log_path: &Path) -> VariantParts {
    let db = ScasDb::open(db_path).expect("open fixture database");
    VariantParts {
        capabilities: capabilities_json(&db.capabilities().expect("detect capabilities")),
        core: core_queries_json(&db),
        ais: ais_queries_json(&db),
        status: serde_json::to_value(status_snapshot(db_path, update_log_path))
            .expect("serialize status snapshot"),
    }
}

fn full_golden_value(parts: &VariantParts) -> Value {
    json!({
        "capabilities": parts.capabilities,
        "core": parts.core,
        "ais": parts.ais,
        "status": parts.status,
    })
}

fn variant_golden_value(parts: &VariantParts) -> Value {
    json!({
        "capabilities": parts.capabilities,
        "counts": parts.core["counts"].clone(),
        "status": parts.status,
        "ais": parts.ais,
    })
}

fn core_without_counts(value: &Value) -> Value {
    let mut core = value.clone();
    if let Some(object) = core.as_object_mut() {
        object.remove("counts");
    }
    core
}

fn build_fixture_variant(build: fn(&Path) -> PathBuf) -> (TempDir, PathBuf, PathBuf) {
    let dir = tempdir().expect("create fixture tempdir");
    let db_path = build(dir.path());
    let update_log_path = fixture::write_update_log(dir.path());
    (dir, db_path, update_log_path)
}

fn build_golden() -> Value {
    let (_full_dir, full_db, full_log) = build_fixture_variant(fixture::build_full_db);
    let full = full_golden_value(&variant_parts(&full_db, &full_log));

    let (_no_ais_dir, no_ais_db, no_ais_log) = build_fixture_variant(fixture::build_no_ais_db);
    let no_ais = variant_golden_value(&variant_parts(&no_ais_db, &no_ais_log));

    let (_partial_dir, partial_db, partial_log) =
        build_fixture_variant(fixture::build_partial_ais_db);
    let partial_ais = variant_golden_value(&variant_parts(&partial_db, &partial_log));

    json!({
        "schema_version": 1,
        "full": full,
        "no_ais": no_ais,
        "partial_ais": partial_ais,
    })
}

fn expected_golden() -> Value {
    serde_json::from_str(EXPECTED_JSON).expect("expected read model is valid JSON")
}

#[test]
fn fixture_dataset_is_valid_synthetic_and_complete() {
    let dataset = fixture::load_dataset();
    assert_eq!(dataset["schema_version"], 1);
    assert_eq!(dataset["synthetic"], true);
    let provenance = dataset["provenance"].as_str().expect("provenance string");
    let lower = provenance.to_lowercase();
    assert!(lower.contains("synthetic"));
    assert!(lower.contains("fictional"));
    assert!(lower.contains("no real"));
    assert_no_absolute_paths(&dataset);

    let docs = dataset["docs"].as_array().expect("docs array");
    let tests = dataset["tests"].as_array().expect("tests array");
    let links = dataset["test_to_doc"]
        .as_array()
        .expect("test_to_doc array");
    let ais_docs = dataset["ais_docs"].as_array().expect("ais_docs array");
    let refinements = dataset["ais_refinements"]
        .as_array()
        .expect("ais_refinements array");
    let fields = dataset["ais_refinement_fields"]
        .as_array()
        .expect("ais_refinement_fields array");
    let spans = dataset["ais_refinement_spans"]
        .as_array()
        .expect("ais_refinement_spans array");
    let ais_links = dataset["ais_refinement_links"]
        .as_array()
        .expect("ais_refinement_links array");

    assert_eq!(
        (
            docs.len(),
            tests.len(),
            links.len(),
            ais_docs.len(),
            refinements.len(),
            fields.len(),
            spans.len(),
            ais_links.len()
        ),
        (10, 18, 19, 2, 3, 4, 5, 3)
    );

    let mut doc_ids = std::collections::BTreeSet::new();
    let mut doc_numbers = std::collections::BTreeSet::new();
    let mut releases = std::collections::BTreeSet::new();
    for doc in docs {
        let doc_id = doc["doc_id"].as_str().expect("doc_id");
        let doc_number = doc["doc_number"].as_str().expect("doc_number");
        let nf_name = doc["nf_name"].as_str().expect("nf_name");
        assert!(
            doc_ids.insert(doc_id.to_owned()),
            "duplicate doc_id {doc_id}"
        );
        doc_numbers.insert(doc_number.to_owned());
        releases.insert(doc["release"].as_i64().expect("release"));
        assert!(
            nf_name.ends_with("NF"),
            "fixture NF names are fictional: {nf_name}"
        );
        assert!(doc["mid_v"].is_i64() && doc["min_v"].is_i64());
    }
    let expected_doc_numbers: std::collections::BTreeSet<String> =
        ["10000", "10001", "10001-1", "20000", "30000"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    assert_eq!(doc_numbers, expected_doc_numbers);
    assert!(releases.contains(&15) && releases.contains(&16));
    assert!(releases.iter().any(|release| *release < 17));
    assert!(releases.iter().any(|release| *release >= 17));
    assert!(
        releases.contains(&17)
            && releases.contains(&18)
            && releases.contains(&19)
            && releases.contains(&20)
    );

    let test_columns = [
        "test_id",
        "section_nr",
        "section_title",
        "threat_refs",
        "test_name",
        "req_name",
        "req_ref",
        "req_desc",
        "purpose",
        "pre_conditions",
        "exec_steps",
        "exp_results",
        "evidence_form",
    ];
    let mut test_ids = std::collections::BTreeSet::new();
    let mut fully_populated_tests = 0;
    let mut empty_optional_tests = 0;
    let mut has_occurrence_suffix = false;
    let mut has_reference_text = false;
    let mut evidence_forms = std::collections::BTreeSet::new();
    let mut section_numbers = std::collections::BTreeSet::new();
    for test in tests {
        let object = test.as_object().expect("test object");
        assert_eq!(object.len(), test_columns.len());
        for column in test_columns {
            assert!(object.contains_key(column), "missing column {column}");
        }
        let test_id = test["test_id"].as_str().expect("test_id");
        assert!(test_id.starts_with("test-"));
        assert!(
            test_ids.insert(test_id.to_owned()),
            "duplicate test_id {test_id}"
        );
        if test_columns.iter().all(|column| {
            test[*column]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        }) {
            fully_populated_tests += 1;
        }
        if test_columns
            .iter()
            .any(|column| test[*column].is_null() || test[*column] == "")
        {
            empty_optional_tests += 1;
        }
        let section_nr = test["section_nr"].as_str().expect("section_nr");
        section_numbers.insert(section_nr.to_owned());
        has_occurrence_suffix |= section_nr == "4.2(2)";
        evidence_forms.insert(
            test["evidence_form"]
                .as_str()
                .unwrap_or("<null>")
                .to_owned(),
        );
        for column in test_columns {
            if let Some(text) = test[column].as_str() {
                if text.contains("33.117") {
                    has_reference_text = true;
                }
            }
        }
    }
    assert!(fully_populated_tests >= 15);
    assert!(empty_optional_tests >= 1);
    assert!(has_occurrence_suffix);
    assert!(section_numbers.contains("4.2") && section_numbers.contains("4.2(2)"));
    assert!(has_reference_text);
    assert!(evidence_forms.contains("Log"));
    assert!(evidence_forms.contains("Capture"));
    assert!(evidence_forms.contains("Screenshot"));
    assert!(evidence_forms.contains("Log + screenshot"));
    assert!(evidence_forms.contains(""));

    let mut link_pairs = std::collections::BTreeSet::new();
    let mut linked_test_ids = std::collections::BTreeSet::new();
    let mut linked_doc_ids = std::collections::BTreeSet::new();
    for link in links {
        let doc_id = link["doc_id"].as_str().expect("link doc_id");
        let test_id = link["test_id"].as_str().expect("link test_id");
        assert!(doc_ids.contains(doc_id), "unknown link doc_id {doc_id}");
        assert!(test_ids.contains(test_id), "unknown link test_id {test_id}");
        assert!(link_pairs.insert((doc_id.to_owned(), test_id.to_owned())));
        linked_test_ids.insert(test_id.to_owned());
        linked_doc_ids.insert(doc_id.to_owned());
    }
    assert_eq!(
        linked_test_ids.len(),
        18,
        "every test has at least one link"
    );
    assert!(!linked_doc_ids.contains("20000-k00"));
    assert!(!linked_doc_ids.contains("30000-i00"));
    assert!(
        linked_doc_ids.contains("10000-h00")
            && linked_doc_ids.contains("10000-h10")
            && linked_doc_ids.contains("10000-j00")
            && linked_doc_ids.contains("10000-j10")
    );

    let ais_versions: std::collections::BTreeSet<String> = ais_docs
        .iter()
        .map(|doc| doc["ais_version"].as_str().expect("ais_version").to_owned())
        .collect();
    let expected_ais_versions: std::collections::BTreeSet<String> =
        ["9.8", "9.9"].into_iter().map(str::to_owned).collect();
    assert_eq!(ais_versions, expected_ais_versions);
    let mut refinement_ids = std::collections::BTreeSet::new();
    for refinement in refinements {
        let refinement_id = refinement["refinement_id"].as_str().expect("refinement_id");
        assert!(
            refinement_ids.insert(refinement_id.to_owned()),
            "duplicate refinement_id {refinement_id}"
        );
        assert_eq!(refinement["doc_number"], "10000");
    }
    assert!(refinement_ids.contains("R_1") && refinement_ids.contains("R_2"));
    for field in fields {
        let refinement_id = field["refinement_id"].as_str().expect("refinement_id");
        assert!(refinement_ids.contains(refinement_id));
        for key in ["baseline_text", "refined_text", "plain_text"] {
            assert!(field[key].is_string(), "field {key} present");
        }
    }
    let mut span_kinds = std::collections::BTreeSet::new();
    for span in spans {
        assert!(refinement_ids.contains(span["refinement_id"].as_str().unwrap()));
        span_kinds.insert(span["kind"].as_str().expect("span kind").to_owned());
        assert!(span["seq_no"].is_i64());
        if let Some(token_start) = span["token_start"].as_i64() {
            assert!(token_start >= 0);
        }
    }
    assert!(span_kinds.contains("strike") && span_kinds.contains("underline"));
    for link in ais_links {
        assert!(refinement_ids.contains(link["refinement_id"].as_str().unwrap()));
        let doc_id = link["doc_id"].as_str().expect("AIS link doc_id");
        let test_id = link["test_id"].as_str().expect("AIS link test_id");
        assert!(doc_ids.contains(doc_id));
        assert!(test_ids.contains(test_id));
        assert!(link["match_ratio"].is_number());
        assert!(link["field_ratios"].is_string());
    }
}

fn assert_no_absolute_paths(value: &Value) {
    match value {
        Value::String(text) => {
            assert!(!text.starts_with('/'), "absolute path in fixture: {text}");
            assert!(!text.contains("/home/"), "home path in fixture: {text}");
            assert!(
                !text.contains("C:\\") && !text.contains("\\\\"),
                "absolute Windows path in fixture: {text}"
            );
        }
        Value::Array(items) => {
            for item in items {
                assert_no_absolute_paths(item);
            }
        }
        Value::Object(entries) => {
            for entry in entries.values() {
                assert_no_absolute_paths(entry);
            }
        }
        _ => {}
    }
}

#[test]
fn full_fixture_matches_golden_read_model() {
    let expected = expected_golden();
    let (dir, db_path, update_log_path) = build_fixture_variant(fixture::build_full_db);
    let actual = full_golden_value(&variant_parts(&db_path, &update_log_path));
    assert_eq!(
        actual, expected["full"],
        "SCAS read model mismatch; regenerate with: cargo test -p glue-scas --test goldens_scas regenerate_expected_read_model -- --ignored"
    );
    assert_eq!(expected["schema_version"], 1);
    assert_eq!(actual["status"]["health_ok"], true);
    assert_eq!(actual["status"]["counts"]["documents"], 10);
    assert_eq!(actual["status"]["counts"]["tests"], 18);
    assert_eq!(actual["status"]["counts"]["links"], 19);
    assert_eq!(actual["status"]["counts"]["ais_refinements"], 3);
    assert_eq!(actual["status"]["updated_at"], "2026-12-22T00:00:00Z");
    assert_eq!(
        actual["ais"]["latest_ais_version"],
        json!(["9.9", "sha-ais-9-9"])
    );
    assert_eq!(
        actual["ais"]["ais_refinements_latest"]
            .as_array()
            .expect("latest refinements")
            .len(),
        2
    );
    assert_eq!(
        actual["ais"]["ais_fields_R_1"]
            .as_array()
            .expect("R_1 fields")
            .len(),
        2
    );
    assert_eq!(
        actual["ais"]["ais_spans_R_1"]
            .as_array()
            .expect("R_1 spans")
            .len(),
        2
    );
    assert_eq!(
        actual["ais"]["ais_links_latest"]
            .as_array()
            .expect("latest links")
            .len(),
        2
    );
    drop(dir);
}

#[test]
fn all_variants_build_and_match_expected_subsets() {
    let expected = expected_golden();

    let (_no_dir, no_ais_db, no_ais_log) = build_fixture_variant(fixture::build_no_ais_db);
    let no_ais = variant_parts(&no_ais_db, &no_ais_log);
    assert_eq!(
        variant_golden_value(&no_ais),
        expected["no_ais"],
        "no-AIS variant mismatch; regenerate goldens after reviewing changes"
    );
    assert_eq!(
        core_without_counts(&no_ais.core),
        core_without_counts(&expected["full"]["core"]),
        "core queries must not depend on AIS tables"
    );
    assert_eq!(no_ais.capabilities["has_doc"], true);
    assert_eq!(no_ais.capabilities["has_test"], true);
    assert_eq!(no_ais.capabilities["has_test_to_doc"], true);
    assert_eq!(no_ais.capabilities["has_ais_doc"], false);
    assert_eq!(no_ais.capabilities["has_ais_refinement"], false);
    assert_eq!(no_ais.core["counts"]["ais_refinements"], 0);
    assert_eq!(no_ais.status["health_ok"], true);
    assert_eq!(no_ais.status["counts"]["ais_refinements"], 0);
    assert_eq!(no_ais.ais["latest_ais_version"], Value::Null);
    assert!(no_ais.ais["ais_docs"].as_array().unwrap().is_empty());
    assert!(no_ais.ais["ais_refinements_latest"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(no_ais.ais["ais_fields_R_1"].as_array().unwrap().is_empty());
    assert!(no_ais.ais["ais_spans_R_1"].as_array().unwrap().is_empty());
    assert!(no_ais.ais["ais_links_latest"]
        .as_array()
        .unwrap()
        .is_empty());

    let (_partial_dir, partial_db, partial_log) =
        build_fixture_variant(fixture::build_partial_ais_db);
    let partial = variant_parts(&partial_db, &partial_log);
    assert_eq!(
        variant_golden_value(&partial),
        expected["partial_ais"],
        "partial-AIS variant mismatch; regenerate goldens after reviewing changes"
    );
    assert_eq!(
        core_without_counts(&partial.core),
        core_without_counts(&expected["full"]["core"]),
        "core queries must not depend on optional AIS columns"
    );
    assert_eq!(partial.capabilities["has_ais_doc_ingested_at"], false);
    assert_eq!(partial.capabilities["has_ais_span_token_start"], false);
    assert_eq!(partial.capabilities["has_field_ratios"], false);
    assert_eq!(partial.capabilities["has_sha256_columns"], true);
    assert_eq!(partial.status["health_ok"], true);
    assert_eq!(
        partial.ais["latest_ais_version"],
        json!(["9.9", "sha-ais-9-9"])
    );
    assert_eq!(
        partial.ais["ais_refinements_latest"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["refinement_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["R_1", "R_2"]
    );
    assert_eq!(partial.ais["ais_fields_R_1"][0]["field"], "purpose");
    assert_eq!(
        partial.ais["ais_fields_R_1"][0]["plain_text"],
        "Verify baseline updated authentication"
    );
    assert_eq!(partial.ais["ais_spans_R_1"][0]["token_start"], Value::Null);
    assert_eq!(
        partial.ais["ais_links_latest"][0]["field_ratios"],
        Value::Null
    );
    assert_eq!(partial.ais["ais_docs"][0]["ingested_at"], Value::Null);

    // Alias variant builds the same core-only database shape.
    let alias_dir = tempdir().expect("create alias tempdir");
    let alias_path = fixture::build_core_only_without_ais(alias_dir.path());
    let alias_db = ScasDb::open(&alias_path).expect("open alias variant");
    assert_eq!(alias_db.document_count().expect("alias doc count"), 10);
    assert_eq!(alias_db.test_count().expect("alias test count"), 18);
    assert_eq!(alias_db.link_count().expect("alias link count"), 19);
    assert!(!alias_db
        .capabilities()
        .expect("alias capabilities")
        .has_any_ais_tables());
}

#[test]
#[ignore = "regeneration helper; run with --ignored after reviewing behavior changes"]
fn regenerate_expected_read_model() {
    let golden = build_golden();
    let mut text = serde_json::to_string_pretty(&golden).expect("serialize golden read model");
    text.push('\n');
    fs::write(EXPECTED_PATH, text).expect("write expected read model golden");
}
