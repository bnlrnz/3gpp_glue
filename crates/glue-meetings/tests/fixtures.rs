//! Fixture corpus validation and replay against existing S6-01/S6-03 support (S6-05).
//!
//! All fixtures are synthetic/fictional; see `fixtures/mirko/README.md`.
//! Parser-specific replays for S6-02/S6-11..S6-19 are wired by those tasks;
//! this test file validates the corpus shape, replays the existing four-part
//! policy model, and exercises the synthetic v7 DB and workbook builders.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use glue_3gpp::Workbook;
use glue_meetings::migrations::{
    current_schema_version, schema_indexes, schema_tables, schema_views, LATEST_SCHEMA_VERSION,
    REQUIRED_INDEXES, REQUIRED_TABLES, REQUIRED_VIEWS,
};
use glue_meetings::policy::{
    find_meeting_tags, IdentityPolicy, MeetingTagMatch, PolicyOverride, SessionPolicy,
    TagMatchMode, TdocMatch, TextContext,
};
use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;

use support::{
    allocation_workbook_bytes, fixture_path, fixtures_root, policy_for_template,
    read_fixture_bytes, read_fixture_json, read_fixture_text, sha256_hex, split_mbox, walk_files,
    SyntheticMeetingDb,
};

#[derive(Debug, Deserialize)]
struct PolicyFixture {
    schema_version: u32,
    policy_cases: Vec<PolicyCase>,
    tag_cases: Vec<TagCase>,
    identity_cases: Vec<IdentityCase>,
}

#[derive(Debug, Deserialize)]
struct PolicyCase {
    name: String,
    template: String,
    mode: String,
    #[serde(default)]
    context: Option<String>,
    text: String,
    expected: Vec<TdocMatch>,
}

#[derive(Debug, Deserialize)]
struct TagCase {
    name: String,
    text: String,
    expected: Vec<MeetingTagMatch>,
}

#[derive(Debug, Deserialize)]
struct IdentityCase {
    name: String,
    accepted_tags: Vec<String>,
    detected_tags: Vec<String>,
    expected_first: bool,
    expected_any: bool,
}

#[test]
fn policy_cases_replay_against_sa3_and_sa2_policies() {
    let fixture: PolicyFixture =
        serde_json::from_str(&read_fixture_text("policy_cases.json")).expect("parse policy cases");
    assert_eq!(fixture.schema_version, 1);
    assert!(
        fixture.policy_cases.len() >= 20,
        "expected a broad policy replay table"
    );

    let mut templates = BTreeSet::new();
    let mut contexts = BTreeSet::new();
    for case in &fixture.policy_cases {
        let policy = policy_for_template(&case.template);
        templates.insert(case.template.clone());
        let matches = match case.mode.as_str() {
            "find_full_matches" => policy.tdoc.find_full_matches(&case.text),
            "context" => {
                let context_name = case
                    .context
                    .as_deref()
                    .unwrap_or_else(|| panic!("case {} missing context", case.name));
                let context: TextContext =
                    serde_json::from_value(Value::String(context_name.to_owned()))
                        .unwrap_or_else(|_| panic!("case {} unknown context", case.name));
                contexts.insert(context);
                policy.tdoc.matches_for_context(&case.text, context)
            }
            other => panic!("case {} has unknown mode {other:?}", case.name),
        };
        assert_eq!(matches, case.expected, "policy case {}", case.name);
        for item in &matches {
            assert!(
                item.start < item.end,
                "case {} span is non-empty",
                case.name
            );
            assert!(
                item.end <= case.text.len(),
                "case {} span in bounds",
                case.name
            );
            assert_eq!(
                &case.text[item.start..item.end],
                item.raw,
                "case {} raw slice must be UTF-8 byte offsets",
                case.name
            );
            assert_eq!(
                item.canonical,
                format!(
                    "{}-{}",
                    policy.tdoc.family,
                    item.canonical.split_once('-').unwrap().1
                ),
                "case {} canonical family",
                case.name
            );
        }
    }
    assert_eq!(
        templates,
        BTreeSet::from(["sa2".to_owned(), "sa3".to_owned()]),
        "both SA3 and SA2 lexical templates must be replayed"
    );
    assert_eq!(
        contexts,
        TextContext::ALL.into_iter().collect::<BTreeSet<_>>(),
        "every text context must be exercised"
    );

    for case in &fixture.tag_cases {
        let matches = find_meeting_tags(&case.text);
        assert_eq!(matches, case.expected, "tag case {}", case.name);
        for item in &matches {
            assert_eq!(&case.text[item.start..item.end], item.raw);
        }
    }

    for case in &fixture.identity_cases {
        let identity = IdentityPolicy::new(
            "SA3#900",
            "SA3#900 Synthetic Fictional Meeting",
            Some(&case.accepted_tags),
        )
        .expect("valid identity tags");
        assert_eq!(
            identity.tag_match_mode,
            TagMatchMode::FirstDetected,
            "case {} default mode",
            case.name
        );
        assert_eq!(
            identity.accepts_detected(&case.detected_tags),
            case.expected_first,
            "case {} first-detected mode",
            case.name
        );
        let mut any_mode = identity.clone();
        any_mode.tag_match_mode = TagMatchMode::AnyDetected;
        assert_eq!(
            any_mode.accepts_detected(&case.detected_tags),
            case.expected_any,
            "case {} any-detected mode",
            case.name
        );
    }
}

#[test]
fn config_fixtures_are_well_formed_and_legacy_synthesis_replays() {
    let expected_files = [
        "minimal.json",
        "full.json",
        "legacy_lineage.json",
        "unknown_keys.json",
        "meeting_tags_override.json",
    ];
    for file in expected_files {
        let path = fixture_path(&format!("configs/{file}"));
        assert!(path.is_file(), "missing config fixture {file}");
        let value = read_fixture_json(&format!("configs/{file}"));
        assert_eq!(value["schema_version"], 1, "{file} schema_version");
        let meeting = value["meeting"].as_object().expect("meeting object");
        let meeting_id = meeting["id"].as_str().expect("meeting.id");
        assert!(
            meeting_id.starts_with("SA3#"),
            "{file} uses synthetic SA3 meeting id"
        );
        assert!(meeting["title"]
            .as_str()
            .is_some_and(|title| !title.is_empty()));
        assert!(meeting["timezone"].as_str().is_some());
        assert!(meeting["days"]
            .as_array()
            .is_some_and(|days| !days.is_empty()));
        let prefix = meeting["tdoc_series_prefix"]
            .as_str()
            .expect("meeting.tdoc_series_prefix");
        assert!(
            prefix == "S3-26" || prefix == "S2-26",
            "{file} prefix matches synthetic template"
        );
        let source = value["source"].as_object().expect("source object");
        let host = source["host"].as_str().expect("source.host");
        assert!(
            host.ends_with(".example.invalid") || host.ends_with(".test.invalid"),
            "{file} uses reserved fake host, got {host:?}"
        );
        let base_path = source["base_path"].as_str().expect("source.base_path");
        assert!(
            base_path.starts_with('/'),
            "{file} remote base_path absolute"
        );
        assert!(
            !base_path.contains(".."),
            "{file} base_path contains no traversal"
        );
        // No literal credentials in synthetic config fixtures.
        assert!(
            source.get("password").is_none(),
            "{file} must not store a literal password"
        );
        assert!(
            source
                .get("password_env")
                .is_none_or(|value| value.as_str().is_some_and(|name| !name.is_empty())),
            "{file} password_env must be an env name"
        );
        if let Some(paths) = value.get("paths").and_then(Value::as_object) {
            for (key, path) in paths {
                if key == "future_path_note" {
                    continue;
                }
                let path = path.as_str().expect("relative path string");
                assert!(
                    !path.starts_with('/') && !path.starts_with('~') && !path.contains(".."),
                    "{file} paths.{key} must stay inside the meeting folder"
                );
            }
        }
    }

    let minimal = read_fixture_json("configs/minimal.json");
    assert_eq!(minimal["meeting"]["id"], "SA3#900");
    assert!(minimal.get("mail").is_none());
    let full = read_fixture_json("configs/full.json");
    assert_eq!(full["meeting"]["id"], "SA3#901");
    assert_eq!(
        full["source"]["password_env"],
        "GLUE_MIRKO_SYNTHETIC_FTP_PASSWORD"
    );
    assert_eq!(full["mail"]["kind"], "mbox");
    assert!(full["mail"]["path"]
        .as_str()
        .is_some_and(|path| path.starts_with("/srv/glue-fixtures/")));
    assert_eq!(full["paths"]["drafts"], "Inbox/Drafts");
    assert_eq!(full["sync"]["lazy_drafts"], false);
    assert_eq!(full["tracked_seed"].as_array().map(Vec::len), Some(2));

    let legacy_lineage = read_fixture_json("configs/legacy_lineage.json");
    let views = legacy_lineage["ui"]["lineage_views"]
        .as_array()
        .expect("lineage_views array");
    assert_eq!(views.len(), 2);
    for view in views {
        let filters = view["filters"].as_object().expect("filters object");
        for key in ["agenda", "type", "state", "source"] {
            if let Some(value) = filters.get(key) {
                assert!(
                    value.is_string(),
                    "legacy single-string filter {key} must be exercised"
                );
            }
        }
    }
    assert_eq!(legacy_lineage["ui"]["active_lineage_view"], "agenda-51");

    let unknown = read_fixture_json("configs/unknown_keys.json");
    assert!(unknown["future_top_level"]["nested"].is_array());
    assert_eq!(unknown["meeting"]["future_meeting_hint"]["preserve"], true);
    assert_eq!(unknown["source"]["future_source_option"], "keep-verbatim");

    // Replay legacy configs through the existing S6-01 synthesis API. S6-02's
    // config parser (currently a placeholder in this base commit) will replay
    // the full deserialize/unknown-key-preservation behavior later.
    for file in [
        "minimal.json",
        "full.json",
        "legacy_lineage.json",
        "unknown_keys.json",
    ] {
        let value = read_fixture_json(&format!("configs/{file}"));
        let meeting = &value["meeting"];
        let policy = SessionPolicy::from_legacy_config(
            meeting["id"].as_str().expect("meeting.id"),
            meeting["title"].as_str().expect("meeting.title"),
            meeting
                .get("meeting_tags")
                .and_then(Value::as_array)
                .map(|tags| {
                    tags.iter()
                        .map(|tag| tag.as_str().expect("tag string").to_owned())
                        .collect::<Vec<_>>()
                })
                .as_deref(),
            meeting["tdoc_series_prefix"]
                .as_str()
                .expect("meeting.tdoc_series_prefix"),
            None,
        )
        .unwrap_or_else(|error| panic!("legacy synthesis failed for {file}: {error}"));
        assert_eq!(
            policy.identity.accepted_tags,
            vec![meeting["id"].as_str().expect("meeting.id").to_owned()],
            "{file} missing meeting_tags defaults to [meeting.id]"
        );
        assert_eq!(policy.tdoc.family, "S3");
        assert_eq!(policy.tdoc.serial_digits, 4);
        assert!(policy.agenda.certified);
        assert!(policy.validate().is_ok());
    }

    // New tags + PolicyOverride sample.
    let tagged = read_fixture_json("configs/meeting_tags_override.json");
    let meeting = &tagged["meeting"];
    let tags: Vec<String> = tagged["meeting_tags"]
        .as_array()
        .expect("root meeting_tags array")
        .iter()
        .map(|tag| tag.as_str().expect("tag string").to_owned())
        .collect();
    let policy_override: PolicyOverride = serde_json::from_value(tagged["policy"].clone())
        .expect("policy deserializes into PolicyOverride");
    let policy = SessionPolicy::from_legacy_config(
        meeting["id"].as_str().expect("meeting.id"),
        meeting["title"].as_str().expect("meeting.title"),
        Some(&tags),
        meeting["tdoc_series_prefix"]
            .as_str()
            .expect("meeting.tdoc_series_prefix"),
        Some(&policy_override),
    )
    .expect("override synthesis");
    assert_eq!(policy.identity.accepted_tags, ["SA3#901", "SA3#902"]);
    assert_eq!(policy.remote.base_path, "/SyntheticMirror/SA3");
    assert_eq!(policy.remote.excel, "custom-allocation.xlsx");
    assert!(policy.agenda.certified);
    let loaded = glue_meetings::config::MeetingConfig::from_json_value(&tagged)
        .expect("S6-02 config parser accepts the tags/override fixture");
    assert_eq!(loaded.config.meeting_tags, ["SA3#901", "SA3#902"]);
    assert_eq!(
        loaded.policy().expect("policy synthesis").remote.excel,
        "custom-allocation.xlsx"
    );
    assert!(policy.identity.matches_text("[SA3#901] synthetic"));
    assert!(policy.identity.matches_text("[SA3#902][SA3#901] synthetic"));
    assert!(!policy
        .identity
        .matches_text("[SA3#999][SA3#901] first-tag compatibility"));
}

#[test]
fn agenda_html_fixture_has_expected_synthetic_structure() {
    let text = read_fixture_text("agenda/agenda_synthetic.htm");
    assert!(!text.contains('\r'), "agenda HTML must use LF line endings");
    assert!(text.starts_with("<!DOCTYPE html>"));
    assert!(text.contains("<table border=\"1\">"));
    assert_eq!(
        text.matches("<tr>").count(),
        24,
        "one header row plus 23 synthetic body rows"
    );
    assert_eq!(text.matches("<th>").count(), 13);
    for header in [
        "Agenda item",
        "Agenda item description",
        "TDoc #",
        "Document title",
        "Source/company",
        "Document type",
        "TDoc Status",
        "Revised to",
        "Is revision of",
    ] {
        assert!(text.contains(header), "missing alias header {header}");
    }
    for marker in [
        "&#x2011;", // U+2011 numeric entity in TDoc cells
        "&nbsp;",   // NBSP cells/tail text
        "&amp;",    // escaped ampersand title
        "class=\"tooltiptext\"",
        "</TH>", // legacy mis-closed cell
        "docs/S3-269001.zip",
        "2026-10-16 14h37",
        "S3&#x2011;269000",
        "S3-269001",
        "S3-269002",
        "S3-269004",
        "S3-269007",
        "S3-269999",
        "S3-269010",
        "S3-269011",
        "S3-269012",
        "S3-269013",
        "S3-269014",
        "S3-269017",
        "S3-269018",
        "S3-269019",
        "S3&#x2011;269020",
        "S3-269021",
        "LS in",
        "LS out",
        "Merged",
        "Withdrawn",
    ] {
        assert!(
            text.contains(marker),
            "agenda fixture missing marker {marker:?}"
        );
    }
    assert!(
        text.contains("All meetings, TDocs, companies and notes on this page are fictional"),
        "agenda fixture must mark itself synthetic"
    );
}

#[test]
fn allocation_rows_fixture_matches_deterministic_workbook() {
    let rows = read_fixture_json("agenda/allocation_rows.json");
    assert_eq!(rows["schema_version"], 1);
    assert_eq!(
        rows["selected_sheet_preference"]["expected_selected_sheet"],
        "TDoc Allocation"
    );
    let sheets = rows["sheets"].as_array().expect("sheets array");
    assert_eq!(sheets.len(), 3);
    assert_eq!(sheets[0]["name"], "Notes");
    assert_eq!(sheets[1]["name"], "TDoc Allocation");
    assert_eq!(sheets[2]["name"], "Notes Tail");

    let expected = allocation_workbook_bytes();
    let committed_path = fixture_path("agenda/allocation_synthetic.xlsx");
    assert!(
        committed_path.is_file(),
        "missing committed allocation workbook"
    );
    let committed = read_fixture_bytes("agenda/allocation_synthetic.xlsx");
    assert_eq!(
        expected, committed,
        "allocation_synthetic.xlsx must match deterministic builder bytes"
    );
    assert_eq!(
        allocation_workbook_bytes(),
        expected,
        "xlsx builder must be deterministic across calls"
    );

    let mut workbook =
        Workbook::from_bytes(&committed, "allocation_synthetic.xlsx").expect("open fixture xlsx");
    let names: Vec<String> = workbook.sheet_names().to_vec();
    assert_eq!(names, ["Notes", "TDoc Allocation", "Notes Tail"]);
    let allocation = workbook.sheet("TDoc Allocation").expect("allocation sheet");
    assert!(allocation.len() >= 13);
    let all_text: Vec<String> = allocation
        .rows()
        .flat_map(|row| row.cells().iter().map(|(_, cell)| cell.display_string()))
        .collect();
    for needle in [
        "AI",
        "Temp Doc",
        "Superseded By",
        "S3-269001",
        "S3-269002",
        "S3-269003",
        "S3-269004",
        "S3-269005",
        "Withdrawn",
    ] {
        assert!(
            all_text.iter().any(|value| value == needle),
            "allocation workbook missing cell {needle:?}"
        );
    }

    let expected_summary = &rows["expected"];
    assert_eq!(
        expected_summary["data_tdoc_order"].as_array().map(Vec::len),
        Some(5)
    );
    assert_eq!(
        expected_summary["blank_row_numbers"]
            .as_array()
            .map(Vec::len),
        Some(6)
    );
    assert_eq!(
        expected_summary["withdrawn_tdocs"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(
        expected_summary["inferred_open_tdocs"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
}

#[test]
#[ignore = "regenerates committed fixtures/mirko/agenda/allocation_synthetic.xlsx"]
fn regenerate_allocation_workbook() {
    let bytes = allocation_workbook_bytes();
    fs::write(fixture_path("agenda/allocation_synthetic.xlsx"), bytes)
        .expect("write deterministic allocation workbook");
}

#[test]
fn filename_corpus_shape_is_consistent() {
    let corpus = read_fixture_json("filenames/corpus.json");
    assert_eq!(corpus["schema_version"], 1);
    let stages: Vec<String> = corpus["coverage_stages"]
        .as_array()
        .expect("coverage_stages")
        .iter()
        .map(|stage| stage.as_str().expect("stage string").to_owned())
        .collect();
    assert_eq!(
        stages,
        [
            "tier0_normalization",
            "tier1_primary",
            "tier2_revision_version",
            "tier3_source_hints",
            "tier4_fallback"
        ]
    );
    let cases = corpus["cases"].as_array().expect("filename cases");
    assert!(cases.len() >= 20);
    let mut seen_focus = BTreeSet::new();
    let mut seen_tiers = BTreeSet::new();
    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let focus = case["focus"].as_str().expect("case focus");
        seen_focus.insert(focus.to_owned());
        assert!(
            stages.iter().any(|stage| stage == focus),
            "case {name} focus"
        );
        let input = case["input"].as_str().expect("case input");
        assert!(!input.is_empty());
        let prefix = case["series_prefix"].as_str().expect("series_prefix");
        assert!(
            prefix.starts_with("S3-") && prefix.len() == 5,
            "case {name} series prefix shape"
        );
        let expected = case["expected"].as_object().expect("expected object");
        let keys: BTreeSet<&str> = expected.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from([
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
                "issues"
            ]),
            "case {name} expected field shape mirrors FilenameInfo"
        );
        let basename = input
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(
            expected["name"].as_str(),
            Some(basename.as_str()),
            "case {name} basename"
        );
        assert!(!expected["normalized"].as_str().unwrap().is_empty());
        if let Some(primary) = expected["primary_tdoc"].as_str() {
            assert!(
                primary.starts_with("S3-") && primary.len() == 9,
                "case {name} primary shape"
            );
        }
        let tier = expected["tier"].as_u64().expect("tier");
        assert!(
            [1, 3, 4].contains(&tier),
            "case {name} tier mirrors legacy output values"
        );
        seen_tiers.insert(tier);
        let confidence = expected["confidence"].as_f64().expect("confidence");
        assert!((0.0..=1.0).contains(&confidence), "case {name} confidence");
        assert!(expected["extension"]
            .as_str()
            .is_some_and(|ext| ext.starts_with('.')));
        assert!(expected["is_shortcut"].is_boolean());
        assert!(expected["source_hints"].is_array());
        for hint in expected["source_hints"].as_array().unwrap() {
            let hint = hint.as_str().expect("hint string");
            assert!(
                hint.starts_with("S3-") && hint.len() == 9,
                "case {name} hint shape"
            );
        }
        assert!(expected["issues"].is_array());
    }
    assert_eq!(seen_focus, stages.into_iter().collect::<BTreeSet<_>>());
    assert!(
        seen_tiers.contains(&1) && seen_tiers.contains(&3) && seen_tiers.contains(&4),
        "filename corpus must cover primary, hint-only and unfiled tiers"
    );
    let shortcut = cases
        .iter()
        .any(|case| case["expected"]["is_shortcut"] == true);
    let document_version = cases
        .iter()
        .any(|case| case["expected"]["document_version"].is_u64());
    let conflict = cases.iter().any(|case| {
        case["expected"]["issues"]
            .as_array()
            .is_some_and(|issues| issues.iter().any(|issue| issue == "revision_conflict"))
    });
    let malformed = cases.iter().any(|case| {
        case["expected"]["issues"].as_array().is_some_and(|issues| {
            issues.iter().any(|issue| {
                issue
                    .as_str()
                    .is_some_and(|text| text.starts_with("malformed_tdoc:"))
            })
        })
    });
    assert!(shortcut, "corpus must cover shortcut extensions");
    assert!(document_version, "corpus must cover -vN document versions");
    assert!(conflict, "corpus must cover revision conflicts");
    assert!(malformed, "corpus must cover malformed TDoc recovery");
}

#[test]
fn mail_fixture_inventory_and_structure() {
    let inventory = read_fixture_json("mail/inventory.json");
    assert_eq!(inventory["schema_version"], 1);

    let mbox_inventory = &inventory["mbox"];
    let mbox_text = read_fixture_text("mail/corpus.mbox");
    assert!(!mbox_text.contains('\r'));
    let messages = split_mbox(&mbox_text);
    assert_eq!(
        messages.len() as u64,
        mbox_inventory["message_count"].as_u64().unwrap()
    );
    assert!(messages.len() >= 12);

    let mut ids: Vec<String> = Vec::new();
    let mut message_id_headers = 0usize;
    let mut missing_ids = 0usize;
    for message in &messages {
        assert!(message.envelope_line.starts_with("From "));
        assert!(message.header("from").is_some());
        assert!(message.header("subject").is_some());
        let date_header = message.header("date");
        if let Some(message_id) = message.message_id() {
            message_id_headers += 1;
            ids.push(message_id.trim_matches(['<', '>']).to_owned());
        } else {
            missing_ids += 1;
            assert_eq!(date_header, Some("not-a-date"));
        }
    }
    assert_eq!(
        message_id_headers as u64,
        mbox_inventory["explicit_message_id_count"]
            .as_u64()
            .unwrap()
    );
    assert_eq!(
        missing_ids as u64,
        mbox_inventory["missing_message_id_count"].as_u64().unwrap()
    );
    let distinct: Vec<String> = ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let inventory_ids: Vec<String> = mbox_inventory["distinct_explicit_message_ids"]
        .as_array()
        .expect("distinct ids")
        .iter()
        .map(|id| id.as_str().expect("id").to_owned())
        .collect();
    assert_eq!(distinct, inventory_ids);
    let duplicate = mbox_inventory["duplicate_message_id"].as_str().unwrap();
    assert_eq!(ids.iter().filter(|id| id.as_str() == duplicate).count(), 2);

    for feature in [
        "[SA3#900][SA3#901][S3-269003]",
        "[SA3#902][S3-269005]",
        "[SA3#902][SA3#900] First tag foreign synthetic message",
        "Subject: Untagged synthetic message",
        "[SA3#900] [5.2] [S3-269006] r2",
        "S3-269007 and S3-269008",
        "S2-2600001",
        "[SA3#900] [5.3.1] Agenda item only",
        "=?UTF-8?B?",
        "References: <msg-sa3-900-001@mail.example.invalid>",
        "In-Reply-To: <msg-sa3-900-002@mail.example.invalid>",
        "Content-Type: text/html; charset=utf-8",
        "<b>S3-269011</b>",
        "Date: not-a-date",
        "S3-269012",
    ] {
        assert!(
            mbox_text.contains(feature),
            "mbox fixture missing feature marker {feature:?}"
        );
    }

    let eml_inventory = &inventory["eml_tree"];
    let eml_root = fixture_path("mail/eml_tree");
    let eml_files: Vec<String> = walk_files(&eml_root)
        .into_iter()
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("eml"))
        .map(|path| {
            path.strip_prefix(&eml_root)
                .expect("relative eml path")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let expected_eml: Vec<String> = eml_inventory["candidate_files"]
        .as_array()
        .expect("candidate files")
        .iter()
        .map(|file| file.as_str().expect("file").to_owned())
        .collect();
    assert_eq!(eml_files, expected_eml);
    assert_eq!(
        eml_files.len() as u64,
        eml_inventory["message_count"].as_u64().unwrap()
    );
    let mut eml_ids = Vec::new();
    for file in &eml_files {
        let text = fs::read_to_string(eml_root.join(file)).expect("read eml");
        assert!(text.starts_with("From: "));
        assert!(text.contains("\nSubject: "));
        let message_id = text
            .lines()
            .find_map(|line| line.strip_prefix("Message-ID: "))
            .expect("eml Message-ID");
        eml_ids.push(message_id.trim_matches(['<', '>']).to_owned());
    }
    let inventory_eml_ids: Vec<String> = eml_inventory["message_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(eml_ids, inventory_eml_ids);
    for ignored in eml_inventory["ignored_files"].as_array().unwrap() {
        assert!(eml_root.join(ignored.as_str().unwrap()).is_file());
    }

    let tb_inventory = &inventory["thunderbird"];
    let tb_root = fixture_path("mail/thunderbird");
    let expected_candidates: Vec<String> = tb_inventory["mbox_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file.as_str().unwrap().to_owned())
        .collect();
    let mut discovered = Vec::new();
    let mut total_tb_messages = 0usize;
    let mut tb_ids = Vec::new();
    for relative in &expected_candidates {
        let path = tb_root.join(relative);
        assert!(
            path.is_file(),
            "missing Thunderbird mbox candidate {relative}"
        );
        let bytes = fs::read(&path).expect("read Thunderbird mbox");
        assert_eq!(
            &bytes[..5],
            b"From ",
            "candidate must start with mbox From line"
        );
        let text = String::from_utf8(bytes).expect("Thunderbird mbox UTF-8");
        let messages = split_mbox(&text);
        total_tb_messages += messages.len();
        for message in messages {
            tb_ids.push(
                message
                    .message_id()
                    .expect("Thunderbird Message-ID")
                    .trim_matches(['<', '>'])
                    .to_owned(),
            );
        }
        discovered.push(relative.clone());
    }
    assert_eq!(discovered, expected_candidates);
    assert_eq!(
        total_tb_messages as u64,
        tb_inventory["message_count"].as_u64().unwrap()
    );
    let inventory_tb_ids: Vec<String> = tb_inventory["message_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(tb_ids, inventory_tb_ids);
    for ignored in tb_inventory["ignored_files"].as_array().unwrap() {
        let relative = ignored.as_str().unwrap();
        let path = tb_root.join(relative);
        let bytes = fs::read(&path).expect("read ignored Thunderbird file");
        assert_ne!(
            &bytes[..bytes.len().min(5)],
            b"From ",
            "ignored file {relative} must not look like mbox"
        );
    }
    assert!(tb_root.join("Inbox.sbd").is_dir());
    assert!(tb_root.join("Inbox.sbd/SA3.sbd").is_dir());
    assert!(tb_root.join("Inbox.sbd/SA3.msf").is_file());
}

#[test]
fn text_fixtures_are_utf8_lf_and_contain_no_private_markers() {
    let forbidden = [
        "/home/",
        "Workspace/mirko",
        "meetings/SA3-130",
        "agenda_2026-10-16.htm",
        "10.10.10.10",
        "alice@example.org",
    ];
    let text_files = support::text_fixture_files();
    assert!(!text_files.is_empty());
    assert!(
        text_files.iter().any(|path| path.ends_with("README.md")),
        "fixture corpus needs README.md"
    );
    for path in &text_files {
        let bytes = fs::read(path).expect("read text fixture");
        let text = String::from_utf8(bytes.clone()).unwrap_or_else(|error| {
            panic!("text fixture {} is not UTF-8: {error}", path.display())
        });
        assert!(
            !text.contains('\r'),
            "text fixture {} must use LF line endings",
            path.display()
        );
        for marker in forbidden {
            assert!(
                !text.contains(marker),
                "fixture {} contains forbidden private marker {marker:?}",
                path.display()
            );
        }
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            let _: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("invalid JSON in {}: {error}", path.display()));
        }
        assert!(path.starts_with(fixtures_root()));
    }

    let readme = read_fixture_text("README.md");
    for needle in [
        "synthetic",
        "no real",
        "example.invalid",
        "policy_cases.json",
        "agenda_synthetic.htm",
        "allocation_rows.json",
        "filenames/corpus.json",
        "mail/corpus.mbox",
        "goldens/README.md",
        "S6-01",
        "S6-02",
        "S6-11",
        "S6-15",
        "S6-19",
        "S6-25",
        "S6-29",
        "S6-35",
        "regenerate_allocation_workbook",
    ] {
        assert!(
            readme.contains(needle),
            "fixtures README missing required documentation marker {needle:?}"
        );
    }

    let goldens = read_fixture_text("goldens/README.md");
    for needle in [
        "G-MIRKO",
        "G-MAIL",
        "policy_cases.golden.json",
        "agenda_synthetic.golden.json",
        "mail_ingest.golden.json",
        "lineage_export.golden.json",
        "Normalization rules",
    ] {
        assert!(
            goldens.contains(needle),
            "goldens README missing planned section {needle:?}"
        );
    }
}

#[test]
fn synthetic_v7_db_builder_and_seed_use_real_migrations() {
    let empty = SyntheticMeetingDb::empty();
    assert!(empty.folder().is_dir());
    assert!(empty.db_path().is_file());
    let conn = empty.connect_read_only();
    assert_eq!(
        current_schema_version(&conn).expect("schema version"),
        LATEST_SCHEMA_VERSION
    );
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(user_version, LATEST_SCHEMA_VERSION);
    let migration_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_migration", [], |row| {
            row.get(0)
        })
        .expect("migration count");
    assert_eq!(migration_rows, LATEST_SCHEMA_VERSION);
    let tables = schema_tables(&conn).expect("schema tables");
    for table in REQUIRED_TABLES {
        assert!(tables.contains(*table), "missing table {table}");
    }
    let views = schema_views(&conn).expect("schema views");
    for view in REQUIRED_VIEWS {
        assert!(views.contains(*view), "missing view {view}");
    }
    let indexes = schema_indexes(&conn).expect("schema indexes");
    for index in REQUIRED_INDEXES {
        assert!(indexes.contains(*index), "missing index {index}");
    }
    let tdoc_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM tdoc", [], |row| row.get(0))
        .expect("empty tdoc count");
    assert_eq!(tdoc_count, 0);

    let seeded = SyntheticMeetingDb::seeded();
    let conn = seeded.connect_read_only();
    let counts: BTreeMap<&str, i64> = [
        "meeting_meta",
        "blob",
        "remote_entry",
        "artifact",
        "artifact_observation",
        "ingest_run",
        "tdoc",
        "tracked_tdoc",
        "assertion",
        "conflict",
        "note",
        "thread",
        "email",
        "email_mention",
        "user_action",
        "node_status",
        "hidden_node",
        "notification_seen",
    ]
    .into_iter()
    .map(|table| {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap_or_else(|error| panic!("count {table}: {error}"));
        (table, count)
    })
    .collect();
    for (table, count) in &counts {
        assert!(*count > 0, "seeded table {table} must not be empty");
    }
    assert_eq!(counts["tdoc"], 2);
    assert_eq!(counts["email"], 1);
    let meeting_id: String = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = 'meeting_id'",
            [],
            |row| row.get(0),
        )
        .expect("meeting id");
    assert_eq!(meeting_id, "SA3#900");
    let edge: (String, String, String) = conn
        .query_row(
            "SELECT source, target, kind FROM edge_current WHERE assertion_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("edge_current view row");
    assert_eq!(
        edge,
        (
            "S3-269002".to_owned(),
            "S3-269001".to_owned(),
            "revision_of".to_owned()
        )
    );
    let fts_matches: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM email_fts WHERE email_fts MATCH 'Synthetic'",
            [],
            |row| row.get(0),
        )
        .expect("FTS query");
    assert_eq!(fts_matches, 1);
    let digest = sha256_hex(b"synthetic");
    assert_eq!(digest.len(), 64);
    assert!(digest
        .chars()
        .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    let expected_digest = sha2::Sha256::digest(b"synthetic")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(digest, expected_digest);
}

#[test]
fn config_fixtures_parse_through_s6_02_parser() {
    use glue_meetings::config::MeetingConfig;

    for file in [
        "minimal.json",
        "full.json",
        "legacy_lineage.json",
        "unknown_keys.json",
        "meeting_tags_override.json",
    ] {
        let text = read_fixture_text(&format!("configs/{file}"));
        let loaded = MeetingConfig::from_json_str(&text)
            .unwrap_or_else(|error| panic!("S6-02 parser rejected {file}: {error}"));
        assert_eq!(loaded.config.schema_version, 1, "{file}");
        assert!(
            loaded
                .policy()
                .expect("policy synthesis")
                .validate()
                .is_ok(),
            "{file} policy must validate"
        );
        if file == "unknown_keys.json" {
            assert!(
                !loaded.warnings.is_empty(),
                "unknown_keys.json should report warnings"
            );
        }
    }
    let tagged =
        MeetingConfig::from_json_str(&read_fixture_text("configs/meeting_tags_override.json"))
            .expect("tagged fixture");
    assert_eq!(
        tagged.config.meeting_tags,
        vec!["SA3#901".to_owned(), "SA3#902".to_owned()]
    );
}
