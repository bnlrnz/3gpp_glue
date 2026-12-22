//! Golden replay and fixture regeneration for the S2-11 synthetic IR corpus.

use std::fs;
use std::path::PathBuf;

#[path = "support/ir_fixtures.rs"]
#[allow(dead_code)]
mod ir_fixtures;

use glue_scas::{parse_docx, parse_pdf, DocumentIr};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir")
}

fn assert_golden(name: &str, ir: &DocumentIr) {
    let dir = fixtures_dir();
    let golden_path = dir.join(format!("{name}.ir.json"));
    let golden = fs::read_to_string(&golden_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", golden_path.display()));
    let serialized = ir_fixtures::pretty_json(ir);
    assert_eq!(serialized, golden, "golden mismatch for {name}");
    let parsed: DocumentIr = serde_json::from_str(&golden).expect("deserialize golden IR");
    assert_eq!(&parsed, ir, "golden JSON roundtrip mismatch for {name}");
}

#[test]
fn docx_fixture_matches_ir_golden() {
    let dir = fixtures_dir();
    let bytes = fs::read(dir.join("docx_sample.docx")).expect("read docx fixture");
    let ir = parse_docx(&bytes).expect("parse docx fixture");
    assert_golden("docx_sample", &ir);
    assert_eq!(ir, parse_docx(&bytes).expect("reparse docx fixture"));
}

#[test]
fn pdf_fixtures_match_ir_goldens() {
    let dir = fixtures_dir();
    for (fixture, name) in [
        ("ais_sample.pdf", "ais_sample"),
        ("etsi_sample.pdf", "etsi_sample"),
        ("verzeichnisse_sample.pdf", "verzeichnisse_sample"),
    ] {
        let bytes = fs::read(dir.join(fixture)).expect("read pdf fixture");
        let ir = parse_pdf(&bytes).expect("parse pdf fixture");
        assert_golden(name, &ir);
        assert_eq!(ir, parse_pdf(&bytes).expect("reparse pdf fixture"));
    }
}

#[test]
#[ignore = "regenerates committed synthetic fixtures and goldens"]
fn regenerate_ir_fixtures() {
    let dir = fixtures_dir();
    fs::create_dir_all(&dir).expect("create fixture directory");

    let docx = ir_fixtures::docx_sample_bytes();
    fs::write(dir.join("docx_sample.docx"), &docx).expect("write docx fixture");
    let docx_ir = parse_docx(&docx).expect("parse docx fixture");
    fs::write(
        dir.join("docx_sample.ir.json"),
        ir_fixtures::pretty_json(&docx_ir),
    )
    .expect("write docx golden");

    for (fixture, name, bytes) in [
        (
            "ais_sample.pdf",
            "ais_sample",
            ir_fixtures::ais_sample_bytes(),
        ),
        (
            "etsi_sample.pdf",
            "etsi_sample",
            ir_fixtures::etsi_sample_bytes(),
        ),
        (
            "verzeichnisse_sample.pdf",
            "verzeichnisse_sample",
            ir_fixtures::verzeichnisse_sample_bytes(),
        ),
    ] {
        fs::write(dir.join(fixture), &bytes).expect("write pdf fixture");
        let ir = parse_pdf(&bytes).expect("parse pdf fixture");
        fs::write(
            dir.join(format!("{name}.ir.json")),
            ir_fixtures::pretty_json(&ir),
        )
        .expect("write pdf golden");
    }
}
