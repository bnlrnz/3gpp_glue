//! Lineage and LS edge derivation tests (S6-12) including synthetic fixture
//! replay and table-driven branch coverage. All TDocs/titles are fictional
//! fixture data; no network or real data is used.

mod support;

use std::collections::BTreeMap;

use glue_meetings::ingest::agenda_html::{parse_agenda_html_bytes, AgendaRow, LineageIssue};
use glue_meetings::ingest::agenda_lineage::{
    derive_lineage, derive_ls_edges, enrich_parsed_agenda, parse_agenda_bytes_with_lineage,
    parse_agenda_file_with_lineage, parse_agenda_with_lineage, AgendaLineageResult, LineageEdge,
};
use glue_meetings::policy::SessionPolicy;
use support::{fixture_path, read_fixture_bytes, read_fixture_text};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn row(
    tdoc: &str,
    title: &str,
    doc_type: Option<&str>,
    decision: Option<&str>,
    replaced_by: Option<&str>,
    replaces: Option<&str>,
) -> AgendaRow {
    AgendaRow {
        tdoc: tdoc.to_owned(),
        agenda_item: None,
        topic: None,
        title: title.to_owned(),
        source: String::new(),
        r#type: doc_type.map(str::to_owned),
        for_action: None,
        avail: None,
        treated: None,
        treated_note: None,
        decision: decision.map(str::to_owned),
        withdrawn: None,
        replaced_by: replaced_by.map(str::to_owned),
        replaces: replaces.map(str::to_owned),
        zip_path: None,
        raw: BTreeMap::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn edge(
    source: &str,
    target: &str,
    kind: &str,
    confidence: f64,
    verified: bool,
    reason: &str,
) -> LineageEdge {
    LineageEdge {
        source: source.to_owned(),
        target: target.to_owned(),
        kind: kind.to_owned(),
        confidence,
        verified,
        reason: reason.to_owned(),
    }
}

fn issue(kind: &str, tdoc: &str, detail: &str) -> LineageIssue {
    LineageIssue::new(kind, Some(tdoc.to_owned()), detail)
}

fn lr(tdoc: &str, title: &str, doc_type: &str) -> AgendaRow {
    row(tdoc, title, Some(doc_type), Some("agreed"), None, None)
}

fn sa3_policy() -> SessionPolicy {
    SessionPolicy::sa3()
}

// ---------------------------------------------------------------------------
// Synthetic SA3 fixture replay
// ---------------------------------------------------------------------------

fn fixture_lineage_result() -> AgendaLineageResult {
    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    let parsed = parse_agenda_html_bytes(&bytes, &sa3_policy(), None)
        .expect("synthetic agenda fixture decodes and parses");
    enrich_parsed_agenda(parsed, &sa3_policy())
}

#[test]
fn fixture_replay_sa3_exact_edges_and_issues() {
    let result = fixture_lineage_result();

    assert_eq!(result.raw_row_count, 23);
    assert_eq!(result.header.len(), 13);
    assert_eq!(
        result.source_timestamp.as_deref(),
        Some("2026-10-16T14:37:00")
    );
    assert_eq!(result.rows.len(), 22);

    // Expected edges documented from the legacy Mirko `derive_lineage` output
    // for the synthetic fixture, sorted by (target, source, kind).
    assert_eq!(
        result.edges,
        vec![
            edge("S3-269001", "S3-269002", "revision_of", 1.0, true, ""),
            edge("S3-269019", "S3-269002", "merged_into", 1.0, true, ""),
            edge("S3-269003", "S3-269004", "revision_of", 1.0, true, ""),
            edge("S3-269005", "S3-269004", "merged_into", 1.0, true, ""),
            edge(
                "S3-269006",
                "S3-269007",
                "based_on",
                0.3,
                false,
                "ambiguous baseline"
            ),
            edge(
                "S3-269008",
                "S3-269007",
                "based_on",
                0.3,
                false,
                "ambiguous baseline"
            ),
            edge(
                "S3-269011",
                "S3-269010",
                "based_on",
                0.5,
                false,
                "Replaces without reverse link"
            ),
            edge(
                "S3-269013",
                "S3-269014",
                "based_on",
                1.0,
                false,
                "LS title match"
            ),
            edge("S3-269009", "S3-269999", "revision_of", 1.0, true, ""),
        ]
    );

    // Parser `inferred_open` is merged with lineage issues and sorted by
    // (kind, tdoc), matching legacy `parse_agenda_html`.
    assert_eq!(
        result.issues,
        vec![
            issue(
                "ambiguous_baseline",
                "S3-269007",
                "cannot determine baseline among S3-269006, S3-269008"
            ),
            issue("duplicate_tdoc", "S3-269018", "TDoc appears more than once"),
            issue(
                "inferred_open",
                "S3-269000",
                "Decision cell was empty; projected as 'open'"
            ),
            issue(
                "missing_replaced_by",
                "S3-269012",
                "Decision=merged but Replaced-by is empty"
            ),
            issue(
                "target_missing",
                "S3-269999",
                "Replaced-by points at a TDoc absent from this table"
            ),
        ]
    );
}

#[test]
fn fixture_replay_all_entry_points_agree_and_serde_round_trips() {
    let expected = fixture_lineage_result();

    let text = read_fixture_text("agenda/agenda_synthetic.htm");
    assert_eq!(parse_agenda_with_lineage(&text, &sa3_policy()), expected);

    let bytes = read_fixture_bytes("agenda/agenda_synthetic.htm");
    assert_eq!(
        parse_agenda_bytes_with_lineage(&bytes, &sa3_policy(), None).unwrap(),
        expected
    );
    assert_eq!(
        parse_agenda_file_with_lineage(fixture_path("agenda/agenda_synthetic.htm"), &sa3_policy())
            .unwrap(),
        expected
    );

    let json = serde_json::to_string(&expected).unwrap();
    let round_trip: AgendaLineageResult = serde_json::from_str(&json).unwrap();
    assert_eq!(round_trip, expected);

    let first_edge = serde_json::to_string(&expected.edges[0]).unwrap();
    assert_eq!(
        first_edge,
        r#"{"source":"S3-269001","target":"S3-269002","kind":"revision_of","confidence":1.0,"verified":true,"reason":""}"#
    );
    let first_issue = serde_json::to_string(&expected.issues[0]).unwrap();
    assert_eq!(
        first_issue,
        r#"{"kind":"ambiguous_baseline","tdoc":"S3-269007","detail":"cannot determine baseline among S3-269006, S3-269008"}"#
    );
}

// ---------------------------------------------------------------------------
// Replacement/merge lineage branches
// ---------------------------------------------------------------------------

#[test]
fn revision_and_merge_with_unique_baseline() {
    let rows = vec![
        row(
            "S3-269101",
            "base one",
            Some("CR"),
            Some("revised"),
            Some("S3-269103"),
            None,
        ),
        row(
            "S3-269102",
            "base two",
            Some("CR"),
            Some("revised"),
            Some("S3-269103"),
            None,
        ),
        row(
            "S3-269103",
            "merged result",
            Some("CR"),
            Some("agreed"),
            None,
            Some("S3-269101"),
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert!(issues.is_empty());
    assert_eq!(
        edges,
        vec![
            edge("S3-269101", "S3-269103", "revision_of", 1.0, true, ""),
            edge("S3-269102", "S3-269103", "merged_into", 1.0, true, ""),
        ]
    );

    // Without a target Replaces hint, a single revised source is the baseline.
    let rows = vec![
        row(
            "S3-269111",
            "base",
            Some("CR"),
            Some("revised"),
            Some("S3-269113"),
            None,
        ),
        row(
            "S3-269112",
            "merge source",
            Some("CR"),
            Some("agreed"),
            Some("S3-269113"),
            None,
        ),
        row(
            "S3-269113",
            "merge result",
            Some("CR"),
            Some("agreed"),
            None,
            None,
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert!(issues.is_empty());
    assert_eq!(
        edges,
        vec![
            edge("S3-269111", "S3-269113", "revision_of", 1.0, true, ""),
            edge("S3-269112", "S3-269113", "merged_into", 1.0, true, ""),
        ]
    );
}

#[test]
fn ambiguous_baseline_marks_sources_based_on_and_emits_issue() {
    let rows = vec![
        row(
            "S3-269201",
            "ambiguous one",
            Some("CR"),
            Some("revised"),
            Some("S3-269203"),
            None,
        ),
        row(
            "S3-269202",
            "ambiguous two",
            Some("CR"),
            Some("revised"),
            Some("S3-269203"),
            None,
        ),
        row(
            "S3-269203",
            "ambiguous result",
            Some("CR"),
            Some("agreed"),
            None,
            None,
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert_eq!(
        edges,
        vec![
            edge(
                "S3-269201",
                "S3-269203",
                "based_on",
                0.3,
                false,
                "ambiguous baseline"
            ),
            edge(
                "S3-269202",
                "S3-269203",
                "based_on",
                0.3,
                false,
                "ambiguous baseline"
            ),
        ]
    );
    assert_eq!(
        issues,
        vec![issue(
            "ambiguous_baseline",
            "S3-269203",
            "cannot determine baseline among S3-269201, S3-269202"
        )]
    );
}

#[test]
fn baseline_not_revised_and_baseline_not_linked_diagnostics() {
    // Chosen baseline (from target Replaces) is not marked revised.
    let rows = vec![
        row(
            "S3-269301",
            "agreed baseline",
            Some("CR"),
            Some("agreed"),
            Some("S3-269302"),
            None,
        ),
        row(
            "S3-269302",
            "result",
            Some("CR"),
            Some("agreed"),
            None,
            Some("S3-269301"),
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert_eq!(
        edges,
        vec![edge("S3-269301", "S3-269302", "revision_of", 1.0, true, "")]
    );
    assert_eq!(
        issues,
        vec![issue(
            "baseline_not_revised",
            "S3-269301",
            "chosen baseline has Decision=agreed"
        )]
    );

    // Target Replaces points at a TDoc that does not link back to the target.
    let rows = vec![
        row(
            "S3-269311",
            "source",
            Some("CR"),
            Some("revised"),
            Some("S3-269312"),
            None,
        ),
        row(
            "S3-269312",
            "result",
            Some("CR"),
            Some("agreed"),
            None,
            Some("S3-269310"),
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert_eq!(
        edges,
        vec![
            edge(
                "S3-269310",
                "S3-269312",
                "based_on",
                0.5,
                false,
                "Replaces without reverse link"
            ),
            edge("S3-269311", "S3-269312", "revision_of", 1.0, true, ""),
        ]
    );
    assert_eq!(
        issues,
        vec![issue(
            "baseline_not_linked",
            "S3-269312",
            "Replaces=S3-269310 but that row does not point Replaced-by at S3-269312"
        )]
    );
}

#[test]
fn standalone_replaces_missing_target_and_missing_replaced_by() {
    // Replaced-by target absent from the table still yields a verified edge
    // and `target_missing`; a lone source is inferred as baseline.
    let rows = vec![row(
        "S3-269401",
        "missing target source",
        Some("CR"),
        Some("revised"),
        Some("S3-269499"),
        None,
    )];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert_eq!(
        edges,
        vec![edge("S3-269401", "S3-269499", "revision_of", 1.0, true, "")]
    );
    assert_eq!(
        issues,
        vec![issue(
            "target_missing",
            "S3-269499",
            "Replaced-by points at a TDoc absent from this table"
        )]
    );

    // Standalone Replaces, missing Replaced-by decisions and self-Replaces.
    let rows = vec![
        row(
            "S3-269411",
            "standalone",
            Some("CR"),
            Some("revised"),
            None,
            Some("S3-269410"),
        ),
        row(
            "S3-269412",
            "merged without link",
            Some("CR"),
            Some("merged"),
            None,
            None,
        ),
        row(
            "S3-269413",
            "self replaces",
            Some("CR"),
            Some("agreed"),
            None,
            Some("S3-269413"),
        ),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert_eq!(
        edges,
        vec![edge(
            "S3-269410",
            "S3-269411",
            "based_on",
            0.5,
            false,
            "Replaces without reverse link"
        )]
    );
    assert_eq!(
        issues,
        vec![
            issue(
                "missing_replaced_by",
                "S3-269411",
                "Decision=revised but Replaced-by is empty"
            ),
            issue(
                "missing_replaced_by",
                "S3-269412",
                "Decision=merged but Replaced-by is empty"
            ),
        ]
    );
}

#[test]
fn duplicate_tdoc_and_self_replaced_by_follow_legacy() {
    let rows = vec![
        row("S3-269501", "first", Some("CR"), Some("agreed"), None, None),
        row(
            "S3-269501",
            "second",
            Some("CR"),
            Some("agreed"),
            None,
            None,
        ),
        row("S3-269501", "third", Some("CR"), Some("agreed"), None, None),
    ];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert!(edges.is_empty());
    assert_eq!(
        issues,
        vec![
            issue("duplicate_tdoc", "S3-269501", "TDoc appears more than once"),
            issue("duplicate_tdoc", "S3-269501", "TDoc appears more than once"),
        ]
    );

    // Self Replaced-by creates no edge; the legacy baseline check still runs.
    let rows = vec![row(
        "S3-269511",
        "self replaced by",
        Some("CR"),
        Some("agreed"),
        Some("S3-269511"),
        None,
    )];
    let (edges, issues) = derive_lineage(&rows, &sa3_policy());
    assert!(edges.is_empty());
    assert_eq!(
        issues,
        vec![issue(
            "baseline_not_revised",
            "S3-269511",
            "chosen baseline has Decision=agreed"
        )]
    );
}

// ---------------------------------------------------------------------------
// LS edge derivation
// ---------------------------------------------------------------------------

#[test]
fn ls_edges_normalize_prefix_stopwords_and_round_confidence() {
    // Partial overlap: legacy score 0.633333... rounds to 0.63.
    let rows = vec![
        lr(
            "S3-269601",
            "Quantum key schedule for fictional interface",
            "LS in",
        ),
        lr("S3-269602", "Reply LS out: Quantum key schedule", "LS out"),
    ];
    assert_eq!(
        derive_ls_edges(&rows, &sa3_policy()),
        vec![edge(
            "S3-269601",
            "S3-269602",
            "based_on",
            0.63,
            false,
            "LS title match"
        )]
    );

    // Prefix, stopwords, punctuation and case all normalize to the same tokens.
    let rows = vec![
        lr(
            "S3-269603",
            "[Draft] LS in on security aspects of quantum key distribution",
            "LS in",
        ),
        lr(
            "S3-269604",
            "Reply LS out: security aspects of quantum key distribution!",
            "LS out",
        ),
    ];
    assert_eq!(
        derive_ls_edges(&rows, &sa3_policy()),
        vec![edge(
            "S3-269603",
            "S3-269604",
            "based_on",
            1.0,
            false,
            "LS title match"
        )]
    );

    // Exact half at two decimals: legacy Python round(0.625, 2) == 0.62.
    let rows = vec![
        lr("S3-269605", "LS in on alpha beta gamma", "LS in"),
        lr("S3-269606", "LS out: alpha beta delta", "LS out"),
    ];
    assert_eq!(
        derive_ls_edges(&rows, &sa3_policy()),
        vec![edge(
            "S3-269605",
            "S3-269606",
            "based_on",
            0.62,
            false,
            "LS title match"
        )]
    );
}

#[test]
fn ls_edges_threshold_clear_best_and_policy_overrides() {
    // Similarity 0.051282... is below the default threshold 0.45.
    let below = vec![
        lr("S3-269701", "LS in on security aspects", "LS in"),
        lr("S3-269702", "LS out: totally different topic", "LS out"),
    ];
    assert!(derive_ls_edges(&below, &sa3_policy()).is_empty());

    let mut policy = sa3_policy();
    policy.agenda.ls_similarity_threshold = 0.05;
    assert_eq!(
        derive_ls_edges(&below, &policy),
        vec![edge(
            "S3-269701",
            "S3-269702",
            "based_on",
            0.05,
            false,
            "LS title match"
        )]
    );

    // A threshold above an otherwise valid 0.63 match suppresses it.
    let partial = vec![
        lr(
            "S3-269711",
            "Quantum key schedule for fictional interface",
            "LS in",
        ),
        lr("S3-269712", "Reply LS out: Quantum key schedule", "LS out"),
    ];
    let mut high_threshold = sa3_policy();
    high_threshold.agenda.ls_similarity_threshold = 0.7;
    assert!(derive_ls_edges(&partial, &high_threshold).is_empty());

    // Two incoming rows tie exactly on the outgoing title: default margin
    // skips the ambiguous match; margin 0 picks the first incoming row.
    let tied = vec![
        lr(
            "S3-269721",
            "[Draft] LS in on fictional spectrum sharing",
            "LS in",
        ),
        lr(
            "S3-269722",
            "[Draft] LS in fictional spectrum sharing",
            "LS in",
        ),
        lr(
            "S3-269723",
            "Reply LS out: fictional spectrum sharing",
            "LS out",
        ),
    ];
    assert!(derive_ls_edges(&tied, &sa3_policy()).is_empty());
    let mut zero_margin = sa3_policy();
    zero_margin.agenda.ls_similarity_margin = 0.0;
    assert_eq!(
        derive_ls_edges(&tied, &zero_margin),
        vec![edge(
            "S3-269721",
            "S3-269723",
            "based_on",
            1.0,
            false,
            "LS title match"
        )]
    );

    // Clear best match wins even when it is not the first incoming row.
    let clear_best = vec![
        lr("S3-269731", "LS in on alpha beta gamma delta", "LS in"),
        lr("S3-269732", "LS in on alpha beta gamma", "LS in"),
        lr("S3-269733", "LS out: alpha beta gamma", "LS out"),
    ];
    assert_eq!(
        derive_ls_edges(&clear_best, &sa3_policy()),
        vec![edge(
            "S3-269732",
            "S3-269733",
            "based_on",
            1.0,
            false,
            "LS title match"
        )]
    );
}

#[test]
fn ls_edges_filter_types_and_ignore_tokenless_titles() {
    let mut rows = vec![
        lr("S3-269801", "Quantum key schedule", "CR"),
        lr("S3-269802", "Quantum key schedule", "LS in"),
        lr("S3-269803", "Reply LS out: Quantum key schedule", "other"),
    ];
    assert!(derive_ls_edges(&rows, &sa3_policy()).is_empty());

    rows.push(lr(
        "S3-269804",
        "Reply LS out: Quantum key schedule",
        "LS out",
    ));
    assert_eq!(
        derive_ls_edges(&rows, &sa3_policy()),
        vec![edge(
            "S3-269802",
            "S3-269804",
            "based_on",
            1.0,
            false,
            "LS title match"
        )]
    );

    let tokenless = vec![
        lr("S3-269811", "LS in on the of and", "LS in"),
        lr("S3-269812", "LS out: the of and", "LS out"),
    ];
    assert!(derive_ls_edges(&tokenless, &sa3_policy()).is_empty());
}

#[test]
fn generic_policy_uses_default_ls_thresholds_for_s2_rows() {
    let policy = SessionPolicy::sa2();
    assert!(policy.agenda.types.canonical.is_empty());
    let rows = vec![
        lr("S2-2600001", "LS in on generic security", "LS in"),
        lr("S2-2600002", "Reply LS out: generic security", "LS out"),
    ];
    assert_eq!(
        derive_ls_edges(&rows, &policy),
        vec![edge(
            "S2-2600001",
            "S2-2600002",
            "based_on",
            1.0,
            false,
            "LS title match"
        )]
    );

    let lineage_rows = vec![
        row(
            "S2-2600003",
            "generic base",
            Some("CR"),
            Some("revised"),
            Some("S2-2600004"),
            None,
        ),
        row(
            "S2-2600004",
            "generic result",
            Some("CR"),
            Some("agreed"),
            None,
            Some("S2-2600003"),
        ),
    ];
    let (edges, issues) = derive_lineage(&lineage_rows, &policy);
    assert!(issues.is_empty());
    assert_eq!(
        edges,
        vec![edge(
            "S2-2600003",
            "S2-2600004",
            "revision_of",
            1.0,
            true,
            ""
        )]
    );
}
