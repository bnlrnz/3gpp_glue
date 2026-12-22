//! Deterministic synthetic DOCX/PDF fixture builders for the S2-11 IR spike.
//!
//! Everything here is fictional and synthetic; no real 3GPP/ETSI documents are
//! used. The checked-in fixtures under `fixtures/scas/ir/` are generated from
//! these builders by the ignored `regenerate_ir_fixtures` test.

use std::io::{Cursor, Write};

use glue_scas::DocumentIr;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

/// Build a deterministic ZIP archive from ordered `(name, bytes)` entries.
pub fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default());
        writer.start_file(*name, options).expect("start zip member");
        writer.write_all(data).expect("write zip member");
    }
    writer.finish().expect("finish zip").into_inner()
}

pub fn pretty_json(ir: &DocumentIr) -> String {
    let mut text = serde_json::to_string_pretty(ir).expect("serialize IR");
    text.push('\n');
    text
}

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>
"#;

const RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>
"#;

const CORE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>Synthetic SCAS DOCX Sample</dc:title>
</cp:coreProperties>
"#;

pub const DOCX_DOCUMENT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:pStyle w:val="Title"/></w:pPr>
      <w:r><w:t>SCAS Synthetic DOCX Sample</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
      <w:r><w:t>4.2.1 Integrity verification</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Requirement Name: </w:t></w:r>
      <w:r><w:rPr><w:b/></w:rPr><w:t>Integrity verification</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Requirement Reference: TS 33.117 [1], clause 4.2</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:i/></w:rPr><w:t>Test Name: </w:t></w:r>
      <w:r><w:t>TC_INTEGRITY</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:pStyle w:val="Normal"/></w:pPr>
      <w:r><w:t>Purpose: Verify the </w:t></w:r>
      <w:r><w:rPr><w:strike/></w:rPr><w:t>old</w:t></w:r>
      <w:r><w:t> and </w:t></w:r>
      <w:r><w:rPr><w:u w:val="single"/></w:rPr><w:t>refined</w:t></w:r>
      <w:r><w:t> behavior.</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Execution Steps: 1) Run the check.</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:br w:type="page"/></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Expected Results: The check passes.</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Section</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Test Case</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Purpose</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>4.2.1</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>TC_INTEGRITY</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Purpose: Verify integrity</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
    <w:p>
      <w:r><w:t>Expected format of evidence: </w:t></w:r>
      <w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>Screenshot</w:t></w:r>
    </w:p>
    <w:sectPr/>
  </w:body>
</w:document>
"#;

pub fn docx_sample_bytes() -> Vec<u8> {
    zip_bytes(&[
        ("[Content_Types].xml", CONTENT_TYPES_XML.as_bytes()),
        ("_rels/.rels", RELS_XML.as_bytes()),
        ("docProps/core.xml", CORE_XML.as_bytes()),
        ("word/document.xml", DOCX_DOCUMENT_XML.as_bytes()),
    ])
}

pub fn docx_with_document_xml(document_xml: &str) -> Vec<u8> {
    zip_bytes(&[
        ("[Content_Types].xml", CONTENT_TYPES_XML.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
    ])
}

fn escape_pdf_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            _ => out.push(ch),
        }
    }
    out
}

fn push_text(content: &mut String, font: &str, size: f64, x: f64, baseline: f64, text: &str) {
    content.push_str(&format!(
        "BT /{font} {size} Tf 1 0 0 1 {x} {baseline} Tm ({}) Tj ET\n",
        escape_pdf_text(text)
    ));
}

fn push_rect_ruling(content: &mut String, x: f64, y: f64, width: f64, height: f64) {
    content.push_str(&format!("q 0 0 0 rg {x} {y} {width} {height} re f Q\n"));
}

fn push_stroke_ruling(content: &mut String, x1: f64, x2: f64, y: f64) {
    content.push_str(&format!("q 0 0 0 RG 0.5 w {x1} {y} m {x2} {y} l S Q\n"));
}

/// Build a small synthetic PDF with standard-14 Type1 fonts and raw content
/// streams. Pages are 595x842 pt.
pub fn raw_pdf_bytes(pages: &[String]) -> Vec<u8> {
    // Object ids: 1 catalog, 2 pages, 3 F1, 4 F2, 5 F3, then page/content pairs.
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

pub fn ais_sample_content() -> String {
    let mut content = String::new();
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        800.0,
        "AIS-N2 Version 9.9 vom 01.01.2030",
    );
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        760.0,
        "2.3.1.1 Refinement ID R_33.999_4.2.9.1",
    );
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        740.0,
        "Section 4.2.9.1 Sample test",
    );
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        720.0,
        "Valid as of SCAS version: 19.1.0",
    );
    push_text(&mut content, "F3", 11.0, 72.0, 700.0, "Test Name: TC_FANCY");
    push_text(&mut content, "F3", 11.0, 72.0, 680.0, "Purpose:");
    // One line split into positioned fragments: "Verify the " / struck "old
    // thing" / " works and the " / underlined "extra thing" / " helps.".
    push_text(&mut content, "F3", 11.0, 72.0, 660.0, "Verify the ");
    push_text(&mut content, "F3", 11.0, 132.5, 660.0, "old thing");
    push_text(&mut content, "F3", 11.0, 182.0, 660.0, " works and the ");
    push_text(&mut content, "F3", 11.0, 264.5, 660.0, "extra thing");
    push_text(&mut content, "F3", 11.0, 325.0, 660.0, " helps.");
    let strike_y = 660.0 + 0.25 * 11.0;
    push_rect_ruling(&mut content, 132.5, strike_y, 49.5, 0.5);
    let underline_y = 660.0 - 0.1 * 11.0;
    push_stroke_ruling(&mut content, 264.5, 325.0, underline_y);
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        620.0,
        "Pre-Conditions: None.",
    );
    push_text(
        &mut content,
        "F3",
        11.0,
        72.0,
        600.0,
        "Execution Steps: 1) Do the step.",
    );
    content
}

pub fn ais_sample_bytes() -> Vec<u8> {
    raw_pdf_bytes(&[ais_sample_content()])
}

pub fn etsi_sample_content() -> String {
    let mut content = String::new();
    // Running header/footer: Helvetica-Bold 9.
    push_text(
        &mut content,
        "F2",
        9.0,
        72.0,
        800.0,
        "ETSI GS NFV-SEC 029 V5.3.1 (2025-08)",
    );
    push_text(&mut content, "F2", 9.0, 72.0, 40.0, "7");

    // Clause headings: Helvetica at 18/16/14/12 pt; the first is wrapped.
    push_text(&mut content, "F1", 18.0, 72.0, 750.0, "4");
    push_text(
        &mut content,
        "F1",
        18.0,
        72.0,
        730.0,
        "Catalogue of security requirements",
    );
    push_text(&mut content, "F1", 16.0, 72.0, 700.0, "4.1 Introduction");
    push_text(
        &mut content,
        "F1",
        14.0,
        72.0,
        670.0,
        "4.2.2 Security functional requirements",
    );
    push_text(
        &mut content,
        "F1",
        12.0,
        72.0,
        640.0,
        "4.2.2.1 Verification of image integrity",
    );

    // Body text: Times 10 pt with wrapped/continuation field values.
    let body = [
        (610.0, "Requirement Name: Verification of VM software image"),
        (590.0, "integrity and authenticity"),
        (
            570.0,
            "Requirement Reference: ETSI GS NFV-IFA 010 [2], clause 8.5",
        ),
        (
            550.0,
            "Threat Reference: ETSI GS NFV-SEC 028 [1], clause B.3.4.1",
        ),
        (530.0, "Test case:"),
        (510.0, "Test Name:"),
        (490.0, "TC_VERIFY_IMAGE"),
        (470.0, "Purpose:"),
        (450.0, "To test image verification."),
        (430.0, "Procedure and execution steps:"),
        (410.0, "Execution Steps:"),
        (390.0, "1) Execution of the verification tool."),
        (370.0, "Expected Results:"),
        (350.0, "The image is verified."),
        (330.0, "Expected format of evidence:"),
        (310.0, "Screenshot."),
    ];
    for (baseline, text) in body {
        push_text(&mut content, "F3", 10.0, 72.0, baseline, text);
    }
    push_text(
        &mut content,
        "F1",
        16.0,
        72.0,
        250.0,
        "Annex A (informative): Generic VIM class description",
    );
    content
}

pub fn etsi_sample_bytes() -> Vec<u8> {
    raw_pdf_bytes(&[etsi_sample_content()])
}

pub fn verzeichnisse_sample_content() -> String {
    let mut content = String::new();
    // Decoy before the chapter segment.
    push_text(&mut content, "F3", 11.0, 72.0, 790.0, "TS 33.999 99.9.9");
    push_text(
        &mut content,
        "F1",
        12.0,
        72.0,
        760.0,
        "3.1.2.5.5 Technische Spezifikationen",
    );
    let rows = [
        ("TS 33.117", "20.1.0"),
        ("TS 33.501", "20.3.0"),
        ("NFV-SEC 028", "5.1.1"),
        ("TR 33.926", "19.0.0"),
    ];
    let mut baseline = 720.0;
    for (spec, version) in rows {
        push_text(&mut content, "F3", 11.0, 72.0, baseline, spec);
        push_text(&mut content, "F3", 11.0, 260.0, baseline, version);
        baseline -= 20.0;
    }
    push_text(&mut content, "F1", 12.0, 72.0, 560.0, "3.1.3 Verzeichnis");
    // Decoy after the chapter segment.
    push_text(&mut content, "F3", 11.0, 72.0, 530.0, "TS 33.888 88.8.8");
    content
}

pub fn verzeichnisse_sample_bytes() -> Vec<u8> {
    raw_pdf_bytes(&[verzeichnisse_sample_content()])
}
