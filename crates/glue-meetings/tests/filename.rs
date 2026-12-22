//! Parsing tables and fixture-corpus replay for the S6-15 filename hint parser.
//!
//! The synthetic corpus stores the raw input in `input`; the expected object
//! mirrors the legacy `FilenameInfo` fields except `raw`, which is always the
//! original `input` string. Replay asserts that mapping explicitly.

mod support;

use glue_meetings::ingest::filename::{
    normalize_filename, parse_filename, parse_filename_with_tdoc_policy, FilenameInfo,
};
use glue_meetings::policy::{SeparatorSet, SessionPolicy, TextContext};
use serde_json::Value;

use support::read_fixture_json;

fn policy_for_prefix(series_prefix: &str) -> SessionPolicy {
    SessionPolicy::from_legacy_config(
        "SA3#0",
        "SA3#0 Synthetic Filename Test",
        None,
        series_prefix,
        None,
    )
    .unwrap_or_else(|error| panic!("build policy for {series_prefix:?}: {error}"))
}

fn opt_string(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(value.as_str().expect("expected string").to_owned())
    }
}

fn opt_u32(value: &Value) -> Option<u32> {
    if value.is_null() {
        None
    } else {
        Some(
            u32::try_from(value.as_u64().expect("expected integer"))
                .expect("expected u32 revision/version"),
        )
    }
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("expected array")
        .iter()
        .map(|item| item.as_str().expect("expected string item").to_owned())
        .collect()
}

#[test]
fn corpus_replay_matches_expected() {
    let corpus = read_fixture_json("filenames/corpus.json");
    let cases = corpus["cases"].as_array().expect("filename cases");
    assert!(!cases.is_empty());

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let input = case["input"].as_str().expect("case input");
        let prefix = case["series_prefix"].as_str().expect("case series_prefix");
        let expected = &case["expected"];

        let policy = policy_for_prefix(prefix);
        let info = parse_filename(input, &policy);
        let via_tdoc = parse_filename_with_tdoc_policy(input, &policy.tdoc);
        assert_eq!(via_tdoc, info, "case {name}: tdoc-policy entry point");

        let expected_info = FilenameInfo {
            raw: input.to_owned(),
            name: expected["name"].as_str().expect("name").to_owned(),
            normalized: expected["normalized"]
                .as_str()
                .expect("normalized")
                .to_owned(),
            primary_tdoc: opt_string(&expected["primary_tdoc"]),
            working_rev: opt_u32(&expected["working_rev"]),
            document_version: opt_u32(&expected["document_version"]),
            source_hints: string_list(&expected["source_hints"]),
            hint_kind: opt_string(&expected["hint_kind"]),
            confidence: expected["confidence"].as_f64().expect("confidence"),
            tier: u8::try_from(expected["tier"].as_u64().expect("tier")).expect("tier fits u8"),
            extension: expected["extension"]
                .as_str()
                .expect("extension")
                .to_owned(),
            is_shortcut: expected["is_shortcut"].as_bool().expect("is_shortcut"),
            issues: string_list(&expected["issues"]),
        };
        assert_eq!(info, expected_info, "case {name}");
        assert_eq!(info.raw, input, "case {name}: raw keeps original input");
        assert_eq!(
            info.unfiled(),
            info.primary_tdoc.is_none(),
            "case {name}: unfiled helper"
        );
    }
}

#[test]
fn tier0_normalization_and_basename_rules() {
    assert_eq!(
        normalize_filename("draft\u{2011}S3\u{2011}264314\t r1  .docx"),
        "draft-S3-264314 r1 .docx"
    );
    assert_eq!(
        normalize_filename("\u{a0} a\u{2010}b\u{2012}c\u{2013}d\u{2014}e\u{2015}f\u{2212}g \t\n"),
        "a-b-c-d-e-f-g"
    );
    assert_eq!(normalize_filename(""), "");
    assert_eq!(normalize_filename(" \t\u{a0}\n"), "");

    let policy = SessionPolicy::sa3();
    let info = parse_filename("Inbox\\Drafts\\draft_S3-269001-r1.docx", &policy);
    assert_eq!(info.raw, "Inbox\\Drafts\\draft_S3-269001-r1.docx");
    assert_eq!(info.name, "draft_S3-269001-r1.docx");
    assert_eq!(info.normalized, "draft_S3-269001-r1.docx");
    assert_eq!(info.primary_tdoc.as_deref(), Some("S3-269001"));
    assert_eq!(info.working_rev, Some(1));
    assert_eq!(info.confidence, 0.75);

    let posix = parse_filename("Inbox/./Drafts/../draft_S3-269002.docx", &policy);
    assert_eq!(posix.name, "draft_S3-269002.docx");
    assert_eq!(posix.primary_tdoc.as_deref(), Some("S3-269002"));

    let unicode = parse_filename("Ünïcode\u{2014}S3\u{2011}269003\u{a0}r2.docx", &policy);
    assert_eq!(unicode.name, "Ünïcode\u{2014}S3\u{2011}269003\u{a0}r2.docx");
    assert_eq!(unicode.normalized, "Ünïcode-S3-269003 r2.docx");
    assert_eq!(unicode.primary_tdoc.as_deref(), Some("S3-269003"));
    assert_eq!(unicode.working_rev, Some(2));
    assert_eq!(unicode.extension, ".docx");

    let tabbed = parse_filename("draft_S3-269004\u{a0}\t r1  .docx", &policy);
    assert_eq!(tabbed.normalized, "draft_S3-269004 r1 .docx");
    assert_eq!(tabbed.primary_tdoc.as_deref(), Some("S3-269004"));
    assert_eq!(tabbed.working_rev, Some(1));
}

#[test]
fn draft_prefix_variants_and_preference() {
    let policy = SessionPolicy::sa3();

    let cases = [
        ("drafft_S3-269010-r1.docx", "S3-269010", 0.75),
        ("DRAFT-S3-269011.docx", "S3-269011", 0.75),
        ("draft S3-269012.docx", "S3-269012", 0.75),
        ("draft__S3-269013.docx", "S3-269013", 0.75),
        ("draftS3-269014.docx", "S3-269014", 0.75),
        ("2draft_S3-269015.docx", "S3-269015", 0.75),
        ("redraft_S3-269016.docx", "S3-269016", 0.7),
        (
            "Draft LS reply (S3-269017 S6- 269399).docx",
            "S3-269017",
            0.7,
        ),
    ];
    for (input, primary, confidence) in cases {
        let info = parse_filename(input, &policy);
        assert_eq!(info.primary_tdoc.as_deref(), Some(primary), "{input}");
        assert_eq!(info.confidence, confidence, "{input}");
        assert_eq!(info.tier, 1, "{input}");
    }

    // A malformed draft-prefixed token does not become a primary TDoc.
    let malformed = parse_filename("draft_S3-26901-r1.docx", &policy);
    assert!(malformed.primary_tdoc.is_none());
    assert_eq!(malformed.tier, 4);
    assert!(
        malformed
            .issues
            .iter()
            .any(|issue| issue == "malformed_tdoc:S3-26901"),
        "issues: {:?}",
        malformed.issues
    );
    assert_eq!(malformed.confidence, 0.0);
}

#[test]
fn legacy_revision_and_version_regressions() {
    let prefix = "S3-26";
    let mut policy = SessionPolicy::sa3();
    // Use the legacy series prefix expansion for the bare-number hint checks.
    policy.tdoc.series_prefix = prefix.to_owned();

    let attached_cases = [
        ("draft S3-264313r1-New.docx", Some(1)),
        ("draft_S3-264550 -r1 TR.docx", Some(1)),
        ("draft_S3-263832-r3 .docx", Some(3)),
        ("draft_S3-264279_abbreviations-r1.docx", Some(1)),
        ("draft-S3-264561-was-263713 notes r3..docx", Some(3)),
    ];
    for (input, rev) in attached_cases {
        let info = parse_filename(input, &policy);
        assert_eq!(info.working_rev, rev, "{input}");
        assert_eq!(info.document_version, None, "{input}");
    }

    let details = parse_filename("draft_S3-263703-v5-DetailedAgenda.docx", &policy);
    assert_eq!(details.working_rev, None);
    assert_eq!(details.document_version, Some(5));

    let spaced = parse_filename("draft_S3-269020 - r4.docx", &policy);
    assert_eq!(spaced.primary_tdoc.as_deref(), Some("S3-269020"));
    assert_eq!(spaced.working_rev, Some(4));

    let zero = parse_filename("draft_S3-269021_r0.docx", &policy);
    assert_eq!(zero.working_rev, Some(0));

    let padded = parse_filename("draft_S3-269022-r01.docx", &policy);
    assert_eq!(padded.working_rev, Some(1));

    let too_many = parse_filename("draft_S3-269023-r1234.docx", &policy);
    assert_eq!(too_many.primary_tdoc.as_deref(), Some("S3-269023"));
    assert_eq!(too_many.working_rev, None);
    assert_eq!(too_many.document_version, None);

    let version_and_trailing = parse_filename("draft_S3-269024-v2 notes r3.docx", &policy);
    assert_eq!(version_and_trailing.document_version, Some(2));
    assert_eq!(version_and_trailing.working_rev, Some(3));
    assert!(version_and_trailing.issues.is_empty());

    let same_revision = parse_filename("draft_S3-269025-r2 notes r2.docx", &policy);
    assert_eq!(same_revision.working_rev, Some(2));
    assert!(same_revision.issues.is_empty());

    let conflict = parse_filename("draft_S3-269026-r2 notes r3.docx", &policy);
    assert_eq!(conflict.working_rev, Some(2));
    assert_eq!(conflict.issues, vec!["revision_conflict".to_owned()]);

    let trailing_only = parse_filename("draft_S3-269027 notes R3..docx", &policy);
    assert_eq!(trailing_only.working_rev, Some(3));

    // Python suffix semantics include everything after the last dot, so text
    // after the extension is not treated as a trailing revision marker.
    let after_extension = parse_filename("draft_S3-269028.docx r2", &policy);
    assert_eq!(after_extension.working_rev, None);
}

#[test]
fn legacy_hint_regressions() {
    let policy = SessionPolicy::sa3();

    let self_ref = parse_filename(
        "draft_S3-264002r2 merger of 4002 4181 and 3776.docx",
        &policy,
    );
    assert_eq!(self_ref.primary_tdoc.as_deref(), Some("S3-264002"));
    assert_eq!(self_ref.working_rev, Some(2));
    assert_eq!(
        self_ref.source_hints,
        vec!["S3-264181".to_owned(), "S3-263776".to_owned()]
    );
    assert_eq!(self_ref.hint_kind.as_deref(), Some("merger_of"));
    assert_eq!(self_ref.confidence, 0.85);

    let canonical_self = parse_filename(
        "draft-S3-264163-r1-merger_of_S3-263756_S3-263845_S3-264163.docx",
        &policy,
    );
    assert_eq!(
        canonical_self.source_hints,
        vec!["S3-263756".to_owned(), "S3-263845".to_owned()]
    );

    let multiple_groups = parse_filename(
        "draft-S3-264549-r1_revision of 3846_merger of 4123, 4167_A#6.docx",
        &policy,
    );
    assert_eq!(
        multiple_groups.source_hints,
        vec![
            "S3-263846".to_owned(),
            "S3-264123".to_owned(),
            "S3-264167".to_owned()
        ]
    );
    assert_eq!(multiple_groups.hint_kind.as_deref(), Some("revision_of"));
    assert_eq!(multiple_groups.confidence, 0.85);

    let hyphen_chain = parse_filename(
        "draft_S3-264253-r1-merger of 4253-4276-4370-4356-4381-Standalone.docx",
        &policy,
    );
    assert_eq!(hyphen_chain.primary_tdoc.as_deref(), Some("S3-264253"));
    assert_eq!(
        hyphen_chain.source_hints,
        vec![
            "S3-264276".to_owned(),
            "S3-264370".to_owned(),
            "S3-264356".to_owned(),
            "S3-264381".to_owned()
        ]
    );

    let adjacent = parse_filename(
        "draft_S3-264580_r2_ KI (mergingS3-264084, S3-263794).docx",
        &policy,
    );
    assert_eq!(adjacent.working_rev, Some(2));
    assert_eq!(
        adjacent.source_hints,
        vec!["S3-264084".to_owned(), "S3-263794".to_owned()]
    );
    assert_eq!(adjacent.hint_kind.as_deref(), Some("merging"));

    let malformed_recovery = parse_filename("draft_S3-26abcd-r3 was S3-263733_A#8.docx", &policy);
    assert!(malformed_recovery.primary_tdoc.is_none());
    assert!(malformed_recovery.unfiled());
    assert_eq!(
        malformed_recovery.source_hints,
        vec!["S3-263733".to_owned()]
    );
    assert_eq!(malformed_recovery.tier, 3);
    assert_eq!(malformed_recovery.confidence, 0.4);
    assert_eq!(
        malformed_recovery.issues,
        vec!["malformed_tdoc:S3-26abcd".to_owned()]
    );

    let glued_hint = parse_filename(
        "draft_S3-264519-r1_merger_of_S3-263764_S3263763.docx",
        &policy,
    );
    assert_eq!(glued_hint.primary_tdoc.as_deref(), Some("S3-264519"));
    assert_eq!(
        glued_hint.source_hints,
        vec!["S3-263764".to_owned(), "S3-263763".to_owned()]
    );

    let malformed_hint_does_not_steal =
        parse_filename("draft_S3-264089-r1 merging S3-2604090.docx", &policy);
    assert_eq!(
        malformed_hint_does_not_steal.primary_tdoc.as_deref(),
        Some("S3-264089")
    );
    assert!(malformed_hint_does_not_steal.source_hints.is_empty());
    assert_eq!(
        malformed_hint_does_not_steal.hint_kind.as_deref(),
        Some("merging")
    );
    assert_eq!(malformed_hint_does_not_steal.confidence, 0.75);

    let shortcut = parse_filename("draft_S3-264452-r4 was 3799 - A#9.docx.lnk", &policy);
    assert!(shortcut.is_shortcut);
    assert_eq!(shortcut.extension, ".lnk");
    assert_eq!(shortcut.working_rev, Some(4));
    assert_eq!(shortcut.source_hints, vec!["S3-263799".to_owned()]);
}

#[test]
fn hint_phrases_kinds_and_separators() {
    let policy = SessionPolicy::sa3();
    let phrases = [
        ("mergering", "mergering"),
        ("merger of", "merger_of"),
        ("merger_of", "merger_of"),
        ("merger-of", "merger_of"),
        ("merge of", "merge_of"),
        ("merge_of", "merge_of"),
        ("merge-of", "merge_of"),
        ("merging", "merging"),
        ("merged", "merged"),
        ("merger", "merger"),
        ("revision of", "revision_of"),
        ("revision_of", "revision_of"),
        ("revision-of", "revision_of"),
        ("was", "was"),
    ];
    for (phrase, kind) in phrases {
        let input = format!("draft_S3-261000-r1 {phrase} 1001.docx");
        let info = parse_filename(&input, &policy);
        assert_eq!(info.primary_tdoc.as_deref(), Some("S3-261000"), "{input}");
        assert_eq!(info.source_hints, vec!["S3-261001".to_owned()], "{input}");
        assert_eq!(info.hint_kind.as_deref(), Some(kind), "{input}");
        assert_eq!(info.confidence, 0.85, "{input}");
    }

    // Case-insensitive hint phrase, extension and family matching.
    let upper = parse_filename("DRAFT_S3-261010-r1 WAS 1011.DOCX", &policy);
    assert_eq!(upper.primary_tdoc.as_deref(), Some("S3-261010"));
    assert_eq!(upper.source_hints, vec!["S3-261011".to_owned()]);
    assert_eq!(upper.hint_kind.as_deref(), Some("was"));
    assert_eq!(upper.extension, ".docx");
    assert_eq!(upper.confidence, 0.85);

    // All connector separators: whitespace, comma, underscore, plus, hyphen,
    // ampersand and the word `and`.
    let separators = parse_filename(
        "draft_S3-261020-r1 was 1021, 1022_1023+1024-1025 & 1026 and 1027.docx",
        &policy,
    );
    assert_eq!(
        separators.source_hints,
        vec![
            "S3-261021".to_owned(),
            "S3-261022".to_owned(),
            "S3-261023".to_owned(),
            "S3-261024".to_owned(),
            "S3-261025".to_owned(),
            "S3-261026".to_owned(),
            "S3-261027".to_owned()
        ]
    );

    // Duplicate hint tokens are only reported once, in first-seen order.
    let duplicates = parse_filename(
        "draft_S3-261030-r1 was 1031, 1031 and S3-261031.docx",
        &policy,
    );
    assert_eq!(duplicates.source_hints, vec!["S3-261031".to_owned()]);

    // A hint phrase that yields no tokens still records the first hint kind.
    let no_tokens = parse_filename("notes was nothing.docx", &policy);
    assert!(no_tokens.primary_tdoc.is_none());
    assert!(no_tokens.source_hints.is_empty());
    assert_eq!(no_tokens.hint_kind.as_deref(), Some("was"));
    assert_eq!(no_tokens.tier, 4);
    assert_eq!(no_tokens.confidence, 0.0);

    // Hint-before-primary suppresses primary detection and becomes hint-only.
    let hint_first = parse_filename("was S3-261040.docx", &policy);
    assert!(hint_first.primary_tdoc.is_none());
    assert_eq!(hint_first.source_hints, vec!["S3-261040".to_owned()]);
    assert_eq!(hint_first.hint_kind.as_deref(), Some("was"));
    assert_eq!(hint_first.tier, 3);
    assert_eq!(hint_first.confidence, 0.4);
    // Legacy fallback still reports the valid-looking token as malformed when
    // the hint-before-primary rule suppressed primary detection.
    assert_eq!(
        hint_first.issues,
        vec!["malformed_tdoc:S3-261040".to_owned()]
    );

    // Hint phrase directly adjacent to a full TDoc.
    let adjacent = parse_filename("S3-261041-r1 mergingS3-261042.docx", &policy);
    assert_eq!(adjacent.primary_tdoc.as_deref(), Some("S3-261041"));
    assert_eq!(adjacent.source_hints, vec!["S3-261042".to_owned()]);
}

#[test]
fn bare_expansion_and_policy_widths() {
    let sa3 = SessionPolicy::sa3();
    let sa3_25 = policy_for_prefix("S3-25");

    // Bare 4-digit serials expand with the session series prefix.
    let bare_four = parse_filename("notes was 3846.docx", &sa3);
    assert_eq!(bare_four.source_hints, vec!["S3-263846".to_owned()]);
    let bare_four_custom = parse_filename("notes was 3846.docx", &sa3_25);
    assert_eq!(bare_four_custom.source_hints, vec!["S3-253846".to_owned()]);

    // Bare 6-digit totals carry their own year, including prior years.
    let bare_total = parse_filename("was 263713.docx", &sa3);
    assert_eq!(bare_total.source_hints, vec!["S3-263713".to_owned()]);
    let prior_year = parse_filename("draft_S3-261050-r1 was 253713.docx", &sa3);
    assert_eq!(prior_year.primary_tdoc.as_deref(), Some("S3-261050"));
    assert_eq!(prior_year.source_hints, vec!["S3-253713".to_owned()]);

    // Full forms are never restricted to the current year.
    let full_prior = parse_filename("S3-990001.zip", &sa3);
    assert_eq!(full_prior.primary_tdoc.as_deref(), Some("S3-990001"));
    assert_eq!(full_prior.confidence, 0.7);

    // Bare numbers outside a hint phrase stay unfiled.
    for input in [
        "3799.docx",
        "Agenda_2026-10-16_3846.docx",
        "notes was 12345.docx",
        "notes was 2610000.docx",
    ] {
        let info = parse_filename(input, &sa3);
        assert!(info.primary_tdoc.is_none(), "{input}");
        assert!(info.source_hints.is_empty(), "{input}");
        assert_eq!(info.tier, 4, "{input}");
        assert_eq!(info.confidence, 0.0, "{input}");
    }

    // SA2 lexical fixture: family S2, 2+5 = 7 total digits, 5-digit serial bare.
    let sa2 = SessionPolicy::sa2();
    let sa2_full = parse_filename("draft_S2-2600001-r1.docx", &sa2);
    assert_eq!(sa2_full.primary_tdoc.as_deref(), Some("S2-2600001"));
    assert_eq!(sa2_full.working_rev, Some(1));
    assert_eq!(sa2_full.confidence, 0.75);

    let sa2_short = parse_filename("draft_S2-260001-r1.docx", &sa2);
    assert!(sa2_short.primary_tdoc.is_none());
    assert_eq!(sa2_short.tier, 4);
    assert_eq!(
        sa2_short.issues,
        vec!["malformed_tdoc:S2-260001".to_owned()]
    );

    let sa2_cross_group = parse_filename("S3-260001.docx", &sa2);
    assert!(sa2_cross_group.primary_tdoc.is_none());
    assert!(sa2_cross_group.source_hints.is_empty());
    assert!(sa2_cross_group.issues.is_empty());

    let sa2_bare_serial = parse_filename("draft_S2-2600002-r1 was 00003.docx", &sa2);
    assert_eq!(sa2_bare_serial.primary_tdoc.as_deref(), Some("S2-2600002"));
    assert_eq!(sa2_bare_serial.source_hints, vec!["S2-2600003".to_owned()]);

    let sa2_bare_total = parse_filename("draft_S2-2600004-was-2500005.docx", &sa2);
    assert_eq!(sa2_bare_total.primary_tdoc.as_deref(), Some("S2-2600004"));
    assert_eq!(sa2_bare_total.source_hints, vec!["S2-2500005".to_owned()]);

    let sa2_six_digit_hint = parse_filename("draft_S2-2600006-r1 was 260007.docx", &sa2);
    assert_eq!(
        sa2_six_digit_hint.primary_tdoc.as_deref(),
        Some("S2-2600006")
    );
    assert!(sa2_six_digit_hint.source_hints.is_empty());
    assert_eq!(sa2_six_digit_hint.hint_kind.as_deref(), Some("was"));

    let sa2_cross_group_hint = parse_filename("draft_S2-2600007-r1 was S3-260001.docx", &sa2);
    assert_eq!(
        sa2_cross_group_hint.primary_tdoc.as_deref(),
        Some("S2-2600007")
    );
    assert!(sa2_cross_group_hint.source_hints.is_empty());

    // Other-family fallback from legacy config: six total digits.
    let s9 = policy_for_prefix("S9-26");
    assert_eq!(s9.tdoc.family, "S9");
    let s9_info = parse_filename("draft_S9-260001-r1 was 6002.docx", &s9);
    assert_eq!(s9_info.primary_tdoc.as_deref(), Some("S9-260001"));
    assert_eq!(s9_info.source_hints, vec!["S9-266002".to_owned()]);

    // Policy separator flags are honored for filename-hint matching.
    let mut dash_only = SessionPolicy::sa3();
    dash_only.tdoc.separators.filename_hint = SeparatorSet {
        dash: true,
        underscore: false,
        space: false,
        none: false,
    };
    let dash_ok = parse_filename("draft S3-261060-r1.docx", &dash_only);
    assert_eq!(dash_ok.primary_tdoc.as_deref(), Some("S3-261060"));
    let underscore_no = parse_filename("draft_S3_261061-r1.docx", &dash_only);
    assert!(underscore_no.primary_tdoc.is_none());
    let space_no = parse_filename("draft S3 261062-r1.docx", &dash_only);
    assert!(space_no.primary_tdoc.is_none());
    let glued_no = parse_filename("draft S3261063-r1.docx", &dash_only);
    assert!(glued_no.primary_tdoc.is_none());
    assert!(
        dash_only
            .tdoc
            .separators
            .for_context(TextContext::FilenameHint)
            .dash
    );
}

#[test]
fn malformed_tokens_shortcuts_and_unusual_inputs() {
    let policy = SessionPolicy::sa3();

    let malformed_cases = [
        ("draft S3-2690410-r1.docx", "malformed_tdoc:S3-2690410"),
        ("draft_S3-26abcd-r3.docx", "malformed_tdoc:S3-26abcd"),
        ("S3-2610.docx", "malformed_tdoc:S3-2610"),
        ("S3-2690012.docx", "malformed_tdoc:S3-2690012"),
        ("notes S3-26abcd-extra.docx", "malformed_tdoc:S3-26abcd"),
        // Legacy malformed capture is capped at 12 alphanumeric characters.
        (
            "notes S3-261000000000000.docx",
            "malformed_tdoc:S3-261000000000",
        ),
    ];
    for (input, issue) in malformed_cases {
        let info = parse_filename(input, &policy);
        assert!(info.primary_tdoc.is_none(), "{input}");
        assert_eq!(info.tier, 4, "{input}");
        assert_eq!(info.issues, vec![issue.to_owned()], "{input}");
    }

    // Too-short malformed fragments (<2 alnum) are simply ignored.
    let ignored = parse_filename("S3-x.docx", &policy);
    assert!(ignored.primary_tdoc.is_none());
    assert!(ignored.issues.is_empty());

    // All legacy shortcut extensions, case-insensitively.
    for extension in [".lnk", ".desktop", ".exe", ".sh", ".bat", ".cmd", ".ps1"] {
        let input = format!("S3-261070{extension}");
        let info = parse_filename(&input, &policy);
        assert_eq!(info.primary_tdoc.as_deref(), Some("S3-261070"));
        assert_eq!(info.extension, extension);
        assert!(info.is_shortcut, "{input}");
    }
    let upper_shortcut = parse_filename("S3-261071.LNK", &policy);
    assert_eq!(upper_shortcut.extension, ".lnk");
    assert!(upper_shortcut.is_shortcut);
    let document = parse_filename("S3-261072.docx", &policy);
    assert_eq!(document.extension, ".docx");
    assert!(!document.is_shortcut);

    // Python suffix semantics for dotfiles and trailing dots.
    let dotfile = parse_filename(".bashrc", &policy);
    assert_eq!(dotfile.extension, "");
    assert!(!dotfile.is_shortcut);
    let dot_tar = parse_filename("archive.tar.gz", &policy);
    assert_eq!(dot_tar.extension, ".gz");

    // Empty, separator-only and malformed UTF-8-safe inputs never panic.
    for input in ["", " ", "/", "\\", "foo/", ".", "..", "🛡️—.docx", "\u{0}"] {
        let info = parse_filename(input, &policy);
        assert!((0.0..=1.0).contains(&info.confidence), "{input:?}");
        assert!(info.tier == 4, "{input:?}");
        assert!(info.primary_tdoc.is_none(), "{input:?}");
        assert!(info.source_hints.is_empty(), "{input:?}");
    }
    let empty = parse_filename("", &policy);
    assert_eq!(empty.raw, "");
    assert_eq!(empty.name, "");
    assert_eq!(empty.normalized, "");
    assert_eq!(empty.extension, "");
    assert!(empty.unfiled());

    // Parsing is idempotent on raw and the typed info serializes with the
    // legacy/corpus field names.
    let info = parse_filename("draft_S3-261080-r1 was 1081.docx", &policy);
    let again = parse_filename(&info.raw, &policy);
    assert_eq!(info, again);
    let value = serde_json::to_value(&info).expect("serialize FilenameInfo");
    for field in [
        "raw",
        "name",
        "normalized",
        "primary_tdoc",
        "working_rev",
        "document_version",
        "source_hints",
        "hint_kind",
        "confidence",
        "tier",
        "extension",
        "is_shortcut",
        "issues",
    ] {
        assert!(value.get(field).is_some(), "serialized field {field}");
    }
    let roundtrip: FilenameInfo = serde_json::from_value(value).expect("deserialize FilenameInfo");
    assert_eq!(roundtrip, info);
}
