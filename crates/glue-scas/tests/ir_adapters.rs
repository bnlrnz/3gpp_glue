//! Adapter behavior, layout rules and malformed-input tests for S2-11.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use glue_scas::{
    ais_field_from_tokens, convert_doc_to_docx, extract_verzeichnisse_versions, parse_docx,
    parse_docx_with_limits, parse_pdf, soffice_docx_args, DocConvertError, DocumentIr,
    DocxConverter, DocxLimits, IrBlock, IrError, RulingMark,
};
use tempfile::tempdir;

#[path = "support/ir_fixtures.rs"]
#[allow(dead_code)]
mod ir_fixtures;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir")
}

fn fixture_ir(name: &str) -> DocumentIr {
    let dir = fixtures_dir();
    match name {
        "docx_sample" => {
            let bytes = fs::read(dir.join("docx_sample.docx")).expect("read docx fixture");
            parse_docx(&bytes).expect("parse docx fixture")
        }
        "ais_sample" => {
            let bytes = fs::read(dir.join("ais_sample.pdf")).expect("read ais fixture");
            parse_pdf(&bytes).expect("parse ais fixture")
        }
        "etsi_sample" => {
            let bytes = fs::read(dir.join("etsi_sample.pdf")).expect("read etsi fixture");
            parse_pdf(&bytes).expect("parse etsi fixture")
        }
        "verzeichnisse_sample" => {
            let bytes = fs::read(dir.join("verzeichnisse_sample.pdf")).expect("read verz fixture");
            parse_pdf(&bytes).expect("parse verz fixture")
        }
        other => panic!("unknown fixture {other}"),
    }
}

#[test]
fn docx_structure_labels_tables_and_styles() {
    let ir = fixture_ir("docx_sample");
    assert_eq!(
        ir.metadata.title.as_deref(),
        Some("Synthetic SCAS DOCX Sample")
    );
    assert_eq!(ir.metadata.page_count, 2);

    let headings = ir.headings();
    assert_eq!(headings.len(), 2, "title + heading1");
    assert!(matches!(
        headings[0],
        IrBlock::Heading {
            level: 1,
            text,
            number: None,
            ..
        } if text == "SCAS Synthetic DOCX Sample"
    ));
    assert!(matches!(
        headings[1],
        IrBlock::Heading {
            level: 1,
            text,
            number: Some(number),
            ..
        } if text == "4.2.1 Integrity verification" && number == "4.2.1"
    ));
    assert_eq!(ir.metadata.section_count, 2);

    // Bold/italic/strike/underline flags are preserved in paragraph runs.
    let purpose = ir
        .blocks
        .iter()
        .find_map(|block| match block {
            IrBlock::Paragraph { text, runs, .. } if text.starts_with("Purpose:") => {
                Some((text, runs))
            }
            _ => None,
        })
        .expect("purpose paragraph");
    assert_eq!(purpose.0, "Purpose: Verify the old and refined behavior.");
    assert!(purpose.1.iter().any(|run| run.text == "old" && run.strike));
    assert!(purpose
        .1
        .iter()
        .any(|run| run.text == "refined" && run.underline));
    let requirement_name = ir
        .blocks
        .iter()
        .find_map(|block| match block {
            IrBlock::Paragraph { text, runs, .. } if text.starts_with("Requirement Name:") => {
                Some(runs)
            }
            _ => None,
        })
        .expect("requirement name paragraph");
    assert!(requirement_name
        .iter()
        .any(|run| run.text == "Integrity verification" && run.bold));
    let test_name = ir
        .blocks
        .iter()
        .find_map(|block| match block {
            IrBlock::Paragraph { text, runs, .. } if text.starts_with("Test Name:") => Some(runs),
            _ => None,
        })
        .expect("test name paragraph");
    assert!(test_name
        .iter()
        .any(|run| run.text.trim() == "Test Name:" && run.italic));

    // Page break separates page 1 and page 2 blocks.
    let page_break_index = ir
        .blocks
        .iter()
        .position(|block| matches!(block, IrBlock::PageBreak { page: 2 }))
        .expect("page break block");
    assert!(matches!(
        &ir.blocks[page_break_index + 1],
        IrBlock::Paragraph { text, range, .. }
            if text == "Expected Results: The check passes." && range.page == 2
    ));

    // Table cells carry positions and label/value extraction.
    let table = ir
        .blocks
        .iter()
        .find_map(|block| match block {
            IrBlock::Table { rows, range } => Some((rows, range)),
            _ => None,
        })
        .expect("table block");
    assert_eq!(table.0.len(), 2);
    assert_eq!(table.1.page, 2);
    assert_eq!(table.0[0].cells.len(), 3);
    assert_eq!(table.0[0].cells[0].text, "Section");
    assert_eq!(table.0[0].cells[0].row, 0);
    assert_eq!(table.0[0].cells[0].col, 0);
    let purpose_cell = &table.0[1].cells[2];
    assert_eq!(purpose_cell.row, 1);
    assert_eq!(purpose_cell.col, 2);
    assert_eq!(purpose_cell.label.as_deref(), Some("Purpose"));
    assert_eq!(purpose_cell.value.as_deref(), Some("Verify integrity"));

    // Legacy-style field extraction.
    let fields = ir.fields();
    let pairs: Vec<(&str, &str)> = fields
        .iter()
        .map(|field| (field.label.as_str(), field.value.as_str()))
        .collect();
    assert!(pairs.contains(&("Requirement Name", "Integrity verification")));
    assert!(pairs.contains(&("Test Name", "TC_INTEGRITY")));
    assert!(pairs.contains(&("Purpose", "Verify the old and refined behavior.")));
    assert!(pairs.contains(&("Execution Steps", "1) Run the check.")));
    assert!(pairs.contains(&("Expected Results", "The check passes.")));
    assert!(pairs.contains(&("Expected format of evidence", "Screenshot")));
    assert!(pairs.contains(&("Purpose", "Verify integrity")));

    // Plain-text ranges index the reconstructed plain text; Markdown is a
    // debug/export view.
    let plain = ir.plain_text();
    for block in &ir.blocks {
        match block {
            IrBlock::Heading { text, range, .. } | IrBlock::Paragraph { text, range, .. } => {
                assert_eq!(&plain[range.start..range.end], text);
            }
            IrBlock::Table { range, .. } => {
                assert!(range.start < range.end);
                assert!(plain[range.start..range.end].contains("TC_INTEGRITY"));
            }
            IrBlock::PageBreak { .. } => {}
        }
    }
    let markdown = ir.markdown();
    assert!(markdown.contains("# SCAS Synthetic DOCX Sample"));
    assert!(markdown.contains("| Section | Test Case | Purpose |"));
}

#[test]
fn docx_zip_and_xml_errors_are_typed() {
    assert!(matches!(
        parse_docx(b"not a zip archive"),
        Err(IrError::InvalidZip(_))
    ));
    let sample = ir_fixtures::docx_sample_bytes();
    let truncated = &sample[..sample.len() / 2];
    assert!(matches!(parse_docx(truncated), Err(IrError::InvalidZip(_))));

    let traversal = ir_fixtures::zip_bytes(&[
        ("word/document.xml", b"<w:document><w:body/></w:document>"),
        ("../evil.txt", b"payload"),
    ]);
    assert!(matches!(
        parse_docx(&traversal),
        Err(IrError::UnsafeZipPath(_))
    ));

    let absolute = ir_fixtures::zip_bytes(&[
        ("word/document.xml", b"<w:document><w:body/></w:document>"),
        ("/tmp/evil.txt", b"payload"),
    ]);
    assert!(matches!(
        parse_docx(&absolute),
        Err(IrError::UnsafeZipPath(_))
    ));

    let missing_document = ir_fixtures::zip_bytes(&[("[Content_Types].xml", b"<Types/>")]);
    assert!(matches!(
        parse_docx(&missing_document),
        Err(IrError::MissingDocxPart("word/document.xml"))
    ));

    let entries = ir_fixtures::zip_bytes(&[
        ("word/document.xml", b"<w:document><w:body/></w:document>"),
        ("extra/a.txt", b"a"),
        ("extra/b.txt", b"b"),
    ]);
    let tiny_limits = DocxLimits {
        max_entries: 1,
        ..DocxLimits::default()
    };
    assert!(matches!(
        parse_docx_with_limits(&entries, &tiny_limits),
        Err(IrError::ZipLimitExceeded(_))
    ));
    let size_limits = DocxLimits {
        max_member_bytes: 4,
        max_total_bytes: 100,
        ..DocxLimits::default()
    };
    assert!(matches!(
        parse_docx_with_limits(
            &ir_fixtures::docx_with_document_xml(
                "<w:document><w:body><w:p><w:r><w:t>too long</w:t></w:r></w:p></w:body></w:document>"
            ),
            &size_limits
        ),
        Err(IrError::ZipLimitExceeded(_))
    ));

    let malformed = ir_fixtures::docx_with_document_xml(
        "<w:document><w:body><w:p></w:wrong></w:body></w:document>",
    );
    assert!(matches!(parse_docx(&malformed), Err(IrError::Xml(_))));
}

#[test]
fn pdf_ais_ruling_classification_and_field_text() {
    let ir = fixture_ir("ais_sample");
    assert_eq!(ir.metadata.page_count, 1);
    assert_eq!(ir.rulings.len(), 2);
    assert!(ir
        .rulings
        .iter()
        .any(|line| (line.min_x() - 132.5).abs() < 0.001));
    assert!(ir
        .rulings
        .iter()
        .any(|line| (line.min_x() - 264.5).abs() < 0.001));

    let marked: Vec<(&str, Option<RulingMark>)> = ir
        .tokens
        .iter()
        .filter(|token| token.mark.is_some())
        .map(|token| (token.text.as_str(), token.mark))
        .collect();
    assert_eq!(
        marked,
        vec![
            ("old thing", Some(RulingMark::Strike)),
            ("extra thing", Some(RulingMark::Underline)),
        ]
    );

    let line = ir
        .lines()
        .into_iter()
        .find(|line| line.text.starts_with("Verify the"))
        .expect("marked field line");
    assert_eq!(
        line.text,
        "Verify the old thing works and the extra thing helps."
    );
    let field = ais_field_from_tokens(&line.tokens);
    assert_eq!(
        field.plain,
        "Verify the old thing works and the extra thing helps."
    );
    assert_eq!(field.baseline, "Verify the old thing works and the helps.");
    assert_eq!(field.refined, "Verify the works and the extra thing helps.");
    assert_eq!(field.spans.len(), 2);
    let strike = &field.spans[0];
    assert_eq!(strike.kind, RulingMark::Strike);
    assert_eq!(strike.text, "old thing");
    assert_eq!(
        &field.baseline[strike.baseline_start..strike.baseline_end],
        "old thing"
    );
    assert_eq!(strike.token_start, 2);
    assert_eq!(strike.token_end, 4);
    let underline = &field.spans[1];
    assert_eq!(underline.kind, RulingMark::Underline);
    assert_eq!(underline.text, "extra thing");
    assert_eq!(underline.baseline_start, underline.baseline_end);
    assert_eq!(&field.baseline[underline.baseline_start..], "helps.");
    assert_eq!(underline.token_start, 7);
    assert_eq!(underline.token_end, 7);

    // Field extraction from the AIS fixture uses the same label rules.
    let fields = ir.fields();
    assert!(fields
        .iter()
        .any(|field| field.label == "Test Name" && field.value == "TC_FANCY"));
    assert!(fields.iter().any(|field| {
        field.label == "Purpose"
            && field.value == "Verify the old thing works and the extra thing helps."
    }));
}

#[test]
fn pdf_etsi_headings_fields_and_running_headers() {
    let ir = fixture_ir("etsi_sample");
    let headings: Vec<(u8, Option<String>, &str)> = ir
        .headings()
        .into_iter()
        .map(|block| match block {
            IrBlock::Heading {
                level,
                number,
                text,
                ..
            } => (*level, number.clone(), text.as_str()),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        headings,
        vec![
            (
                1,
                Some("4".to_string()),
                "4 Catalogue of security requirements"
            ),
            (2, Some("4.1".to_string()), "4.1 Introduction"),
            (
                3,
                Some("4.2.2".to_string()),
                "4.2.2 Security functional requirements"
            ),
            (
                4,
                Some("4.2.2.1".to_string()),
                "4.2.2.1 Verification of image integrity"
            ),
            (
                5,
                None,
                "Annex A (informative): Generic VIM class description"
            ),
        ]
    );

    let plain = ir.plain_text();
    assert!(!plain.contains("ETSI GS NFV-SEC 029 V5.3.1 (2025-08)"));
    assert!(!plain.contains("\n7\n"));
    assert!(!plain.contains("Test case:"));
    assert!(!plain.contains("Procedure and execution steps:"));

    let extracted = ir.fields();
    let fields: Vec<(&str, &str)> = extracted
        .iter()
        .map(|field| (field.label.as_str(), field.value.as_str()))
        .collect();
    assert!(fields.contains(&(
        "Requirement Name",
        "Verification of VM software image integrity and authenticity"
    )));
    assert!(fields.contains(&(
        "Requirement Reference",
        "ETSI GS NFV-IFA 010 [2], clause 8.5"
    )));
    assert!(fields.contains(&(
        "Threat Reference",
        "ETSI GS NFV-SEC 028 [1], clause B.3.4.1"
    )));
    assert!(fields.contains(&("Test Name", "TC_VERIFY_IMAGE")));
    assert!(fields.contains(&("Purpose", "To test image verification.")));
    assert!(fields.contains(&("Execution Steps", "1) Execution of the verification tool.")));
    assert!(fields.contains(&("Expected Results", "The image is verified.")));
    assert!(fields.contains(&("Expected format of evidence", "Screenshot.")));
}

#[test]
fn pdf_verzeichnisse_rows_from_positioned_tokens() {
    let ir = fixture_ir("verzeichnisse_sample");
    let rows = extract_verzeichnisse_versions(&ir);
    let rendered: Vec<(String, String)> = rows
        .into_iter()
        .map(|row| (row.spec, row.version))
        .collect();
    assert_eq!(
        rendered,
        vec![
            ("TS 33.117".to_string(), "20.1.0".to_string()),
            ("TS 33.501".to_string(), "20.3.0".to_string()),
            ("NFV-SEC 028".to_string(), "5.1.1".to_string()),
            ("TR 33.926".to_string(), "19.0.0".to_string()),
        ]
    );
    // The positioned tokens carry geometry needed for column reconstruction.
    let version_token = ir
        .tokens
        .iter()
        .find(|token| token.text == "20.1.0")
        .expect("version token");
    assert!(version_token.x >= 260.0);
    assert_eq!(version_token.page, 1);
}

#[test]
fn pdf_invalid_and_truncated_inputs_are_typed_errors() {
    assert!(matches!(parse_pdf(b""), Err(IrError::InvalidPdf(_))));
    assert!(matches!(
        parse_pdf(b"%PDF-1.4\n1 0 obj\n<<"),
        Err(IrError::InvalidPdf(_))
    ));
    let sample = ir_fixtures::etsi_sample_bytes();
    assert!(matches!(
        parse_pdf(&sample[..sample.len() / 2]),
        Err(IrError::InvalidPdf(_))
    ));
}

#[test]
fn soffice_docx_argv_is_fixed_and_ordered() {
    let args = soffice_docx_args(
        Path::new("/tmp/glue-profile"),
        Path::new("/tmp/glue-out"),
        Path::new("/tmp/legacy-sample.doc"),
    );
    let rendered: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        rendered,
        vec![
            "--headless",
            "--norestore",
            "-env:UserInstallation=file:///tmp/glue-profile/",
            "--convert-to",
            "docx",
            "--outdir",
            "/tmp/glue-out",
            "/tmp/legacy-sample.doc",
        ]
    );
}

struct FakeDocxConverter;

impl DocxConverter for FakeDocxConverter {
    fn convert(&self, doc_path: &Path, _timeout: Duration) -> Result<PathBuf, DocConvertError> {
        let output = doc_path.with_extension("docx");
        fs::write(&output, b"fake-docx").expect("write fake output");
        Ok(output)
    }
}

struct EscapingDocxConverter;

impl DocxConverter for EscapingDocxConverter {
    fn convert(&self, _doc_path: &Path, _timeout: Duration) -> Result<PathBuf, DocConvertError> {
        Ok(PathBuf::from("/tmp/escape.docx"))
    }
}

#[test]
fn docx_conversion_boundary_is_injectable_and_path_safe() {
    let dir = tempdir().expect("tempdir");
    let source = dir.path().join("legacy-sample.doc");
    fs::write(&source, b"legacy doc payload").expect("write source");
    let output = convert_doc_to_docx(&FakeDocxConverter, &source, Duration::from_secs(5))
        .expect("fake conversion");
    assert_eq!(output, dir.path().join("legacy-sample.docx"));
    assert_eq!(fs::read(&output).expect("read output"), b"fake-docx");
    assert_eq!(
        fs::read(&source).expect("source preserved"),
        b"legacy doc payload"
    );

    let wrong_extension = dir.path().join("already.docx");
    fs::write(&wrong_extension, b"x").expect("write wrong extension");
    assert!(matches!(
        convert_doc_to_docx(&FakeDocxConverter, &wrong_extension, Duration::from_secs(5)),
        Err(DocConvertError::InvalidSource { .. })
    ));
    let missing = dir.path().join("missing.doc");
    assert!(matches!(
        convert_doc_to_docx(&FakeDocxConverter, &missing, Duration::from_secs(5)),
        Err(DocConvertError::SourceNotFound { .. })
    ));
    assert!(matches!(
        convert_doc_to_docx(&EscapingDocxConverter, &source, Duration::from_secs(5)),
        Err(DocConvertError::InvalidOutput { .. })
    ));
}

#[test]
fn pdf_content_operators_tj_td_and_stroked_rulings() {
    let content = "BT /F1 11 Tf 1 0 0 1 72 700 Tm [(Hello) -250 (World)] TJ ET\n\
                   BT /F1 11 Tf 72 680 Td (Line two) Tj ET\n\
                   q 0 0 0 RG 1 w 72 679 m 200 679 l S Q\n";
    let pdf = ir_fixtures::raw_pdf_bytes(&[content.to_string()]);
    let ir = parse_pdf(&pdf).expect("parse TJ/Td PDF");
    let lines: Vec<String> = ir.lines().into_iter().map(|line| line.text).collect();
    assert_eq!(
        lines,
        vec!["Hello World".to_string(), "Line two".to_string()]
    );
    let world = ir
        .tokens
        .iter()
        .find(|token| token.text == "World")
        .expect("TJ fragment token");
    assert!(world.x > 72.0 + 27.5);
    let line_two = ir
        .lines()
        .into_iter()
        .find(|line| line.text == "Line two")
        .expect("Td line");
    assert_eq!(line_two.tokens[0].mark, Some(RulingMark::Underline));
    assert_eq!(ir.rulings.len(), 1);
}
