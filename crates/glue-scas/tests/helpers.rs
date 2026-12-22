use glue_scas::{
    doc_number_key, normalize_match, occurrence_matches, parse_section_nr, release_column,
    release_column_label, sanitize_attachment_filename, section_matches, spec_number_display,
    version_display, version_string, Doc,
};

#[test]
fn spec_number_display_matches_legacy_pattern() {
    assert_eq!(spec_number_display("33511"), "33.511");
    assert_eq!(spec_number_display("33129-1"), "33.129-1");
    assert_eq!(spec_number_display("33511-h00"), "33.511-h00");
    assert_eq!(spec_number_display("3312"), "3312");
    assert_eq!(spec_number_display("10000"), "10000");
    assert_eq!(spec_number_display(""), "");
    assert_eq!(spec_number_display("34.511"), "34.511");
}

#[test]
fn release_columns_and_labels() {
    assert_eq!(release_column(0), 0);
    assert_eq!(release_column(16), 0);
    assert_eq!(release_column(17), 17);
    assert_eq!(release_column(20), 20);
    assert_eq!(release_column_label(0), "Other");
    assert_eq!(release_column_label(17), "Rel 17");
    assert_eq!(release_column_label(20), "Rel 20");

    let doc = Doc {
        doc_id: Some("33511-h00".to_owned()),
        doc_number: Some("33511".to_owned()),
        nf_name: Some("NF".to_owned()),
        release: Some(17),
        mid_v: Some(1),
        min_v: Some(2),
    };
    assert_eq!(doc.doc_number_display(), "33.511");
    assert_eq!(doc.version_string(), "17.1.2");
    assert_eq!(doc.release_column(), 17);

    let empty = Doc::default();
    assert_eq!(empty.doc_number_display(), "");
    assert_eq!(empty.version_string(), "0.0.0");
    assert_eq!(empty.release_column(), 0);
}

#[test]
fn normalize_match_removes_whitespace_and_lowercases() {
    assert_eq!(normalize_match("  Test Name\t"), "testname");
    assert_eq!(normalize_match("Test\nName\r\n"), "testname");
    assert_eq!(normalize_match("A\u{00a0}b"), "ab");
    assert_eq!(normalize_match("TC_Alpha"), "tc_alpha");
    assert_eq!(normalize_match(""), "");
    // Close approximation of casefold: non-ASCII lowering still applies.
    assert_eq!(normalize_match("ÄÖ"), "äö");
}

#[test]
fn doc_number_key_strips_dots_and_whitespace() {
    assert_eq!(doc_number_key("33.117"), "33117");
    assert_eq!(doc_number_key(" 33 . 117 "), "33117");
    assert_eq!(doc_number_key("33.129-1"), "33129-1");
    assert_eq!(doc_number_key("10000"), "10000");
    assert_eq!(doc_number_key(""), "");
}

#[test]
fn parse_section_nr_and_occurrence_rules() {
    assert_eq!(
        parse_section_nr("4.3.3.1.2(3)"),
        ("4.3.3.1.2".to_owned(), Some(3))
    );
    assert_eq!(parse_section_nr(" 1.1(12) "), ("1.1".to_owned(), Some(12)));
    assert_eq!(parse_section_nr(" 1.1 "), ("1.1".to_owned(), None));
    assert_eq!(parse_section_nr("1.2(x)"), ("1.2(x)".to_owned(), None));
    assert_eq!(
        parse_section_nr("1.2(3) trailing"),
        ("1.2(3) trailing".to_owned(), None)
    );

    assert!(occurrence_matches(None, None));
    assert!(occurrence_matches(Some(2), Some(2)));
    assert!(!occurrence_matches(Some(2), Some(1)));
    assert!(occurrence_matches(Some(1), None));
    assert!(occurrence_matches(None, Some(1)));
    assert!(!occurrence_matches(Some(2), None));
    assert!(!occurrence_matches(None, Some(2)));

    assert!(section_matches("1.3", Some(1), "1.3(1)"));
    assert!(section_matches("1.3", Some(1), "1.3"));
    assert!(!section_matches("1.3", Some(2), "1.3"));
    // Explicit refinement occurrence overrides a suffix in section_nr.
    assert!(section_matches("1.3(1)", Some(2), "1.3(2)"));
    assert!(!section_matches("1.3(1)", Some(1), "1.3(2)"));
    assert!(!section_matches("", None, "1.3"));
    assert!(!section_matches("1.3", None, "1.4"));
}

#[test]
fn sanitize_attachment_filename_matches_legacy_regex() {
    assert_eq!(
        sanitize_attachment_filename("NF Alpha_10000-a00"),
        "NF_Alpha_10000-a00"
    );
    assert_eq!(sanitize_attachment_filename("a/b c?.json"), "a_b_c_.json");
    assert_eq!(sanitize_attachment_filename("__draft__.md"), "draft__.md");
    assert_eq!(sanitize_attachment_filename("   "), "export");
    assert_eq!(sanitize_attachment_filename("é"), "export");
    assert_eq!(sanitize_attachment_filename(""), "export");
}

#[test]
fn version_display_helpers() {
    assert_eq!(version_display(Some(18), Some(1), Some(2)), "18.1.2");
    assert_eq!(version_display(None, Some(1), None), "0.1.0");
    assert_eq!(version_string(Some(20), Some(0), Some(0)), "20.0.0");
    assert_eq!(version_string(None, None, None), "0.0.0");
}
