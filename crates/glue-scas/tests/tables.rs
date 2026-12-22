//! Integration tests for the legacy SCAS debug table/test-stub exports (S3-03).

use std::fs;
use std::path::PathBuf;

use glue_scas::parser::{parse_text, ScasDocument, ScasSection, ScasTestcase};
use glue_scas::tables::{
    ais_table, ais_table_with_defaults, details_table, doc_nice_name, overview_table, pytest_stubs,
    pytest_stubs_for_file, pytest_stubs_with_metadata, render_export, wrap_text,
    write_pytest_stubs, ExportKind, GeneratedStub, PytestStubMetadata, TableError,
    LEGACY_AIS_REFINEMENT_PREFIX, LEGACY_AIS_VALID_AS_OF,
};
use tempfile::tempdir;

fn sample_doc() -> ScasDocument {
    ScasDocument {
        doc_file: "33511-h00.md".to_owned(),
        sections: vec![
            ScasSection {
                section_nr: "4.2.1".to_owned(),
                section_title: "Registration".to_owned(),
                req_name: "Registration requirement".to_owned(),
                req_ref: "TS 33.501".to_owned(),
                req_desc: "The UE shall register.".to_owned(),
                threat_refs: "TR 33.926".to_owned(),
                testcases: vec![
                    ScasTestcase {
                        header: "Test Name: ".to_owned(),
                        test_name: "TC_REG_001".to_owned(),
                        purpose: " Check registration".to_owned(),
                        pre_conditions: " UE is powered on".to_owned(),
                        exec_steps: " Step 1<br><br>  Step 2".to_owned(),
                        exp_results: " Registration accepted".to_owned(),
                        evidence_form: " PCAP".to_owned(),
                    },
                    ScasTestcase {
                        header: String::new(),
                        test_name: "TC_REG_002".to_owned(),
                        purpose: " Check re-registration".to_owned(),
                        pre_conditions: " UE is registered".to_owned(),
                        exec_steps: " Step 1".to_owned(),
                        exp_results: " Accepted".to_owned(),
                        evidence_form: " Log".to_owned(),
                    },
                ],
            },
            ScasSection {
                section_nr: "4.2.2".to_owned(),
                section_title: "Deregistration".to_owned(),
                req_name: String::new(),
                req_ref: "TS 33.501".to_owned(),
                req_desc: "Deregister.".to_owned(),
                threat_refs: String::new(),
                testcases: vec![ScasTestcase {
                    header: "Test Name / ID: ".to_owned(),
                    test_name: "TC_DEREG_001".to_owned(),
                    purpose: " Check deregistration".to_owned(),
                    pre_conditions: " UE registered".to_owned(),
                    exec_steps: " Step 1".to_owned(),
                    exp_results: " Done".to_owned(),
                    evidence_form: " Log".to_owned(),
                }],
            },
            ScasSection {
                section_nr: "5.0".to_owned(),
                section_title: "No tests".to_owned(),
                testcases: Vec::new(),
                ..ScasSection::default()
            },
        ],
    }
}

fn stub_doc() -> ScasDocument {
    ScasDocument {
        doc_file: "33511-h00.md".to_owned(),
        sections: vec![ScasSection {
            section_nr: "4.2.1".to_owned(),
            section_title: "Registration Check".to_owned(),
            testcases: vec![ScasTestcase {
                header: "Test Name: ".to_owned(),
                test_name: "TC_REG / bad*name-\u{00ad}__x".to_owned(),
                purpose: " Verify UE registration<br><br>  with second paragraph<br><br> and third"
                    .to_owned(),
                pre_conditions: " UE powered on".to_owned(),
                exec_steps: " Step one<br><br>  Step two<br><br> Step three".to_owned(),
                exp_results: " Result one<br><br>  Result two".to_owned(),
                evidence_form: " PCAP".to_owned(),
            }],
            ..ScasSection::default()
        }],
    }
}

#[test]
fn overview_table_matches_legacy_exact() {
    let expected = r#"<!--- OverviewTable -->
<!--- use confluence wiki syntax inside markdown macro when inserting in confluence -->
||Section||Test Suite||Test Case||Interfaces||Description Status||Implementation Status||3GPP CR required||Status Change (Date, Initials)||Comments||
|[#4.2.1]|Registration|TC_REG_001|_|_|_|_|_|_|
|[#4.2.1]|Registration|TC_REG_002|_|_|_|_|_|_|
|[#4.2.2]|Deregistration|TC_DEREG_001|_|_|_|_|_|_|
"#;
    assert_eq!(overview_table(&sample_doc()), expected);
    // The section without test cases contributes no rows.
    assert_eq!(expected.matches("[#").count(), 3);
    // Data rows use single `|` separators while the header uses `||`.
    assert_eq!(
        expected
            .lines()
            .filter(|line| line.starts_with("|[#"))
            .count(),
        3
    );
}

#[test]
fn details_table_matches_legacy_exact() {
    let expected = r#"<!--- DetailsTable -->
<!--- use markdown syntax inside markdown macro when inserting in confluence -->
### 4.2.1
|Section|4.2.1|
|:------|:-----|
|Section Title|Registration|
|Test Case|TC_REG_001|
|References|TS 33.501|
|Requirement Description|The UE shall register.|
|Test Purpose| Check registration|
|Reviewed Releases|_|
|BSI Description|_|
|Open Issues|_|
|Additional Test<br> Requirements|_|
|3GPP CR Suggestions|_|
|Lab/SW Requirements|_|
|Implementation Notes|_|
|Live Network Tracing|_|
----------------------------------------

### 4.2.1
|Section|4.2.1|
|:------|:-----|
|Section Title|Registration|
|Test Case|TC_REG_002|
|References|TS 33.501|
|Requirement Description|The UE shall register.|
|Test Purpose| Check re-registration|
|Reviewed Releases|_|
|BSI Description|_|
|Open Issues|_|
|Additional Test<br> Requirements|_|
|3GPP CR Suggestions|_|
|Lab/SW Requirements|_|
|Implementation Notes|_|
|Live Network Tracing|_|
----------------------------------------

### 4.2.2
|Section|4.2.2|
|:------|:-----|
|Section Title|Deregistration|
|Test Case|TC_DEREG_001|
|References|TS 33.501|
|Requirement Description|Deregister.|
|Test Purpose| Check deregistration|
|Reviewed Releases|_|
|BSI Description|_|
|Open Issues|_|
|Additional Test<br> Requirements|_|
|3GPP CR Suggestions|_|
|Lab/SW Requirements|_|
|Implementation Notes|_|
|Live Network Tracing|_|
----------------------------------------

"#;
    assert_eq!(details_table(&sample_doc()), expected);
    assert_eq!(expected.matches("### 4.2.1").count(), 2);
    assert_eq!(
        expected
            .matches("----------------------------------------")
            .count(),
        3
    );
}

#[test]
fn ais_table_matches_legacy_custom_output_and_defaults() {
    let expected = r#"<!--- AISTable -->
<!--- use markdown syntax inside markdown macro when inserting in confluence -->
#### Refinement ID R_33.117_4.2.1

**Section 4.2.1** Registration

**Valid as of SCAS version:** 16.7.0

**Test Case:** TC_REG_001

**Test Purpose:** Check registration

**Procedure and execution steps:**

**Pre-Condition:**

UE is powered on

**Execution Steps:**

Step 1

Step 2

**Expected Results:**

Registration accepted

**Expected format of evidence:**

PCAP

----------------------------------------

#### Refinement ID R_33.117_4.2.1

**Section 4.2.1** Registration

**Valid as of SCAS version:** 16.7.0

**Test Case:** TC_REG_002

**Test Purpose:** Check re-registration

**Procedure and execution steps:**

**Pre-Condition:**

UE is registered

**Execution Steps:**

Step 1

**Expected Results:**

Accepted

**Expected format of evidence:**

Log

----------------------------------------

#### Refinement ID R_33.117_4.2.2

**Section 4.2.2** Deregistration

**Valid as of SCAS version:** 16.7.0

**Test Case:** TC_DEREG_001

**Test Purpose:** Check deregistration

**Procedure and execution steps:**

**Pre-Condition:**

UE registered

**Execution Steps:**

Step 1

**Expected Results:**

Done

**Expected format of evidence:**

Log

----------------------------------------

"#;
    assert_eq!(ais_table(&sample_doc()), expected);
    assert_eq!(LEGACY_AIS_REFINEMENT_PREFIX, "R_33.117_");
    assert_eq!(LEGACY_AIS_VALID_AS_OF, "16.7.0");
    assert_eq!(expected.matches("R_33.117_").count(), 3);
    assert_eq!(expected.matches("16.7.0").count(), 3);
    // Hardcoded legacy TODO values are documented and parameterisable.
    let custom = ais_table_with_defaults(&sample_doc(), "R_99.999_", "99.0.0");
    assert!(custom.contains("#### Refinement ID R_99.999_4.2.1"));
    assert!(custom.contains("**Valid as of SCAS version:** 99.0.0"));
    assert!(!custom.contains("R_33.117_"));
}

#[test]
fn render_export_dispatches_to_each_table() {
    let doc = sample_doc();
    assert_eq!(
        render_export(&doc, ExportKind::OverviewTable),
        overview_table(&doc)
    );
    assert_eq!(
        render_export(&doc, ExportKind::DetailsTable),
        details_table(&doc)
    );
    assert_eq!(render_export(&doc, ExportKind::AisTable), ais_table(&doc));
}

#[test]
fn pytest_stub_contents_match_legacy_exact() {
    let stubs = pytest_stubs(&stub_doc()).expect("generate stubs");
    assert_eq!(stubs.len(), 1);
    assert_eq!(
        stubs[0].relative_path,
        PathBuf::from("Rel_17/33511_gNB/test_33511_h00_4_2_1.py")
    );
    let expected = concat!(
        "#!/usr/bin/python3\n",
        "\n",
        "from pytest import skip\n",
        "\n",
        "# Function: gNB\n",
        "# Source: 33511-h00.md\n",
        "# Section: 4.2.1\n",
        "# Title: Registration Check\n",
        "# Purpose:\n",
        "#  Verify UE registration\n",
        "# with second paragraph\n",
        "# and third\n",
        "#\n",
        "# Execution Steps:\n",
        "# ----------------\n",
        "#  Step one\n",
        "# Step two\n",
        "# Step three\n",
        "#\n",
        "# Expected Results:\n",
        "# ----------------\n",
        "#  Result one\n",
        "# Result two\n",
        "\n",
        "\n",
        "def test_33511_h00_TC_REG__badname__x():\n",
        "\tskip('Not implemented...')\n",
    );
    assert_eq!(stubs[0].contents, expected);
}

#[test]
fn pytest_stubs_cover_missing_names_and_ordering() {
    let doc = ScasDocument {
        doc_file: "33116-k10.md".to_owned(),
        sections: vec![
            ScasSection {
                section_nr: "4.2.1".to_owned(),
                section_title: "First".to_owned(),
                testcases: vec![
                    ScasTestcase {
                        test_name: "TC_FIRST".to_owned(),
                        purpose: " First purpose".to_owned(),
                        ..ScasTestcase::default()
                    },
                    ScasTestcase {
                        test_name: String::new(),
                        purpose: " Missing name and steps".to_owned(),
                        ..ScasTestcase::default()
                    },
                ],
                ..ScasSection::default()
            },
            ScasSection {
                section_nr: "4.2.2".to_owned(),
                section_title: "Second".to_owned(),
                testcases: vec![ScasTestcase {
                    test_name: String::new(),
                    purpose: " Missing name with steps".to_owned(),
                    exec_steps: " Do something".to_owned(),
                    ..ScasTestcase::default()
                }],
                ..ScasSection::default()
            },
        ],
    };
    let first = pytest_stubs(&doc).expect("generate stubs");
    let second = pytest_stubs(&doc).expect("generate stubs");
    assert_eq!(first, second, "stub ordering must be deterministic");
    assert_eq!(first.len(), 3);

    // Both test cases in section 4.2.1 target the same legacy filename.
    assert_eq!(
        first[0].relative_path,
        PathBuf::from("Rel_20/33116_MME/test_33116_k10_4_2_1.py")
    );
    assert_eq!(first[1].relative_path, first[0].relative_path);
    assert!(first[1].contents.contains(
        "def test_33116_k10_4_2_1():\n\tskip('Missing test case name, missing steps...')\n"
    ));
    assert_eq!(
        first[2].relative_path,
        PathBuf::from("Rel_20/33116_MME/test_33116_k10_4_2_2.py")
    );
    assert!(first[2]
        .contents
        .contains("def test_33116_k10_4_2_2():\n\tskip('Missing test case name...')\n"));

    // Unknown doc numbers have no nice-name folder.
    let unknown = pytest_stubs_for_file(&doc, "33999-h00.md").expect("generate stubs");
    assert_eq!(
        unknown[0].relative_path,
        PathBuf::from("Rel_17/33999/test_33999_h00_4_2_1.py")
    );
    assert!(unknown[0].contents.contains("# Function: \n"));
}

#[test]
fn pytest_metadata_and_validation_errors() {
    assert_eq!(doc_nice_name("33511"), Some("gNB"));
    assert_eq!(doc_nice_name("33129-1"), Some("LI baseline"));
    assert_eq!(doc_nice_name("33818"), Some("VirtNP"));
    assert_eq!(doc_nice_name("00000"), None);

    let meta = PytestStubMetadata::from_file_name("33511-h00.md").expect("valid metadata");
    assert_eq!(meta.doc_num, "33511");
    assert_eq!(meta.version, "h00");
    assert_eq!(meta.nice_name, "gNB");
    assert_eq!(meta.release_number, 17);
    assert_eq!(meta.release_folder(), "Rel_17");
    assert_eq!(meta.folder(), "33511_gNB");

    let explicit = pytest_stubs_with_metadata(&sample_doc(), &meta).expect("generate stubs");
    assert_eq!(explicit.len(), 3);
    assert_eq!(explicit[0].relative_path, meta_path("4.2.1"));

    assert!(matches!(
        PytestStubMetadata::from_file_name("33511.md"),
        Err(TableError::InvalidDocumentName(_))
    ));
    assert!(matches!(
        PytestStubMetadata::from_file_name(""),
        Err(TableError::InvalidDocumentName(_))
    ));
    assert!(matches!(
        PytestStubMetadata::from_file_name("../evil-h00.md"),
        Err(TableError::InvalidDocumentName(_))
    ));

    let mut bad_section = sample_doc();
    bad_section.sections[0].section_nr = "../escape".to_owned();
    assert!(matches!(
        pytest_stubs(&bad_section),
        Err(TableError::InvalidOutputPath { .. })
    ));
}

fn meta_path(section: &str) -> PathBuf {
    PathBuf::from(format!(
        "Rel_17/33511_gNB/test_33511_h00_{}.py",
        section.replace('.', "_")
    ))
}

#[test]
fn write_pytest_stubs_writes_in_order_and_overwrites_duplicates() {
    let dir = tempdir().expect("create temp dir");
    let doc = sample_doc();
    let stubs = pytest_stubs(&doc).expect("generate stubs");
    let written = write_pytest_stubs(dir.path(), &stubs).expect("write stubs");
    assert_eq!(written.len(), 3);
    assert_eq!(written[0], dir.path().join(meta_path("4.2.1")));
    assert_eq!(written[1], written[0], "same-section rows share the path");
    assert_eq!(written[2], dir.path().join(meta_path("4.2.2")));

    let first_path = dir.path().join(meta_path("4.2.1"));
    let second_path = dir.path().join(meta_path("4.2.2"));
    let first_contents = fs::read_to_string(&first_path).expect("read first stub");
    let second_contents = fs::read_to_string(&second_path).expect("read second stub");
    assert_eq!(
        first_contents, stubs[1].contents,
        "later row overwrote earlier"
    );
    assert_eq!(second_contents, stubs[2].contents);
    assert!(!first_contents.contains("TC_REG_001"));
    assert!(first_contents.contains("TC_REG_002"));

    // No files were created outside the temp root.
    let entries: Vec<_> = fs::read_dir(dir.path())
        .expect("read temp dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("Rel_17")]);
}

#[test]
fn write_pytest_stubs_rejects_path_escape_and_absolute_paths() {
    let dir = tempdir().expect("create temp dir");
    let stub = |relative_path: &str| GeneratedStub {
        relative_path: PathBuf::from(relative_path),
        contents: "should not be written\n".to_owned(),
    };

    let parent = dir.path().parent().expect("temp dir parent").to_path_buf();
    let escaped = parent.join("tables-escape.py");
    let _ = fs::remove_file(&escaped);

    assert!(matches!(
        write_pytest_stubs(dir.path(), &[stub("../tables-escape.py")]),
        Err(TableError::Path(_))
    ));
    assert!(matches!(
        write_pytest_stubs(dir.path(), &[stub("/tmp/tables-absolute.py")]),
        Err(TableError::Path(_))
    ));
    assert!(matches!(
        write_pytest_stubs(dir.path(), &[stub("")]),
        Err(TableError::Path(_))
    ));
    assert!(matches!(
        write_pytest_stubs(dir.path(), &[stub(".")]),
        Err(TableError::InvalidOutputPath { .. })
    ));
    assert!(!escaped.exists());
    assert!(!std::path::Path::new("/tmp/tables-absolute.py").exists());

    // Invalid entries later in the batch are rejected before any write.
    let valid = stub("Rel_17/ok.py");
    let invalid = stub("../bad.py");
    assert!(write_pytest_stubs(dir.path(), &[valid, invalid]).is_err());
    assert!(!dir.path().join("Rel_17/ok.py").exists());
}

#[cfg(unix)]
#[test]
fn write_pytest_stubs_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let root_dir = tempdir().expect("create root temp dir");
    let outside_dir = tempdir().expect("create outside temp dir");
    symlink(outside_dir.path(), root_dir.path().join("Rel_17")).expect("create symlink");

    let stub = GeneratedStub {
        relative_path: PathBuf::from("Rel_17/escape.py"),
        contents: "nope\n".to_owned(),
    };
    assert!(matches!(
        write_pytest_stubs(root_dir.path(), &[stub]),
        Err(TableError::InvalidOutputPath { .. })
    ));
    assert!(!outside_dir.path().join("escape.py").exists());
}

#[test]
fn wrap_text_matches_legacy_textwrap() {
    let long = "The purpose of this test is to verify that a very long registration procedure with many words wraps at the legacy width of ninety seven characters and uses the hash tab subsequent indent correctly.";
    assert_eq!(
        wrap_text(long),
        "The purpose of this test is to verify that a very long registration procedure with many words\n#\twraps at the legacy width of ninety seven characters and uses the hash tab subsequent indent\n#\tcorrectly."
    );
    assert_eq!(
        wrap_text("  leading  and trailing  "),
        "  leading  and trailing"
    );
    assert_eq!(wrap_text("   "), "");
    assert_eq!(wrap_text("a\tb"), "a       b");
    assert_eq!(wrap_text("line1\nline2"), "line1\nline2");
    assert_eq!(
        wrap_text(&"foo-bar-baz ".repeat(12)),
        "foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz\n#\tfoo-bar-baz foo-bar-baz foo-bar-baz foo-bar-baz"
    );
    assert_eq!(
        wrap_text(&"one -- two ".repeat(12)),
        "one -- two one -- two one -- two one -- two one -- two one -- two one -- two one -- two one --\n#\ttwo one -- two one -- two one -- two"
    );
    assert_eq!(
        wrap_text(&"supercalifragilistic-".repeat(6)),
        "supercalifragilistic-supercalifragilistic-supercalifragilistic-supercalifragilistic-\n#\tsupercalifragilistic-supercalifragilistic-"
    );
    assert_eq!(
        wrap_text(&"hello\u{00a0}world ".repeat(12)),
        "hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world\n#\thello\u{00a0}world hello\u{00a0}world hello\u{00a0}world hello\u{00a0}world"
    );
    assert_eq!(
        wrap_text(&"x".repeat(120)),
        format!("{}\n#\t{}", "x".repeat(97), "x".repeat(23))
    );
}

#[test]
fn works_with_parsed_document() {
    let parsed = parse_text(
        "\
### 4.2.1 Registration
Requirement Name: Registration requirement
Requirement Reference: TS 33.501
Requirement Description: The UE shall register.
Test Name: TC_REG_001
Purpose: Check registration
Pre-Conditions: UE is powered on
Execution Steps: Step 1
Expected Results: Registration accepted
Expected format of evidence: PCAP
##### Annex A
",
        "33511-h00.md",
    );
    let doc = parsed.document;
    let overview = overview_table(&doc);
    assert!(overview.contains("|[#4.2.1]|Registration|TC_REG_001|_|_|_|_|_|_|"));
    let details = details_table(&doc);
    assert!(details.contains("### 4.2.1\n|Section|4.2.1|"));
    assert!(details.contains("|References| TS 33.501|"));
    let ais = ais_table(&doc);
    assert!(ais.contains("#### Refinement ID R_33.117_4.2.1"));
    let stubs = pytest_stubs(&doc).expect("generate stubs");
    assert_eq!(stubs.len(), 1);
    assert_eq!(
        stubs[0].relative_path,
        PathBuf::from("Rel_17/33511_gNB/test_33511_h00_4_2_1.py")
    );
}
