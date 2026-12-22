//! Focused tests for the IR-based SCAS parser (S3-01).

use std::fs;
use std::path::PathBuf;

use glue_scas::ir::{
    DocumentIr, DocumentMetadata, IrBlock, IrRange, IrTableCell, IrTableRow, IR_SCHEMA_VERSION,
};
use glue_scas::{parse_pdf, parser::*};

fn paragraph(text: &str) -> IrBlock {
    IrBlock::Paragraph {
        text: text.to_string(),
        style: None,
        label: None,
        value: None,
        runs: Vec::new(),
        range: IrRange::default(),
    }
}

fn heading(level: u8, text: &str) -> IrBlock {
    IrBlock::Heading {
        level,
        text: text.to_string(),
        number: None,
        range: IrRange::default(),
    }
}

fn table(rows: Vec<Vec<&str>>) -> IrBlock {
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(row_index, cells)| IrTableRow {
            cells: cells
                .into_iter()
                .enumerate()
                .map(|(col_index, text)| IrTableCell {
                    text: text.to_string(),
                    label: None,
                    value: None,
                    row: row_index,
                    col: col_index,
                })
                .collect(),
        })
        .collect();
    IrBlock::Table {
        rows,
        range: IrRange::default(),
    }
}

fn ir_from_blocks(blocks: Vec<IrBlock>) -> DocumentIr {
    DocumentIr {
        schema_version: IR_SCHEMA_VERSION,
        metadata: DocumentMetadata::default(),
        blocks,
        tokens: Vec::new(),
        rulings: Vec::new(),
    }
}

#[test]
fn basic_section_and_testcase_with_all_fields() {
    let text = "\
### 4.2.1 Title
Requirement Name: Name
Requirement Reference: Ref
Requirement Description: Desc
Threat Reference: Threat
Test Name: TC_A
Purpose: Purp
Pre-Conditions: Pre
Execution Steps: Steps
Expected Results: Res
Expected format of evidence: Ev
##### Annex A
";
    let parsed = parse_text(text, "33511-h00.md");
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    assert_eq!(parsed.document.doc_file, "33511-h00.md");
    assert_eq!(parsed.document.sections.len(), 1);
    let section = &parsed.document.sections[0];
    assert_eq!(section.section_nr, "4.2.1");
    assert_eq!(section.section_title, "Title");
    assert_eq!(section.req_name, "Name");
    // Legacy regexes only consume the space after the colon for
    // Requirement Name; the other fields keep their leading space.
    assert_eq!(section.req_ref, " Ref");
    assert_eq!(section.req_desc, " Desc");
    assert_eq!(section.threat_refs, " Threat");
    assert_eq!(section.testcases.len(), 1);
    let testcase = &section.testcases[0];
    assert_eq!(testcase.header, "Test Name: ");
    assert_eq!(testcase.test_name, "TC_A");
    assert_eq!(testcase.purpose, " Purp");
    assert_eq!(testcase.pre_conditions, " Pre");
    assert_eq!(testcase.exec_steps, " Steps");
    assert_eq!(testcase.exp_results, " Res");
    assert_eq!(testcase.evidence_form, " Ev");
}

#[test]
fn multiline_fields_blank_lines_and_trimming() {
    let text = "\
#### 4.2.2.1 Title
Requirement Name: Name
Purpose: line one
line two

line four
Test Name: TC_A
Execution Steps: step1
step2
Expected Results: res1
res2
##### Annex
";
    let parsed = parse_text(text, "doc.md");
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    let testcase = &parsed.document.sections[0].testcases[0];
    assert_eq!(testcase.purpose, " line one line two <br><br> line four");
    assert_eq!(testcase.exec_steps, " step1 step2");
    assert_eq!(testcase.exp_results, " res1 res2");

    let trimmed = parse_text(
        "### 4.2.1 Title\nPurpose:\n\nfirst\nsecond\n\nTest Name: TC_A\n",
        "",
    );
    let testcase = &trimmed.document.sections[0].testcases[0];
    assert_eq!(testcase.purpose, "first second");
    assert_eq!(testcase.test_name, "TC_A");
}

#[test]
fn multiple_testcases_split_on_test_name_and_pre_conditions() {
    let by_test_name = parse_text(
        "\
### 4.2.1 Title
Requirement Name: Name
Test Name: TC_A
Purpose: P1
Execution Steps: S1
Test Name: TC_B
Purpose: P2
Execution Steps: S2
Pre-Conditions: PreB
##### Annex
",
        "",
    );
    let section = &by_test_name.document.sections[0];
    assert_eq!(section.testcases.len(), 2);
    let first = &section.testcases[0];
    assert_eq!(first.header, "Test Name: ");
    assert_eq!(first.test_name, "TC_A");
    assert_eq!(first.purpose, " P1");
    assert_eq!(first.exec_steps, " S1");
    assert_eq!(first.pre_conditions, "");
    let second = &section.testcases[1];
    assert_eq!(second.header, "");
    assert_eq!(second.test_name, "TC_B");
    assert_eq!(second.purpose, " P2");
    assert_eq!(second.exec_steps, " S2");
    assert_eq!(second.pre_conditions, " PreB");
    assert!(matches!(
        by_test_name.warnings.as_slice(),
        [ScasParseWarning::DuplicateTestcaseAttribute {
            attribute,
            existing_value,
            new_value,
            ..
        }] if attribute == "test_name"
            && existing_value == "TC_A"
            && new_value == "TC_B"
    ));

    let by_preconditions = parse_text(
        "\
### 4.2.1 Title
Test Name: TC_A
Purpose: P1
Pre-Conditions: Pre1
Execution Steps: S1
Pre-Conditions: Pre2
Execution Steps: S2
##### Annex
",
        "",
    );
    let section = &by_preconditions.document.sections[0];
    assert_eq!(section.testcases.len(), 2);
    let first = &section.testcases[0];
    assert_eq!(first.header, "Test Name: ");
    assert_eq!(first.test_name, "TC_A");
    assert_eq!(first.purpose, " P1");
    assert_eq!(first.pre_conditions, " Pre1");
    assert_eq!(first.exec_steps, " S1");
    let second = &section.testcases[1];
    assert_eq!(second.header, "");
    assert_eq!(second.test_name, "TC_A");
    assert_eq!(second.purpose, " P1");
    assert_eq!(second.pre_conditions, " Pre2");
    assert_eq!(second.exec_steps, " S2");
    assert!(matches!(
        by_preconditions.warnings.as_slice(),
        [ScasParseWarning::DuplicateTestcaseAttribute {
            attribute,
            existing_value,
            new_value,
            ..
        }] if attribute == "pre_conditions"
            && existing_value == " Pre1"
            && new_value == " Pre2"
    ));
}

#[test]
fn heading_levels_three_to_six_and_level_two_multiline_end() {
    let text = "\
## 4.1 Two
### 4.2.1 Three
#### 4.2.2.1 Four
##### 4.2.2.1.1 Five
###### 4.2.2.1.1.1 Six
Test Name: TC_A
Purpose: P
##### Annex
";
    let parsed = parse_text(text, "");
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    let numbers: Vec<&str> = parsed
        .document
        .sections
        .iter()
        .map(|section| section.section_nr.as_str())
        .collect();
    assert_eq!(numbers, ["4.2.1", "4.2.2.1", "4.2.2.1.1", "4.2.2.1.1.1"]);
    let titles: Vec<&str> = parsed
        .document
        .sections
        .iter()
        .map(|section| section.section_title.as_str())
        .collect();
    assert_eq!(titles, ["Three", "Four", "Five", "Six"]);
    assert!(parsed.document.sections[0].testcases.is_empty());
    assert!(parsed.document.sections[1].testcases.is_empty());
    assert!(parsed.document.sections[2].testcases.is_empty());
    let testcase = &parsed.document.sections[3].testcases[0];
    assert_eq!(testcase.test_name, "TC_A");
    assert_eq!(testcase.purpose, " P");

    let terminated = parse_text(
        "\
### 4.2.1 Title
Requirement Description: d1
d2
## 4.2 Next
Test Name: TC_A
Purpose: P
##### Annex
",
        "",
    );
    assert_eq!(terminated.document.sections.len(), 1);
    let section = &terminated.document.sections[0];
    assert_eq!(section.req_desc, " d1 d2");
    assert_eq!(section.testcases.len(), 1);
    assert_eq!(section.testcases[0].test_name, "TC_A");
}

#[test]
fn parser_warnings_cover_section_issues_double_space_and_duplicate_split() {
    let text = "\
### 4.2.1 Good
### 4.2 Mismatch
### 4.2.1.2 BadDepth
### 4.2* Star
Purpose: two  spaces
Test Name: TC_A
Purpose: P1
Test Name: TC_B
Purpose: P2
##### Annex
";
    let parsed = parse_text(text, "warn.md");
    assert_eq!(
        parsed.warnings,
        vec![
            ScasParseWarning::SectionLevelMismatch {
                doc_file: "warn.md".to_string(),
                section_level: "###".to_string(),
                section_number: "4.2".to_string(),
                section_title: "Mismatch".to_string(),
            },
            ScasParseWarning::SectionLevelMismatch {
                doc_file: "warn.md".to_string(),
                section_level: "###".to_string(),
                section_number: "4.2.1.2".to_string(),
                section_title: "BadDepth".to_string(),
            },
            ScasParseWarning::SectionNumberInvalidCharacters {
                doc_file: "warn.md".to_string(),
                section_level: "###".to_string(),
                section_number: "4.2*".to_string(),
                section_title: "Star".to_string(),
            },
            ScasParseWarning::SectionLevelMismatch {
                doc_file: "warn.md".to_string(),
                section_level: "###".to_string(),
                section_number: "4.2*".to_string(),
                section_title: "Star".to_string(),
            },
            ScasParseWarning::DoubleWhitespace {
                doc_file: "warn.md".to_string(),
                text: "Purpose: two  spaces".to_string(),
            },
            ScasParseWarning::DuplicateTestcaseAttribute {
                doc_file: "warn.md".to_string(),
                attribute: "test_name".to_string(),
                existing_value: "TC_A".to_string(),
                new_value: "TC_B".to_string(),
            },
        ]
    );
    let numbers: Vec<&str> = parsed
        .document
        .sections
        .iter()
        .map(|section| section.section_nr.as_str())
        .collect();
    assert_eq!(numbers, ["4.2.1", "4.2", "4.2.1.2"]);
}

#[test]
fn annex_heading_stops_parsing_and_flushes_pending_multiline_field() {
    let parsed = parse_text(
        "\
### 4.2.1 Title
Test Name: TC_A
Purpose: P
##### Annex A
Requirement Name: Should not be parsed
Test Name: TC_SECOND
",
        "",
    );
    assert_eq!(parsed.document.sections.len(), 1);
    let section = &parsed.document.sections[0];
    assert_eq!(section.req_name, "");
    assert_eq!(section.testcases.len(), 1);
    let testcase = &section.testcases[0];
    assert_eq!(testcase.test_name, "TC_A");
    assert_eq!(testcase.purpose, " P");

    let lowercase = parse_text(
        "### 4.2.1 Title\nPurpose: before\n##### annex A\nPurpose: after\n",
        "",
    );
    assert_eq!(lowercase.document.sections[0].testcases.len(), 1);
    assert_eq!(
        lowercase.document.sections[0].testcases[0].purpose,
        " before"
    );
}

#[test]
fn markdown_syntax_and_md_unescape_helpers() {
    assert_eq!(
        remove_markdown_syntax("  **Bold** and *ital* and ***both***  "),
        "  Bold and ital and both  "
    );
    assert_eq!(
        md_unescape(r"Requirement Reference: TS 33.117 [1]\_x \<y\> \(z\) a\.b \*c\* \~d\~"),
        r"Requirement Reference: TS 33.117 [1]_x <y> \(z. a.b *c* ~d~"
    );
    assert_eq!(md_unescape("a<br>b<br><br>c"), "a\nb\n\nc");
    assert_eq!(
        md_unescape("NOTE a\u{00ad}b *12* *123* Test case: x"),
        "> NOTE ab 12 *123*  x"
    );
    assert_eq!(md_unescape("  a  \n  b  "), "a\nb");
}

#[test]
fn markdown_syntax_and_md_unescape_in_parse_text() {
    let text = [
        r"### 4.2.1 **Bold** Title",
        r"Requirement Name: **Bold** and *ital*",
        r"Requirement Reference: TS 33.117 [1]\_x \<y\> \(z\) a\.b \*c\* \~d\~",
        "Requirement Description: NOTE this & Test case: stuff & Procedure and execution steps: more & \\*12\\* & soft\u{00ad}hyphen & \\[\\]",
        "Test Name: **TC_BOLD**",
        r"Purpose: line\",
        "Expected Results: a) b",
        "Expected format of evidence: E",
        "##### Annex",
    ]
    .join("\n");
    let parsed = parse_text(&text, "");
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    let section = &parsed.document.sections[0];
    assert_eq!(section.section_nr, "4.2.1");
    assert_eq!(section.section_title, "Bold Title");
    assert_eq!(section.req_name, "Bold and ital");
    assert_eq!(section.req_ref, r" TS 33.117 [1]_x <y> \(z. a.b \c\ ~d~");
    assert_eq!(
        section.req_desc,
        " > NOTE this &  stuff &  more & \\12\\ & softhyphen & []"
    );
    let testcase = &section.testcases[0];
    assert_eq!(testcase.header, "Test Name: ");
    assert_eq!(testcase.test_name, "TC_BOLD");
    assert_eq!(testcase.purpose, " line\\");
    assert_eq!(testcase.exp_results, " a) b");
    assert_eq!(testcase.evidence_form, " E");
}

#[test]
fn parse_ir_reads_constructed_blocks_through_parse_ir() {
    let ir = ir_from_blocks(vec![
        heading(3, "4.2.1 Integrity verification"),
        paragraph("Requirement Name: Integrity verification"),
        paragraph("Requirement Reference: TS 33.117 [1], clause 4.2"),
        paragraph("Requirement Description: Desc"),
        paragraph("Threat Reference: Threat"),
        paragraph("Test Name: TC_INTEGRITY"),
        paragraph("Purpose: Verify integrity."),
        paragraph("Pre-Conditions: Pre"),
        paragraph("Execution Steps: 1) Run check."),
        paragraph("Expected Results: The check passes."),
        paragraph("Expected format of evidence: Screenshot"),
        heading(5, "Annex A"),
        paragraph("Requirement Name: ignored after annex"),
    ]);
    let parsed = parse_ir(&ir);
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    assert_eq!(parsed.document.doc_file, "");
    assert_eq!(parsed.document.sections.len(), 1);
    let section = &parsed.document.sections[0];
    assert_eq!(section.section_nr, "4.2.1");
    assert_eq!(section.section_title, "Integrity verification");
    assert_eq!(section.req_name, "Integrity verification");
    assert_eq!(section.req_ref, " TS 33.117 [1], clause 4.2");
    assert_eq!(section.req_desc, " Desc");
    assert_eq!(section.threat_refs, " Threat");
    let testcase = &section.testcases[0];
    assert_eq!(testcase.header, "Test Name: ");
    assert_eq!(testcase.test_name, "TC_INTEGRITY");
    assert_eq!(testcase.purpose, " Verify integrity.");
    assert_eq!(testcase.pre_conditions, " Pre");
    assert_eq!(testcase.exec_steps, " 1) Run check.");
    assert_eq!(testcase.exp_results, " The check passes.");
    assert_eq!(testcase.evidence_form, " Screenshot");

    let with_doc = parse_ir_with_doc_file(&ir, "33511-h00.md");
    assert_eq!(with_doc.document.doc_file, "33511-h00.md");
}

#[test]
fn parse_ir_splits_paragraph_text_and_table_cells_in_reading_order() {
    let multiline_ir = ir_from_blocks(vec![
        heading(4, "4.2.2.1 Multiline"),
        paragraph("Purpose: line one\nline two\n\nline four"),
        paragraph("Test Name: TC_A"),
        heading(5, "Annex"),
    ]);
    let parsed = parse_ir(&multiline_ir);
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    let testcase = &parsed.document.sections[0].testcases[0];
    assert_eq!(testcase.purpose, " line one line two <br><br> line four");
    assert_eq!(testcase.test_name, "TC_A");

    let table_ir = ir_from_blocks(vec![
        heading(3, "4.2.1 Table"),
        table(vec![
            vec!["Requirement Name: From table"],
            vec!["Purpose: first", "second"],
            vec!["Test Name: TC_TABLE", "Expected Results: R1"],
            vec!["Expected format of evidence: E1\nE2"],
        ]),
        heading(5, "Annex"),
    ]);
    let parsed = parse_ir(&table_ir);
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    let section = &parsed.document.sections[0];
    assert_eq!(section.section_nr, "4.2.1");
    assert_eq!(section.section_title, "Table");
    assert_eq!(section.req_name, "From table");
    let testcase = &section.testcases[0];
    assert_eq!(testcase.header, "Test Name: ");
    assert_eq!(testcase.test_name, "TC_TABLE");
    assert_eq!(testcase.purpose, " first second");
    assert_eq!(testcase.exp_results, " R1");
    assert_eq!(testcase.evidence_form, " E1 E2");
}

#[test]
fn html_table_text_returns_a_normal_tree_without_panicking() {
    let ir = ir_from_blocks(vec![
        heading(3, "4.2.1 HTML"),
        paragraph("<table><tr><td>Purpose: inline</td></tr></table>"),
        heading(5, "Annex"),
    ]);
    let parsed = parse_ir(&ir);
    assert_eq!(parsed.document.sections.len(), 1);
    assert_eq!(parsed.document.sections[0].section_nr, "4.2.1");
    assert!(parsed.document.sections[0].testcases.is_empty());

    let parsed = parse_text("<table>\n<tr><td>Purpose: inline</td></tr>\n</table>\n", "");
    assert!(parsed.document.sections.is_empty());
}

#[test]
fn etsi_pdf_fixture_ir_parses_to_expected_tree() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scas/ir/etsi_sample.pdf");
    let bytes = fs::read(&path).expect("read etsi fixture");
    let ir = parse_pdf(&bytes).expect("parse etsi fixture");
    let parsed = parse_ir(&ir);
    assert!(
        parsed.warnings.is_empty(),
        "warnings: {:?}",
        parsed.warnings
    );
    assert_eq!(parsed.document.sections.len(), 2);

    let first = &parsed.document.sections[0];
    assert_eq!(first.section_nr, "4.2.2");
    assert_eq!(first.section_title, "Security functional requirements");
    assert!(first.testcases.is_empty());

    let section = &parsed.document.sections[1];
    assert_eq!(section.section_nr, "4.2.2.1");
    assert_eq!(section.section_title, "Verification of image integrity");
    assert_eq!(
        section.req_name,
        "Verification of VM software image integrity and authenticity"
    );
    assert_eq!(section.req_ref, " ETSI GS NFV-IFA 010 [2], clause 8.5");
    assert_eq!(
        section.threat_refs,
        " ETSI GS NFV-SEC 028 [1], clause B.3.4.1"
    );
    assert_eq!(section.testcases.len(), 1);
    let testcase = &section.testcases[0];
    assert_eq!(testcase.header, "Test Name: ");
    assert_eq!(testcase.test_name, "TC_VERIFY_IMAGE");
    assert_eq!(testcase.purpose, " To test image verification.");
    assert_eq!(
        testcase.exec_steps,
        " 1) Execution of the verification tool."
    );
    assert_eq!(testcase.exp_results, " The image is verified.");
    assert_eq!(testcase.evidence_form, " Screenshot.");
}
