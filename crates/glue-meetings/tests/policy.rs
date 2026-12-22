//! Parsing tables for the generic Mirko session policy (S6-01).

use glue_meetings::policy::{
    canonical_meeting_tag, find_meeting_tags, normalize_meeting_tag, AgendaDialect,
    ContextSeparators, IdentityPolicy, PolicyError, PolicyOverride, PolicyTemplate, RemoteLayout,
    SeparatorSet, SessionPolicy, TagMatchMode, TdocLexicalPolicy, TextContext,
};

fn canonicals(matches: &[glue_meetings::policy::TdocMatch]) -> Vec<&str> {
    matches.iter().map(|item| item.canonical.as_str()).collect()
}

#[test]
fn sa3_full_form_parsing_table() {
    let policy = SessionPolicy::sa3().tdoc;
    let cases: &[(&str, &[&str])] = &[
        ("S3-260001", &["S3-260001"]),
        ("S3_260001", &["S3-260001"]),
        ("S3 260001", &["S3-260001"]),
        ("S3260001", &["S3-260001"]),
        ("s3-260001", &["S3-260001"]),
        ("S3\u{2011}260001", &["S3-260001"]),
        ("S3\u{a0}260001", &["S3-260001"]),
        ("S3\t260001", &["S3-260001"]),
        // Full forms are not restricted to the current year.
        ("S3-240001", &["S3-240001"]),
        ("S3-990001", &["S3-990001"]),
        // Wrong width and malformed tokens are rejected.
        ("S3-26001", &[]),
        ("S3-2600012", &[]),
        ("S3-26abcd", &[]),
        ("S3--260001", &[]),
        // Cross-group tokens are rejected under SA3.
        ("S2-260001", &[]),
        ("S6-263386", &[]),
        ("SP-260001", &[]),
        // Legacy boundaries: no embedded leading alphanumeric, but trailing
        // revision/letters are allowed as in legacy filename parsing.
        ("XS3-260001", &[]),
        ("S3-2600012", &[]),
        ("_S3-260001", &["S3-260001"]),
        ("draft_S3-264202", &["S3-264202"]),
        ("S3-264313r1", &["S3-264313"]),
    ];
    for (input, expected) in cases {
        let matches = policy.find_full_matches(input);
        assert_eq!(
            canonicals(&matches),
            *expected,
            "find_full_matches({input:?})"
        );
    }
}

#[test]
fn sa3_parse_full_and_canonicalize() {
    let policy = SessionPolicy::sa3().tdoc;

    let key = policy.parse_full("S3-260001").expect("valid SA3 TDoc");
    assert_eq!(key.raw, "S3-260001");
    assert_eq!(key.canonical, "S3-260001");
    assert_eq!(key.family, "S3");
    assert_eq!(key.year, "26");
    assert_eq!(key.serial, "0001");

    let messy = policy.parse_full(" s3_260001 ").expect("trimmed SA3 TDoc");
    assert_eq!(messy.raw, "s3_260001");
    assert_eq!(messy.canonical, "S3-260001");
    assert_eq!(messy.year, "26");
    assert_eq!(messy.serial, "0001");

    assert_eq!(
        policy.canonicalize("S3-240001"),
        Some("S3-240001".to_owned())
    );
    assert_eq!(
        policy.canonicalize("s3 260001"),
        Some("S3-260001".to_owned())
    );
    assert_eq!(policy.canonicalize("S3-26001"), None);
    assert_eq!(policy.canonicalize("S3-260001x"), None);

    assert!(matches!(
        policy.parse_full("S2-260001"),
        Err(PolicyError::CrossGroupTdoc { .. })
    ));
    assert!(matches!(
        policy.parse_full("S3-26001"),
        Err(PolicyError::WrongTdocWidth { found: 5, .. })
    ));
    assert!(matches!(
        policy.parse_full("S3-2600012"),
        Err(PolicyError::WrongTdocWidth { found: 7, .. })
    ));
    assert!(matches!(
        policy.parse_full("S3-26abcd"),
        Err(PolicyError::WrongTdocWidth { .. })
    ));
    assert!(matches!(
        policy.parse_full("banana"),
        Err(PolicyError::InvalidTdocFormat { .. })
    ));
    assert!(matches!(
        policy.parse_full("   "),
        Err(PolicyError::InvalidTdocFormat { .. })
    ));
}

#[test]
fn sa2_lexical_fixture_accepts_seven_digit_tdocs_only() {
    let policy = SessionPolicy::sa2();
    assert_eq!(policy.tdoc.family, "S2");
    assert_eq!(policy.tdoc.year_digits, 2);
    assert_eq!(policy.tdoc.serial_digits, 5);
    assert_eq!(policy.tdoc.total_digits(), 7);
    assert!(policy.tdoc.validate().is_ok());
    assert!(!policy.agenda.certified);
    assert_eq!(policy.remote.excel, "S2-26_meeting_allocation.xlsx");

    let cases: &[(&str, &[&str])] = &[
        ("S2-2600001", &["S2-2600001"]),
        ("S2_2600001", &["S2-2600001"]),
        ("S2 2600001", &["S2-2600001"]),
        ("S22600001", &["S2-2600001"]),
        ("s2-2600001", &["S2-2600001"]),
        ("S2-2306210", &["S2-2306210"]),
        // SA3 six-digit width is not SA2.
        ("S2-260001", &[]),
        ("S2-26000001", &[]),
        // Cross-group SA3 token rejected under SA2.
        ("S3-2600001", &[]),
        // Embedded longer digit runs rejected.
        ("S2-26000012", &[]),
        ("XS2-2600001", &[]),
    ];
    for (input, expected) in cases {
        let matches = policy.tdoc.find_full_matches(input);
        assert_eq!(
            canonicals(&matches),
            *expected,
            "SA2 find_full_matches({input:?})"
        );
    }

    let key = policy
        .tdoc
        .parse_full("S2-2400001")
        .expect("prior-year SA2");
    assert_eq!(key.canonical, "S2-2400001");
    assert_eq!(key.year, "24");
    assert_eq!(key.serial, "00001");

    assert!(matches!(
        policy.tdoc.parse_full("S2-260001"),
        Err(PolicyError::WrongTdocWidth { found: 6, .. })
    ));
    assert!(matches!(
        policy.tdoc.parse_full("S3-2600001"),
        Err(PolicyError::CrossGroupTdoc { .. })
    ));

    // Bare forms follow the SA2 prefix/width in hint and manual-link contexts.
    assert_eq!(
        canonicals(
            &policy
                .tdoc
                .matches_for_context("draft was 12345", TextContext::FilenameHint)
        ),
        ["S2-2612345"]
    );
    assert_eq!(
        canonicals(
            &policy
                .tdoc
                .matches_for_context("was 2601234", TextContext::ManualLink)
        ),
        ["S2-2601234"]
    );
    assert!(policy
        .tdoc
        .matches_for_context("12345 2601234", TextContext::Mail)
        .is_empty());
}

#[test]
fn sa1_template_is_named_uncertified_with_documented_width() {
    let policy = SessionPolicy::sa1();
    assert_eq!(policy.tdoc.family, "S1");
    assert_eq!(policy.tdoc.year_digits, 2);
    // Documented assumption until an SA1 fixture exists.
    assert_eq!(policy.tdoc.serial_digits, 4);
    assert_eq!(policy.tdoc.total_digits(), 6);
    assert!(!policy.agenda.certified);
    assert_eq!(policy.remote.excel, "S1-26_meeting_allocation.xlsx");
    assert!(policy.validate().is_ok());

    assert_eq!(
        policy.tdoc.canonicalize("s1_260001"),
        Some("S1-260001".to_owned())
    );
    assert_eq!(policy.tdoc.canonicalize("S1-2600001"), None);
    assert_eq!(policy.tdoc.canonicalize("S2-260001"), None);
}

#[test]
fn tdoc_policy_validation_errors_are_typed() {
    let valid = TdocLexicalPolicy::new("S3", "S3-26", 2, 4).expect("valid policy");

    let mut bad_family = valid.clone();
    bad_family.family = String::new();
    assert!(matches!(
        bad_family.validate(),
        Err(PolicyError::InvalidFamily(_))
    ));

    let mut bad_year = valid.clone();
    bad_year.year_digits = 0;
    assert_eq!(bad_year.validate(), Err(PolicyError::InvalidYearDigits(0)));

    let mut bad_serial = valid.clone();
    bad_serial.serial_digits = 0;
    assert_eq!(
        bad_serial.validate(),
        Err(PolicyError::InvalidSerialDigits(0))
    );

    let mut bad_prefix = valid.clone();
    bad_prefix.series_prefix = "S3 26".to_owned();
    assert!(matches!(
        bad_prefix.validate(),
        Err(PolicyError::InvalidSeriesPrefix(_))
    ));

    let mut wrong_family = valid.clone();
    wrong_family.series_prefix = "S2-26".to_owned();
    assert!(matches!(
        wrong_family.validate(),
        Err(PolicyError::PrefixFamilyMismatch { .. })
    ));

    let mut no_separators = valid.clone();
    no_separators.separators = ContextSeparators {
        agenda: SeparatorSet {
            dash: false,
            underscore: false,
            space: false,
            none: false,
        },
        workbook: SeparatorSet::legacy_default(),
        mail: SeparatorSet::legacy_default(),
        filename_hint: SeparatorSet::legacy_default(),
        manual_link: SeparatorSet::legacy_default(),
    };
    assert_eq!(
        no_separators.validate(),
        Err(PolicyError::InvalidSeparators { context: "agenda" })
    );

    assert!(TdocLexicalPolicy::new("s3", "s3-26", 2, 4).is_ok());
    assert!(TdocLexicalPolicy::new("S3", "S3-2", 2, 4).is_err());
    assert!(TdocLexicalPolicy::new("S3", "banana", 2, 4).is_err());
}

#[test]
fn full_forms_allowed_in_all_contexts_and_bare_forms_restricted() {
    let policy = SessionPolicy::sa3().tdoc;

    for context in TextContext::ALL {
        let matches = policy.matches_for_context("S3-264202", context);
        assert_eq!(
            canonicals(&matches),
            ["S3-264202"],
            "full form in {context:?}"
        );
        let bare = policy.matches_for_context("draft was 3846", context);
        if matches!(context, TextContext::FilenameHint | TextContext::ManualLink) {
            assert_eq!(
                canonicals(&bare),
                ["S3-263846"],
                "bare expansion in {context:?}"
            );
        } else {
            assert!(bare.is_empty(), "bare number rejected in {context:?}");
        }
        let bare_total = policy.matches_for_context("was 263713", context);
        if matches!(context, TextContext::FilenameHint | TextContext::ManualLink) {
            assert_eq!(
                canonicals(&bare_total),
                ["S3-263713"],
                "bare total expansion in {context:?}"
            );
        } else {
            assert!(bare_total.is_empty(), "bare total rejected in {context:?}");
        }
    }

    // Generic text keeps full forms but ignores bare numbers.
    let mixed = policy.matches_for_context(
        "S3-264202 and S3-264999 plus 3846 263713",
        TextContext::Mail,
    );
    assert_eq!(canonicals(&mixed), ["S3-264202", "S3-264999"]);
    let agenda = policy.matches_for_context("264202 3846 S3-264998", TextContext::Agenda);
    assert_eq!(canonicals(&agenda), ["S3-264998"]);
    let workbook = policy.matches_for_context("264202 / 3846 / S3-264997", TextContext::Workbook);
    assert_eq!(canonicals(&workbook), ["S3-264997"]);
}

#[test]
fn per_context_separator_policy_is_enforced() {
    let mut policy = SessionPolicy::sa3().tdoc;
    policy.separators.agenda = SeparatorSet {
        dash: true,
        underscore: false,
        space: false,
        none: false,
    };
    policy.separators.mail = SeparatorSet {
        dash: true,
        underscore: true,
        space: true,
        none: false,
    };

    // find_full_matches uses the union so all policy separators appear.
    assert_eq!(policy.find_full_matches("S3-260001").len(), 1);
    assert_eq!(policy.find_full_matches("S3_260001").len(), 1);
    assert_eq!(policy.find_full_matches("S3 260001").len(), 1);
    assert_eq!(policy.find_full_matches("S3260001").len(), 1);

    assert_eq!(
        canonicals(&policy.matches_for_context("S3-260001", TextContext::Agenda)),
        ["S3-260001"]
    );
    assert!(policy
        .matches_for_context("S3_260001", TextContext::Agenda)
        .is_empty());
    assert!(policy
        .matches_for_context("S3 260001", TextContext::Agenda)
        .is_empty());
    assert!(policy
        .matches_for_context("S3260001", TextContext::Agenda)
        .is_empty());
    assert_eq!(
        canonicals(&policy.matches_for_context("S3_260001", TextContext::Mail)),
        ["S3-260001"]
    );
    assert!(policy
        .matches_for_context("S3260001", TextContext::Mail)
        .is_empty());
}

#[test]
fn filename_hint_legacy_expansion_cases() {
    let policy = SessionPolicy::sa3().tdoc;

    // From legacy tests/test_filename.py: revision/merge hint chains.
    let matches = policy.matches_for_context(
        "draft-S3-264549-r1_revision of 3846_merger of 4123, 4167_A#6.docx",
        TextContext::FilenameHint,
    );
    assert_eq!(
        canonicals(&matches),
        ["S3-264549", "S3-263846", "S3-264123", "S3-264167"]
    );

    // Hyphen chain with a trailing title-like token stops the run.
    let matches = policy.matches_for_context(
        "draft-S3-264452-r4 was 3799 - A#9.docx.lnk",
        TextContext::FilenameHint,
    );
    assert_eq!(canonicals(&matches), ["S3-264452", "S3-263799"]);
    let hint = &matches[1];
    assert_eq!(hint.raw, "3799");
    assert_eq!(
        &"draft-S3-264452-r4 was 3799 - A#9.docx.lnk"[hint.start..hint.end],
        "3799"
    );

    // Bare six-digit hint expands with the family, retaining the prior year.
    let matches = policy.matches_for_context(
        "draft-S3-264561-was-263713 notes r3..docx",
        TextContext::FilenameHint,
    );
    assert_eq!(canonicals(&matches), ["S3-264561", "S3-263713"]);

    // Adjacent hint phrase and full token.
    let matches = policy.matches_for_context(
        "draft_S3-264580_r2_ KI (mergingS3-264084, S3-263794).docx",
        TextContext::FilenameHint,
    );
    assert_eq!(
        canonicals(&matches),
        ["S3-264580", "S3-264084", "S3-263794"]
    );

    // Malformed full token after a hint must not steal a token or match.
    let matches = policy.matches_for_context(
        "draft_S3-264089-r1 merging S3-2604090.docx",
        TextContext::FilenameHint,
    );
    assert_eq!(canonicals(&matches), ["S3-264089"]);

    // Unicode dash/nbsp normalization in filenames.
    let matches = policy.matches_for_context(
        "draft\u{2011}S3\u{2011}264314\u{a0}was\u{a0}3846.docx",
        TextContext::FilenameHint,
    );
    assert_eq!(canonicals(&matches), ["S3-264314", "S3-263846"]);

    // Without a legacy hint phrase, dates/bare numbers are not guessed.
    assert!(policy
        .matches_for_context("Agenda_2026-10-16_3846.docx", TextContext::FilenameHint)
        .is_empty());
    assert!(policy
        .matches_for_context("3846.docx", TextContext::FilenameHint)
        .is_empty());

    // The connector `and` and hyphen chains from legacy filename hints.
    let matches = policy.matches_for_context(
        "draft_S3-264253-r1-merger of 4253-4276-4370-4356-4381-Standalone.docx",
        TextContext::FilenameHint,
    );
    assert_eq!(
        canonicals(&matches),
        [
            "S3-264253",
            "S3-264253", // 4253 expands to the primary TDoc; S6-15 filters self-references
            "S3-264276",
            "S3-264370",
            "S3-264356",
            "S3-264381",
        ]
    );
}

#[test]
fn manual_link_context_accepts_bare_forms_and_rejects_cross_group() {
    let policy = SessionPolicy::sa3().tdoc;

    assert_eq!(
        canonicals(&policy.matches_for_context("3846", TextContext::ManualLink)),
        ["S3-263846"]
    );
    assert_eq!(
        canonicals(&policy.matches_for_context("manual-link/263713.docx", TextContext::ManualLink)),
        ["S3-263713"]
    );
    assert_eq!(
        canonicals(&policy.matches_for_context("see S3-264202 and 3846", TextContext::ManualLink)),
        ["S3-264202", "S3-263846"]
    );
    assert!(policy
        .matches_for_context("S2-260001", TextContext::ManualLink)
        .is_empty());
    assert!(policy
        .matches_for_context("XS3-260001", TextContext::ManualLink)
        .is_empty());
}

#[test]
fn manual_and_filename_bare_expansion_use_session_series_prefix() {
    let policy = SessionPolicy::from_legacy_config("SA3#129", "SA3#129 Tokyo", None, "S3-25", None)
        .expect("legacy policy");
    assert_eq!(
        canonicals(
            &policy
                .tdoc
                .matches_for_context("was 3846", TextContext::FilenameHint)
        ),
        ["S3-253846"]
    );
    assert_eq!(
        canonicals(
            &policy
                .tdoc
                .matches_for_context("3846", TextContext::ManualLink)
        ),
        ["S3-253846"]
    );
    // Bare total form carries its own year, not the expansion prefix year.
    assert_eq!(
        canonicals(
            &policy
                .tdoc
                .matches_for_context("was 263713", TextContext::FilenameHint)
        ),
        ["S3-263713"]
    );
}

#[test]
fn multiple_matches_positions_and_non_overlap() {
    let policy = SessionPolicy::sa3().tdoc;
    let text = "first S3-260001 then s3_240002 and S3-260001";
    let matches = policy.matches_for_context(text, TextContext::Mail);
    assert_eq!(matches.len(), 3);
    let expected = [
        ("S3-260001", "S3-260001", text.find("S3-260001").unwrap()),
        ("s3_240002", "S3-240002", text.find("s3_240002").unwrap()),
        ("S3-260001", "S3-260001", text.rfind("S3-260001").unwrap()),
    ];
    for (item, (raw, canonical, start)) in matches.iter().zip(expected) {
        assert_eq!(item.raw, raw);
        assert_eq!(item.canonical, canonical);
        assert_eq!(item.start, start);
        assert_eq!(item.end, start + raw.len());
    }
    assert!(matches[0].end <= matches[1].start);
    assert!(matches[1].end <= matches[2].start);

    // Offsets are byte offsets, not char counts.
    let unicode = "ä S3-260001";
    let matches = policy.find_full_matches(unicode);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].start, 3);
    assert_eq!(&unicode[matches[0].start..matches[0].end], "S3-260001");

    // Wrong-width token does not yield a shorter embedded match.
    assert!(policy.find_full_matches("S3-2600012").is_empty());
    let combined = policy.find_full_matches("S3-2600012 S3-260003");
    assert_eq!(canonicals(&combined), ["S3-260003"]);
}

#[test]
fn tags_normalization_and_canonicalization_table() {
    let keys: &[(&str, &str)] = &[
        ("SA3#130", "SA3130"),
        ("sa3#130", "SA3130"),
        ("  SA3 # 130  ", "SA3130"),
        ("SA-3_#130!", "SA3130"),
        ("S3 # 1", "S31"),
        ("", ""),
    ];
    for (input, expected) in keys {
        assert_eq!(
            normalize_meeting_tag(input),
            *expected,
            "normalize {input:?}"
        );
    }

    let canonical: &[(&str, Option<&str>)] = &[
        ("SA3#130", Some("SA3#130")),
        ("sa3#130", Some("SA3#130")),
        ("  SA3 # 130  ", Some("SA3#130")),
        ("SA3# 130", Some("SA3#130")),
        ("SA3#0130", Some("SA3#0130")),
        ("SA#1", Some("SA#1")),
        ("SA33#1", None),
        ("S3#1", None),
        ("SA3", None),
        ("SA3#", None),
        ("SA3#130x", None),
    ];
    for (input, expected) in canonical {
        assert_eq!(
            canonical_meeting_tag(input).as_deref(),
            *expected,
            "canonicalize {input:?}"
        );
    }
}

#[test]
fn meeting_tag_detection_indexes_all_tags_and_first_tag_matching() {
    let found = find_meeting_tags("[SA3#130][S3-264202] Re: [sa3#131] status");
    assert_eq!(
        found
            .iter()
            .map(|item| item.canonical.as_str())
            .collect::<Vec<_>>(),
        ["SA3#130", "SA3#131"]
    );
    assert_eq!(found[0].raw, "SA3#130");
    assert_eq!(
        &"[SA3#130][S3-264202] Re: [sa3#131] status"[found[1].start..found[1].end],
        "sa3#131"
    );

    assert!(find_meeting_tags("fooSA3#130").is_empty());
    assert!(find_meeting_tags("SA3#130abc").is_empty());
    assert!(find_meeting_tags("S3#130").is_empty());
    assert!(find_meeting_tags("ABCDE#1").is_empty());
    assert!(find_meeting_tags("no tags S3-264202").is_empty());

    let tags = vec!["SA3#130".to_owned()];
    let identity = IdentityPolicy::new("SA3#130", "SA3#130 Prague", Some(&tags)).unwrap();
    assert_eq!(identity.tag_match_mode, TagMatchMode::FirstDetected);
    assert!(identity.matches_text("[SA3#130] hello"));
    assert!(!identity.matches_text("[SA3#131][SA3#130] hello"));
    assert!(!identity.matches_text("untagged hello"));

    // Every detected tag is returned/indexable, but FirstDetected only checks
    // the first tag.
    let detected_both = vec!["SA3#131".to_owned(), "SA3#130".to_owned()];
    assert!(!identity.accepts_detected(&detected_both));
    assert_eq!(identity.matching_detected(["SA3#131", "SA3#130"]), None);

    let mut any_mode = identity.clone();
    any_mode.tag_match_mode = TagMatchMode::AnyDetected;
    assert!(any_mode.accepts_detected(&detected_both));
    assert_eq!(
        any_mode.matching_detected(["SA3#131", "SA3#130"]),
        Some("SA3#130")
    );

    // Multiple accepted tags work under both modes; first-tag compatibility
    // considers only the first detected tag even if a later one matches.
    let accepted = vec!["SA3#130".to_owned(), "SA3#131".to_owned()];
    let multi = IdentityPolicy::new("SA3#130", "SA3#130 Prague", Some(&accepted)).unwrap();
    let detected_out_of_order = vec!["SA3#132".to_owned(), "SA3#131".to_owned()];
    assert!(!multi.accepts_detected(&detected_out_of_order));
    let mut multi_any = multi.clone();
    multi_any.tag_match_mode = TagMatchMode::AnyDetected;
    assert!(multi_any.accepts_detected(&detected_out_of_order));
}

#[test]
fn legacy_synthesis_defaults_and_template_selection() {
    let policy =
        SessionPolicy::from_legacy_config("SA3#130", "SA3#130 Prague", None, "S3-26", None)
            .expect("synthesized SA3 policy");
    assert_eq!(policy.identity.meeting_id, "SA3#130");
    assert_eq!(policy.identity.display_title, "SA3#130 Prague");
    assert_eq!(policy.identity.accepted_tags, ["SA3#130"]);
    assert_eq!(policy.identity.tag_match_mode, TagMatchMode::FirstDetected);
    assert_eq!(policy.tdoc.family, "S3");
    assert_eq!(policy.tdoc.series_prefix, "S3-26");
    assert_eq!(policy.tdoc.year_digits, 2);
    assert_eq!(policy.tdoc.serial_digits, 4);
    assert!(policy.agenda.certified);
    assert_eq!(policy.agenda, AgendaDialect::sa3_default());
    assert_eq!(policy.remote.base_path, "/Meetings_3GPP_SYNC/SA3");
    assert_eq!(policy.remote.drafts, "Inbox/Drafts");
    assert_eq!(policy.remote.inbox, "Inbox");
    assert_eq!(policy.remote.agenda_glob, "AgendaWithTdocAllocation_*.htm");
    assert_eq!(policy.remote.excel, "S3-26_meeting_allocation.xlsx");
    assert!(policy.validate().is_ok());

    // Missing/empty accepted tags -> [meeting.id].
    let empty: &[String] = &[];
    let policy_empty =
        SessionPolicy::from_legacy_config("SA3#130", "SA3#130 Prague", Some(empty), "S3-26", None)
            .unwrap();
    assert_eq!(policy_empty.identity.accepted_tags, ["SA3#130"]);

    // Explicit tags are normalized, kept, and deduplicated by legacy key.
    let explicit = vec![
        "sa3#131".to_owned(),
        " SA3 # 132 ".to_owned(),
        "SA3#131".to_owned(),
    ];
    let policy_tags = SessionPolicy::from_legacy_config(
        "SA3#130",
        "SA3#130 Prague",
        Some(&explicit),
        "S3-26",
        None,
    )
    .unwrap();
    assert_eq!(policy_tags.identity.accepted_tags, ["SA3#131", "SA3#132"]);

    // S2 -> SA2 template, uncertified agenda, prefix-derived excel default.
    let sa2 = SessionPolicy::from_legacy_config("SA2#101", "SA2#101 Meeting", None, "S2-26", None)
        .unwrap();
    assert_eq!(sa2.tdoc.family, "S2");
    assert_eq!(sa2.tdoc.serial_digits, 5);
    assert!(!sa2.agenda.certified);
    assert_eq!(sa2.remote.base_path, "/Meetings_3GPP_SYNC/SA2");
    assert_eq!(sa2.remote.excel, "S2-26_meeting_allocation.xlsx");

    // S1 -> SA1 template.
    let sa1 =
        SessionPolicy::from_legacy_config("SA1#55", "SA1#55 Meeting", None, "S1-26", None).unwrap();
    assert_eq!(sa1.tdoc.family, "S1");
    assert_eq!(sa1.tdoc.serial_digits, 4);
    assert!(!sa1.agenda.certified);

    // Unknown family -> documented fallback: 2+4 digits, generic dialect.
    let unknown =
        SessionPolicy::from_legacy_config("C4#3", "C4#3 Meeting", None, "C4-26", None).unwrap();
    assert_eq!(unknown.tdoc.family, "C4");
    assert_eq!(unknown.tdoc.year_digits, 2);
    assert_eq!(unknown.tdoc.serial_digits, 4);
    assert_eq!(unknown.tdoc.total_digits(), 6);
    assert!(!unknown.agenda.certified);
    assert_eq!(unknown.remote.base_path, "/Meetings_3GPP_SYNC/C4");
    assert_eq!(unknown.remote.excel, "C4-26_meeting_allocation.xlsx");
    assert_eq!(
        unknown.tdoc.canonicalize("c4_260001"),
        Some("C4-260001".to_owned())
    );
    assert_eq!(unknown.tdoc.canonicalize("C4-2600001"), None);

    // Case-insensitive legacy prefix normalized to canonical uppercase.
    let lower = SessionPolicy::from_legacy_config("SA3#130", "SA3#130 Prague", None, "s3-26", None)
        .unwrap();
    assert_eq!(lower.tdoc.family, "S3");
    assert_eq!(lower.tdoc.series_prefix, "S3-26");

    // Errors are typed, never panics.
    assert!(matches!(
        SessionPolicy::from_legacy_config("SA3#130", "title", None, "banana", None),
        Err(PolicyError::InvalidSeriesPrefix(_))
    ));
    assert!(matches!(
        SessionPolicy::from_legacy_config("SA3#130", "title", None, "S3 26", None),
        Err(PolicyError::InvalidSeriesPrefix(_))
    ));
    assert!(matches!(
        SessionPolicy::from_legacy_config("", "title", None, "S3-26", None),
        Err(PolicyError::InvalidMeetingId(_))
    ));
    assert!(matches!(
        SessionPolicy::from_legacy_config("SA3#130", "", None, "S3-26", None),
        Err(PolicyError::InvalidDisplayTitle(_))
    ));
    let bad_tags = vec!["  ".to_owned()];
    assert!(matches!(
        SessionPolicy::from_legacy_config("SA3#130", "title", Some(&bad_tags), "S3-26", None),
        Err(PolicyError::InvalidTag { .. })
    ));
}

#[test]
fn explicit_template_and_part_overrides_for_sa2_and_sa1() {
    let override_template = PolicyOverride::with_template(PolicyTemplate::Sa2);
    let policy = SessionPolicy::from_legacy_config(
        "SA2#101",
        "SA2#101 Meeting",
        None,
        "S2-26",
        Some(&override_template),
    )
    .unwrap();
    assert_eq!(policy.tdoc.family, "S2");
    assert_eq!(policy.tdoc.serial_digits, 5);
    assert!(!policy.agenda.certified);

    // Template family must match the v1 prefix family.
    let mismatch = SessionPolicy::from_legacy_config(
        "SA3#130",
        "SA3#130 Prague",
        None,
        "S3-26",
        Some(&override_template),
    );
    assert!(matches!(
        mismatch,
        Err(PolicyError::TemplateFamilyMismatch {
            template: PolicyTemplate::Sa2,
            ..
        })
    ));

    // Explicit TDoc/agenda/remote overrides leave v1 inputs untouched.
    let custom_tdoc = TdocLexicalPolicy::new("S2", "S2-26", 2, 6).unwrap();
    let custom_agenda = AgendaDialect::generic();
    let custom_remote = RemoteLayout {
        base_path: "/Mirror/SA2".to_owned(),
        drafts: "Drafts/Local".to_owned(),
        inbox: "Inbox".to_owned(),
        agenda_glob: "Agenda_*.htm".to_owned(),
        excel: "custom.xlsx".to_owned(),
    };
    let custom_override = PolicyOverride {
        template: Some(PolicyTemplate::Sa2),
        tdoc: Some(custom_tdoc.clone()),
        agenda: Some(custom_agenda.clone()),
        remote: Some(custom_remote.clone()),
    };
    let custom = SessionPolicy::from_legacy_config(
        "SA2#101",
        "SA2#101 Meeting",
        None,
        "S2-26",
        Some(&custom_override),
    )
    .unwrap();
    assert_eq!(custom.tdoc, custom_tdoc);
    assert_eq!(custom.agenda, custom_agenda);
    assert_eq!(custom.remote, custom_remote);

    // Override tdoc family must agree with the v1 prefix family.
    let bad_tdoc = TdocLexicalPolicy::new("S3", "S3-26", 2, 4).unwrap();
    let bad_override = PolicyOverride {
        tdoc: Some(bad_tdoc),
        ..PolicyOverride::default()
    };
    assert!(matches!(
        SessionPolicy::from_legacy_config(
            "SA2#101",
            "SA2#101 Meeting",
            None,
            "S2-26",
            Some(&bad_override)
        ),
        Err(PolicyError::PrefixFamilyMismatch { .. })
    ));
}

#[test]
fn sa3_agenda_dialect_matches_legacy_constants() {
    let dialect = AgendaDialect::sa3_default();
    assert!(dialect.certified);
    assert_eq!(dialect.fixed_columns.len(), 13);
    assert_eq!(
        dialect.fixed_columns,
        [
            "agenda",
            "topic",
            "tdoc",
            "title",
            "source",
            "type",
            "for_action",
            "avail",
            "treated",
            "decision",
            "wdrn",
            "replaced_by",
            "replaces",
        ]
    );
    assert_eq!(dialect.column_aliases.len(), 13);
    assert!(dialect.column_aliases["tdoc"].contains(&"temporary_doc_number".to_owned()));
    assert!(dialect.column_aliases["agenda"].contains(&"ai".to_owned()));
    assert!(dialect.column_aliases["for_action"].contains(&"for".to_owned()));
    assert!(dialect.column_aliases["replaces"].contains(&"is_revision_of".to_owned()));

    assert_eq!(dialect.decisions.canonical.len(), 4);
    assert_eq!(dialect.decisions.aliases["not-treated"], "not treated");
    assert_eq!(
        dialect.decisions.aliases["email-approval"],
        "email approval"
    );
    assert_eq!(dialect.types.canonical.len(), 15);
    assert_eq!(dialect.types.aliases["cr"], "CR");
    assert_eq!(dialect.types.aliases["draft cr"], "draftCR");
    assert_eq!(dialect.types.aliases["sid new"], "SID new");
    assert_eq!(dialect.for_actions.canonical.len(), 6);
    assert_eq!(dialect.for_actions.aliases["approval"], "Approval");
    assert_eq!(dialect.lineage.replaced_by, "replaced_by");
    assert_eq!(dialect.lineage.replaces, "replaces");
    assert_eq!(dialect.lineage.withdrawn, "wdrn");
    assert_eq!(dialect.lineage.decision, "decision");
    assert_eq!(dialect.ls_similarity_threshold, 0.45);
    assert_eq!(dialect.ls_similarity_margin, 0.1);
    assert_eq!(dialect.excel.sheet_title_marker, "tdoc");
    assert_eq!(dialect.excel.header_search_rows, 40);
    assert_eq!(dialect.excel.consecutive_blank_rows, 100);
    assert_eq!(dialect.excel.max_rows, 50_000);
    assert!(dialect.validate().is_ok());

    let decision_cases: &[(&str, Option<&str>)] = &[
        ("Not-Treated", Some("not treated")),
        ("email_approval", Some("email_approval")),
        ("email-approval", Some("email approval")),
        ("Replied-To", Some("replied to")),
        ("Revised ", Some("revised")),
        ("-", None),
        ("", None),
    ];
    for (input, expected) in decision_cases {
        assert_eq!(
            dialect.normalize_decision(input).as_deref(),
            *expected,
            "decision {input:?}"
        );
    }
    let type_cases: &[(&str, Option<&str>)] = &[
        ("cr", Some("CR")),
        ("draft cr", Some("draftCR")),
        ("LS in", Some("LS in")),
        ("ls out", Some("LS out")),
        ("WID revised", Some("WID revised")),
        ("weird Type", Some("weird Type")),
        ("", None),
    ];
    for (input, expected) in type_cases {
        assert_eq!(
            dialect.normalize_type(input).as_deref(),
            *expected,
            "type {input:?}"
        );
    }
    let for_cases: &[(&str, Option<&str>)] = &[
        ("approval", Some("Approval")),
        ("Information", Some("Information")),
        ("Other reason", Some("Other reason")),
        ("-", None),
        ("", None),
    ];
    for (input, expected) in for_cases {
        assert_eq!(
            dialect.normalize_for(input).as_deref(),
            *expected,
            "for {input:?}"
        );
    }

    let header_cases: &[(&str, Option<&str>)] = &[
        ("TDoc #", Some("tdoc")),
        ("Agenda item", Some("agenda")),
        ("Agenda item description", Some("topic")),
        ("TDoc Status", Some("decision")),
        ("Is revision of", Some("replaces")),
        ("Revised to", Some("replaced_by")),
        ("For", Some("for_action")),
        ("Replaced-by", Some("replaced_by")),
        ("unknown header", None),
        ("", None),
    ];
    for (input, expected) in header_cases {
        assert_eq!(
            dialect.resolve_column_key(input).as_deref(),
            *expected,
            "header {input:?}"
        );
    }
    assert_eq!(AgendaDialect::header_key("TDoc #"), "tdoc");
    assert_eq!(
        AgendaDialect::header_key("  Agenda-item  desc "),
        "agenda_item_desc"
    );

    let generic = AgendaDialect::generic();
    assert!(!generic.certified);
    assert_eq!(generic.resolve_column_key("TDoc").as_deref(), Some("tdoc"));
    assert!(generic.resolve_column_key("Agenda item").is_none());
    assert_eq!(
        generic.normalize_decision("Revised"),
        Some("revised".to_owned())
    );
    assert_eq!(generic.normalize_type("CR"), Some("CR".to_owned()));
    assert!(generic.validate().is_ok());
}

#[test]
fn remote_layout_validation_and_serde_roundtrip() {
    let remote = RemoteLayout::defaults_for_family("S3", "S3-26");
    assert_eq!(remote.base_path, "/Meetings_3GPP_SYNC/SA3");
    assert_eq!(remote.drafts, "Inbox/Drafts");
    assert_eq!(remote.inbox, "Inbox");
    assert_eq!(remote.agenda_glob, "AgendaWithTdocAllocation_*.htm");
    assert_eq!(remote.excel, "S3-26_meeting_allocation.xlsx");
    assert!(remote.validate().is_ok());

    for bad_base in ["relative", "", "/a/../b"] {
        let mut invalid = remote.clone();
        invalid.base_path = bad_base.to_owned();
        assert!(
            matches!(
                invalid.validate(),
                Err(PolicyError::InvalidRemoteBasePath(_))
            ),
            "base path {bad_base:?}"
        );
    }
    for bad_path in ["/abs", "../escape", "~/home", ""] {
        let mut invalid = remote.clone();
        invalid.drafts = bad_path.to_owned();
        assert!(
            matches!(
                invalid.validate(),
                Err(PolicyError::InvalidRemotePath {
                    field: "drafts",
                    ..
                })
            ),
            "drafts path {bad_path:?}"
        );
    }

    let json = serde_json::to_string(&remote).unwrap();
    let decoded: RemoteLayout = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, remote);
}

#[test]
fn policy_parts_and_templates_serde_roundtrip() {
    let sa3 = SessionPolicy::sa3();
    let json = serde_json::to_string(&sa3).unwrap();
    let decoded: SessionPolicy = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, sa3);
    assert!(json.contains("\"filename_hint\""));
    assert!(json.contains("\"first_detected\""));

    let sa2_json = serde_json::to_string(&SessionPolicy::sa2()).unwrap();
    assert_eq!(
        serde_json::from_str::<SessionPolicy>(&sa2_json).unwrap(),
        SessionPolicy::sa2()
    );

    let legacy =
        SessionPolicy::from_legacy_config("SA3#130", "SA3#130 Prague", None, "S3-26", None)
            .unwrap();
    assert_eq!(
        serde_json::from_str::<SessionPolicy>(&serde_json::to_string(&legacy).unwrap()).unwrap(),
        legacy
    );

    let agenda = AgendaDialect::sa3_default();
    assert_eq!(
        serde_json::from_str::<AgendaDialect>(&serde_json::to_string(&agenda).unwrap()).unwrap(),
        agenda
    );

    assert_eq!(
        serde_json::from_str::<PolicyTemplate>("\"sa2\"").unwrap(),
        PolicyTemplate::Sa2
    );
    assert_eq!(
        serde_json::from_str::<PolicyTemplate>("\"SA1\"").unwrap(),
        PolicyTemplate::Sa1
    );
    assert_eq!(
        serde_json::from_str::<TextContext>("\"filename_hint\"").unwrap(),
        TextContext::FilenameHint
    );
    assert_eq!(
        serde_json::from_str::<TextContext>("\"manual_link\"").unwrap(),
        TextContext::ManualLink
    );

    let custom_override = PolicyOverride::with_template(PolicyTemplate::Sa2);
    let override_json = serde_json::to_string(&custom_override).unwrap();
    assert_eq!(
        serde_json::from_str::<PolicyOverride>(&override_json).unwrap(),
        custom_override
    );
    assert!(override_json.contains("\"template\":\"sa2\""));
    assert!(!override_json.contains("\"tdoc\""));
}

#[test]
fn case_sensitive_policy_option_rejects_lowercase() {
    let mut policy = TdocLexicalPolicy::new("S3", "S3-26", 2, 4).unwrap();
    policy.case_insensitive = false;
    assert_eq!(
        canonicals(&policy.find_full_matches("S3-260001")),
        ["S3-260001"]
    );
    assert!(policy.find_full_matches("s3-260001").is_empty());
    assert!(matches!(
        policy.parse_full("s3-260001"),
        Err(PolicyError::InvalidTdocFormat { .. })
    ));
}
