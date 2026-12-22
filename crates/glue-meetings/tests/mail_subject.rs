//! Parsing tables and fixture replay for the S6-17 Mirko mail subject parser.
//!
//! All subjects are synthetic/fictional fixture strings or legacy regression
//! cases. No network, filesystem mailbox scan, MIME decoding or database work
//! happens here; RFC 2047 decoding is S6-18 and persistence/mentions are S6-19.

mod support;

use glue_meetings::ingest::mail_subject::{
    normalize_subject, parse_subject, SubjectInference, SubjectInfo,
};
use glue_meetings::policy::{IdentityPolicy, SessionPolicy, TagMatchMode};
use support::{read_fixture_text, split_mbox};

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn assert_meeting_tags(info: &SubjectInfo, expected: &[(&str, &str)]) {
    assert_eq!(
        info.meeting_tags.len(),
        expected.len(),
        "tag count for {:?}",
        info.raw
    );
    let mut previous_end = 0usize;
    for (ordinal, (raw, canonical)) in expected.iter().enumerate() {
        let tag = &info.meeting_tags[ordinal];
        assert_eq!(tag.raw, *raw, "tag raw at {ordinal}");
        assert_eq!(tag.canonical, *canonical, "tag canonical at {ordinal}");
        assert_eq!(tag.ordinal, ordinal, "tag ordinal");
        assert_eq!(tag.first, ordinal == 0, "tag first flag");
        assert!(tag.start < tag.end, "non-empty tag span");
        assert!(
            tag.start >= previous_end,
            "tag spans are ordered/non-overlapping"
        );
        assert_eq!(
            &info.raw[tag.start..tag.end],
            *raw,
            "tag raw slice must use UTF-8 byte offsets"
        );
        previous_end = tag.end;
    }
    let expected_first = expected.first().map(|(_, canonical)| *canonical);
    assert_eq!(info.meeting_id.as_deref(), expected_first);
    assert_eq!(info.first_meeting_tag(), expected_first);
    let canonicals: Vec<&str> = info
        .meeting_tags
        .iter()
        .map(|tag| tag.canonical.as_str())
        .collect();
    assert_eq!(
        canonicals,
        expected
            .iter()
            .map(|(_, canonical)| *canonical)
            .collect::<Vec<_>>()
    );
}

fn assert_lists(info: &SubjectInfo, agenda: &[&str], tdocs: &[&str]) {
    assert_eq!(
        info.agenda_items,
        strings(agenda),
        "agenda items for {:?}",
        info.raw
    );
    assert_eq!(info.agenda_item(), agenda.first().copied());
    assert_eq!(info.tdocs, strings(tdocs), "tdocs for {:?}", info.raw);
}

struct LegacySubjectCase {
    raw: &'static str,
    tags: &'static [(&'static str, &'static str)],
    agenda: &'static [&'static str],
    tdocs: &'static [&'static str],
    working_rev: Option<u32>,
}

#[test]
fn legacy_subject_cases_match_legacy_behavior() {
    let policy = SessionPolicy::sa3();
    let merger_raw = "[SA3#130] merger of S3-263847 and S3-263848 into S3-264454";
    let cases = [
        LegacySubjectCase {
            raw: "[SA3#130][5.3.1.8.1] LS LS on security aspects",
            tags: &[("SA3#130", "SA3#130")],
            agenda: &["5.3.1.8.1"],
            tdocs: &[],
            working_rev: None,
        },
        LegacySubjectCase {
            raw: "Re: [SA3#130][S3-264549-r1] Revised draft",
            tags: &[("SA3#130", "SA3#130")],
            agenda: &[],
            tdocs: &["S3-264549"],
            working_rev: Some(1),
        },
        LegacySubjectCase {
            raw: "[SA3#130] [S3-264463]-r2 New revision",
            tags: &[("SA3#130", "SA3#130")],
            agenda: &[],
            tdocs: &["S3-264463"],
            working_rev: Some(2),
        },
        LegacySubjectCase {
            raw: "[SA3#130][5.3.1.3.2] CR S3-264202 on NTN",
            tags: &[("SA3#130", "SA3#130")],
            agenda: &["5.3.1.3.2"],
            tdocs: &["S3-264202"],
            working_rev: None,
        },
        LegacySubjectCase {
            raw: "[SA3#130][KI#NEW] status update",
            tags: &[("SA3#130", "SA3#130")],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        LegacySubjectCase {
            raw: merger_raw,
            tags: &[("SA3#130", "SA3#130")],
            agenda: &[],
            tdocs: &["S3-263847", "S3-263848", "S3-264454"],
            working_rev: None,
        },
    ];

    for case in &cases {
        let info = parse_subject(case.raw, &policy);
        assert_eq!(info.raw, case.raw);
        assert_eq!(info.normalized_subject, normalize_subject(case.raw));
        assert_meeting_tags(&info, case.tags);
        assert_lists(&info, case.agenda, case.tdocs);
        assert_eq!(info.working_rev, case.working_rev, "{:?}", case.raw);
    }

    let merger = parse_subject(merger_raw, &policy);
    assert_eq!(
        merger.source_hints,
        vec!["S3-263847".to_owned(), "S3-263848".to_owned()]
    );
    assert_eq!(merger.hint_kind.as_deref(), Some("merger_of"));
    assert_eq!(merger.inference.source_hints, merger.source_hints);
    assert_eq!(merger.inference.hint_kind, merger.hint_kind);

    let missing = parse_subject("", &policy);
    assert!(missing.raw.is_empty());
    assert!(missing.normalized_subject.is_empty());
    assert_meeting_tags(&missing, &[]);
    assert_lists(&missing, &[], &[]);
    assert_eq!(missing.working_rev, None);
    assert_eq!(missing.document_version, None);
    assert!(missing.source_hints.is_empty());
    assert_eq!(missing.hint_kind, None);
}

#[test]
fn agenda_brackets_are_numeric_dotted_unique_and_exclude_ki() {
    let policy = SessionPolicy::sa3();
    let info = parse_subject("[SA3#900][6.1][6.1.2][6.1][KI#NEW][6.x][ ][ 5.2 ]", &policy);
    assert_meeting_tags(&info, &[("SA3#900", "SA3#900")]);
    assert_lists(&info, &["6.1", "6.1.2", "5.2"], &[]);
    assert_eq!(info.agenda_item(), Some("6.1"));
    assert_eq!(info.agenda_items.len(), 3, "duplicates are removed");
}

#[test]
fn sa3_tdocs_use_mail_full_form_policy_only() {
    let policy = SessionPolicy::sa3();
    let accepted = parse_subject(
        "[SA3#900] [S3-269001] [5.2] CR S3-269002 & s3_269003 & S3 269004 & S3-240005 [S3-269001]",
        &policy,
    );
    assert_meeting_tags(&accepted, &[("SA3#900", "SA3#900")]);
    assert_lists(
        &accepted,
        &["5.2"],
        &[
            "S3-269001",
            "S3-269002",
            "S3-269003",
            "S3-269004",
            "S3-240005",
        ],
    );

    let rejected = parse_subject(
        "S3-2690012 S3-26901 S2-2600001 S6-269001 SP-260001 269001 260001 XS3-269001",
        &policy,
    );
    assert_lists(&rejected, &[], &[]);
    assert_eq!(rejected.meeting_id, None);
}

#[test]
fn sa2_accepts_two_plus_five_digits_and_rejects_six_digits() {
    let policy = SessionPolicy::sa2();
    let accepted = parse_subject(
        "[SA2#77][S2-2600001] [5.2] S2_2400002 [S2-2600001]",
        &policy,
    );
    assert_meeting_tags(&accepted, &[("SA2#77", "SA2#77")]);
    assert_lists(&accepted, &["5.2"], &["S2-2600001", "S2-2400002"]);

    let rejected = parse_subject(
        "[SA2#77] S2-260001 S3-269001 2600001 S2-26000012 S2--2600001",
        &policy,
    );
    assert_meeting_tags(&rejected, &[("SA2#77", "SA2#77")]);
    assert_lists(&rejected, &[], &[]);
}

#[test]
fn revision_and_document_version_follow_legacy_points() {
    let policy = SessionPolicy::sa3();
    let cases: &[(&str, Option<u32>, Option<u32>)] = &[
        // Inside-bracket attached -rN comes from filename parsing.
        ("[SA3#900][S3-264549-r1] Revised draft", Some(1), None),
        // Revision after a closing bracket is the legacy bracket fallback.
        ("[SA3#900] [S3-264463]-r2 New revision", Some(2), None),
        ("[SA3#900][S3-264463] - r7 x", Some(7), None),
        ("[SA3#900] [S3-264463]r2 tail", Some(2), None),
        ("[SA3#900] foo S3-264464-r3 draft", Some(3), None),
        // -vN is document_version, not working_rev.
        ("[SA3#900] [S3-264463-v2] Draft", None, Some(2)),
        // -vN after the bracket is neither working revision nor attached.
        ("[SA3#900] [S3-264463]-v2 Draft", None, None),
        // The bracket fallback requires 1..=3 digits (no partial match).
        ("[SA3#900] [S3-264463] r1234 draft", None, None),
    ];
    for (raw, working_rev, document_version) in cases {
        let info = parse_subject(raw, &policy);
        assert_eq!(info.working_rev, *working_rev, "working_rev for {raw:?}");
        assert_eq!(
            info.document_version, *document_version,
            "document_version for {raw:?}"
        );
        assert_eq!(info.inference.working_rev, *working_rev);
    }
}

#[test]
fn filename_hint_fragments_are_policy_driven() {
    let policy = SessionPolicy::sa3();

    let draft = parse_subject("foo draft_S3-260001_r2.docx", &policy);
    assert_lists(&draft, &[], &["S3-260001"]);
    assert_eq!(draft.working_rev, Some(2));
    assert_eq!(draft.document_version, None);
    assert!(draft.source_hints.is_empty());
    assert_eq!(draft.hint_kind, None);

    let was = parse_subject("foo S3-260001_was_S3-250001", &policy);
    assert_lists(&was, &[], &["S3-260001", "S3-250001"]);
    assert_eq!(was.working_rev, None);
    assert_eq!(was.source_hints, vec!["S3-250001".to_owned()]);
    assert_eq!(was.hint_kind.as_deref(), Some("was"));

    // Bare six-digit hint expansion happens in filename hints, never as a
    // subject mention/token in Mail context.
    let bare_hint = parse_subject("S3-260001 was 250001", &policy);
    assert_lists(&bare_hint, &[], &["S3-260001"]);
    assert_eq!(bare_hint.source_hints, vec!["S3-250001".to_owned()]);
    assert_eq!(bare_hint.hint_kind.as_deref(), Some("was"));

    // The filename hint parser uses the policy family/width for bare hints.
    let sa2_policy = SessionPolicy::sa2();
    let sa2_hint = parse_subject("foo S2-2600001_was_2500001", &sa2_policy);
    assert_lists(&sa2_hint, &[], &["S2-2600001"]);
    assert_eq!(sa2_hint.source_hints, vec!["S2-2500001".to_owned()]);
}

#[test]
fn meeting_tag_extraction_indexes_all_tags_and_first_tag_compatibility() {
    let policy = SessionPolicy::sa3();

    let multi = parse_subject(
        "[SA3#900][SA3#901][S3-269003] Shared tag conversation",
        &policy,
    );
    assert_meeting_tags(&multi, &[("SA3#900", "SA3#900"), ("SA3#901", "SA3#901")]);
    assert_lists(&multi, &[], &["S3-269003"]);

    let reversed = parse_subject(
        "[SA3#902][SA3#900] First tag foreign synthetic message",
        &policy,
    );
    assert_meeting_tags(&reversed, &[("SA3#902", "SA3#902"), ("SA3#900", "SA3#900")]);

    let case_and_space = parse_subject("[sa3#901] x [SA3#900]", &policy);
    assert_meeting_tags(
        &case_and_space,
        &[("sa3#901", "SA3#901"), ("SA3#900", "SA3#900")],
    );

    let malformed = parse_subject(
        "fooSA3#900 SA3#900abc S#1 SA3# ABCDE#1 S3#1 (SA3 # 900)",
        &policy,
    );
    assert_meeting_tags(&malformed, &[]);

    let accepted_tags = vec!["SA3#900".to_owned()];
    let session = SessionPolicy::from_legacy_config(
        "SA3#900",
        "SA3#900 Synthetic Meeting",
        Some(&accepted_tags),
        "S3-26",
        None,
    )
    .expect("valid synthetic session policy");
    assert_eq!(session.identity.tag_match_mode, TagMatchMode::FirstDetected);

    let accepted = parse_subject("[SA3#900][SA3#901] first accepted", &policy);
    assert!(accepted.matches_policy(&session.identity));
    assert!(accepted.accepted_by(&session));

    let later_only = parse_subject("[SA3#901][SA3#900] later accepted", &policy);
    assert!(!later_only.matches_policy(&session.identity));
    assert!(!later_only.accepted_by(&session));
    let mut any_mode = session.identity.clone();
    any_mode.tag_match_mode = TagMatchMode::AnyDetected;
    assert!(accepted.matches_policy(&any_mode));
    assert!(later_only.matches_policy(&any_mode));

    let foreign = parse_subject("[SA3#902] foreign", &policy);
    assert!(!foreign.matches_policy(&session.identity));
    assert!(!foreign.matches_policy(&any_mode));

    let untagged = parse_subject("Untagged synthetic message", &policy);
    assert_meeting_tags(&untagged, &[]);
    assert!(!untagged.matches_policy(&session.identity));
    assert!(!untagged.matches_policy(&any_mode));

    let multi_accepted = {
        let tags = vec!["SA3#900".to_owned(), "SA3#901".to_owned()];
        IdentityPolicy::new("SA3#900", "SA3#900 Synthetic Meeting", Some(&tags))
            .expect("valid identity")
    };
    let first_foreign_later_accepted = parse_subject("[SA3#902][SA3#901] 902 then 901", &policy);
    assert!(!first_foreign_later_accepted.matches_policy(&multi_accepted));
    let mut multi_any = multi_accepted.clone();
    multi_any.tag_match_mode = TagMatchMode::AnyDetected;
    assert!(first_foreign_later_accepted.matches_policy(&multi_any));
    let first_accepted_later_foreign = parse_subject("[SA3#901][SA3#902] 901 then 902", &policy);
    assert!(first_accepted_later_foreign.matches_policy(&multi_accepted));
}

#[test]
fn normalize_subject_matches_legacy_thread_key_rules() {
    assert_eq!(
        normalize_subject("Re: Fwd: [SA3#130]  Hello   World"),
        "[sa3#130] hello world"
    );
    assert_eq!(
        normalize_subject("AW: Re: [SA3#130] Hello"),
        "[sa3#130] hello"
    );
    assert_eq!(
        normalize_subject("Re[2]: [SA3#130] agenda"),
        "[sa3#130] agenda"
    );
    assert_eq!(
        normalize_subject("Antwort: SV: [SA3#130]\t Café\u{a0}— Straße"),
        "[sa3#130] café — strasse"
    );
    assert_eq!(normalize_subject(""), "");
    assert_eq!(normalize_subject("   \u{a0}\t\n"), "");
    assert_eq!(normalize_subject("Re:"), "");

    let policy = SessionPolicy::sa3();
    let info = parse_subject("RE:  [SA3#900]   Thread\tSubject", &policy);
    assert_eq!(info.normalized_subject, "[sa3#900] thread subject");
    assert_eq!(info.normalized_subject, normalize_subject(&info.raw));
}

#[test]
fn malformed_unicode_and_empty_inputs_never_panic() {
    let policy = SessionPolicy::sa3();
    let inputs = [
        "",
        "   ",
        "\u{a0}\t\n",
        "[",
        "]",
        "][",
        "[]",
        "[KI#NEW]",
        "[[[",
        "Ré: [SA3#900]",
        "😀 [SA3#900] S3-269001",
        "Ünïcode — [sa3#901] then s3_269002",
        "S3-2699999999999999999999",
        "Re:",
        "[SA3#900][5.2",
    ];
    for input in inputs {
        let info = parse_subject(input, &policy);
        assert_eq!(info.raw, input);
        assert_eq!(info.normalized_subject, normalize_subject(input));
        assert_eq!(
            info.meeting_id,
            info.meeting_tags.first().map(|tag| tag.canonical.clone())
        );
        for tag in &info.meeting_tags {
            assert_eq!(&info.raw[tag.start..tag.end], tag.raw);
            assert_eq!(tag.first, tag.ordinal == 0);
        }
        assert_eq!(
            info.inference,
            SubjectInference {
                meeting_id: info.meeting_id.clone(),
                agenda_items: info.agenda_items.clone(),
                tdocs: info.tdocs.clone(),
                working_rev: info.working_rev,
                source_hints: info.source_hints.clone(),
                hint_kind: info.hint_kind.clone(),
            }
        );
        // Serde round-trip is deterministic and lossless.
        let encoded = serde_json::to_string(&info).expect("serialize SubjectInfo");
        let decoded: SubjectInfo = serde_json::from_str(&encoded).expect("deserialize SubjectInfo");
        assert_eq!(decoded, info);
    }

    let unicode = parse_subject("Ünïcode — [sa3#901] then s3_269002", &policy);
    assert_meeting_tags(&unicode, &[("sa3#901", "SA3#901")]);
    assert_lists(&unicode, &[], &["S3-269002"]);
    let json = serde_json::to_value(&unicode).expect("serialize to JSON value");
    assert_eq!(json["raw"], "Ünïcode — [sa3#901] then s3_269002");
    assert_eq!(json["meeting_tags"][0]["canonical"], "SA3#901");
    assert_eq!(json["inference"]["meeting_id"], "SA3#901");
}

struct ExpectedSubject {
    subject: &'static str,
    meeting_id: Option<&'static str>,
    tags: &'static [&'static str],
    agenda: &'static [&'static str],
    tdocs: &'static [&'static str],
    working_rev: Option<u32>,
}

#[test]
fn corpus_mbox_subject_headers_replay() {
    // Expected values are documented here for the 13 committed synthetic
    // messages in fixtures/mirko/mail/corpus.mbox (same order as the file).
    // Index 8 is RFC 2047 encoded in the raw header; decoding is S6-18, so raw
    // subject parsing intentionally finds no tag until decoded input is given.
    let expected: &[ExpectedSubject] = &[
        ExpectedSubject {
            subject: "[SA3#900][S3-269001] Draft CR on fictional API",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &["S3-269001"],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900][SA3#901][S3-269003] Shared tag conversation",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900", "SA3#901"],
            agenda: &[],
            tdocs: &["S3-269003"],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#902][S3-269005] Foreign meeting synthetic message",
            meeting_id: Some("SA3#902"),
            tags: &["SA3#902"],
            agenda: &[],
            tdocs: &["S3-269005"],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#902][SA3#900] First tag foreign synthetic message",
            meeting_id: Some("SA3#902"),
            tags: &["SA3#902", "SA3#900"],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "Untagged synthetic message",
            meeting_id: None,
            tags: &[],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900] [5.2] [S3-269006] r2 Re: bracket revision example",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &["5.2"],
            tdocs: &["S3-269006"],
            working_rev: Some(2),
        },
        ExpectedSubject {
            subject: "[SA3#900] Body mentions only",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900] [5.3.1] Agenda item only",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &["5.3.1"],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "=?UTF-8?B?W1NBMyM5MDBdW1MzLTI2OTAwOV0gQ2Fmw6kgc2VjdXJpdHk=?=",
            meeting_id: None,
            tags: &[],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "Re: [SA3#900] Reply with references",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900][S3-269001] Draft CR on fictional API",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &["S3-269001"],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900] HTML-only update",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &[],
            working_rev: None,
        },
        ExpectedSubject {
            subject: "[SA3#900] Broken encoded =?UTF-8?Q?caf=C3=A9? and S3-269012",
            meeting_id: Some("SA3#900"),
            tags: &["SA3#900"],
            agenda: &[],
            tdocs: &["S3-269012"],
            working_rev: None,
        },
    ];

    let messages = split_mbox(&read_fixture_text("mail/corpus.mbox"));
    assert_eq!(messages.len(), expected.len());
    assert_eq!(messages.len(), 13);

    let accepted_tags = vec!["SA3#900".to_owned()];
    let session = SessionPolicy::from_legacy_config(
        "SA3#900",
        "SA3#900 Synthetic Meeting",
        Some(&accepted_tags),
        "S3-26",
        None,
    )
    .expect("valid synthetic session policy");
    let mut any_identity = session.identity.clone();
    any_identity.tag_match_mode = TagMatchMode::AnyDetected;

    let mut parsed: Vec<SubjectInfo> = Vec::new();
    for (index, (message, expected)) in messages.iter().zip(expected.iter()).enumerate() {
        let subject = message
            .header("Subject")
            .unwrap_or_else(|| panic!("corpus message {index} missing Subject header"));
        assert_eq!(subject, expected.subject, "corpus subject {index}");
        let info = parse_subject(subject, &session);
        assert_eq!(
            info.meeting_id.as_deref(),
            expected.meeting_id,
            "corpus meeting_id {index}"
        );
        let tag_pairs: Vec<(&str, &str)> = info
            .meeting_tags
            .iter()
            .map(|tag| (tag.raw.as_str(), tag.canonical.as_str()))
            .collect();
        assert_eq!(
            tag_pairs,
            expected
                .tags
                .iter()
                .map(|tag| (*tag, *tag))
                .collect::<Vec<_>>(),
            "corpus tags {index}"
        );
        assert_lists(&info, expected.agenda, expected.tdocs);
        assert_eq!(info.working_rev, expected.working_rev, "corpus rev {index}");
        assert_eq!(
            info.normalized_subject,
            normalize_subject(subject),
            "corpus thread key {index}"
        );
        parsed.push(info);
    }

    // First-tag compatibility filtering over the fixture corpus.
    assert!(parsed[0].accepted_by(&session));
    assert!(parsed[1].accepted_by(&session));
    assert_eq!(
        parsed[1].detected_tag_canonicals(),
        strings(&["SA3#900", "SA3#901"])
    );
    assert!(!parsed[2].accepted_by(&session), "foreign meeting");
    assert_eq!(parsed[2].detected_tag_canonicals(), strings(&["SA3#902"]));
    assert!(
        !parsed[3].accepted_by(&session),
        "first tag SA3#902 is foreign; later SA3#900 must not match FirstDetected"
    );
    assert_eq!(
        parsed[3].detected_tag_canonicals(),
        strings(&["SA3#902", "SA3#900"])
    );
    assert!(
        parsed[3].matches_policy(&any_identity),
        "all detected tags remain available for the future AnyDetected mode"
    );
    assert!(!parsed[4].accepted_by(&session), "untagged message");
    assert!(parsed[5].accepted_by(&session));
    assert_eq!(parsed[5].working_rev, Some(2));
    assert!(parsed[9].accepted_by(&session));
    assert_eq!(
        parsed[9].normalized_subject,
        "[sa3#900] reply with references"
    );

    // Explicit decoded text for the RFC 2047 synthetic subject (S6-18 owns
    // header decoding): `[SA3#900][S3-269009] Café security`.
    let decoded = parse_subject("[SA3#900][S3-269009] Café security", &session);
    assert_meeting_tags(&decoded, &[("SA3#900", "SA3#900")]);
    assert_lists(&decoded, &[], &["S3-269009"]);
    assert!(decoded.accepted_by(&session));
}
