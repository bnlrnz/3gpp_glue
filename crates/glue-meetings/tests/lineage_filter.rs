//! Offline tests for Mirko lineage filters, topology helpers and draft chaining
//! (S6-31).
//!
//! The fixtures are synthetic replays of the legacy TypeScript tests in
//! `frontend/src/{agendaFilter,sourceFilter,lineageTabs}.test.ts` and
//! `frontend/src/components/LineageView.test.tsx`. No real meeting data, mail
//! or network is used.

use glue_meetings::config::LineageFilters as ConfigLineageFilters;
use glue_meetings::lineage::filter::{
    agenda_filter_options, agenda_sort_key, agenda_topic_label, chain_drafts, compare_agenda,
    distribute_mails, filter_lineage, filter_matches, filter_options, filters_from_config,
    filters_to_config, hidden_by_controls, hidden_ids, html_connected_ids, normalize_filter_values,
    source_matches, split_sources, tracked_connected_ids, unique_source_companies, visible_lineage,
    FilterContext, LineageFilters,
};
use glue_meetings::repository::lineage::{LineageEdge, LineageNode, LineageResponse};
use glue_meetings::repository::tdocs::MailSummary;
use serde_json::json;

fn node(id: &str) -> LineageNode {
    LineageNode {
        tdoc_number: id.to_owned(),
        title: Some(format!("Title {id}")),
        decision: None,
        state_source: Some("html".to_owned()),
        agenda_item: None,
        topic: None,
        tdoc_type: None,
        source: None,
        is_tracked: false,
        is_provisional: false,
        first_seen_at: None,
        notes_count: 0,
        node_status: None,
        is_hidden: false,
        node_kind: "tdoc".to_owned(),
        attached_to: None,
        artifact_id: None,
        logical_path: None,
        status: None,
        remote_mtime: None,
        filename: None,
        kind: None,
        blob_hash: None,
        remote_size: None,
        is_ephemeral: None,
        merged_from: Vec::new(),
    }
}

fn draft_node(id: &str, parent: &str, artifact_id: i64) -> LineageNode {
    let mut draft = node(id);
    draft.title = Some(format!("draft {id}"));
    draft.decision = Some("present".to_owned());
    draft.state_source = Some("artifact".to_owned());
    draft.tdoc_type = Some("working draft".to_owned());
    draft.node_kind = "draft".to_owned();
    draft.attached_to = Some(parent.to_owned());
    draft.artifact_id = Some(artifact_id);
    draft
}

fn edge(source: &str, target: &str, kind: &str) -> LineageEdge {
    LineageEdge {
        source: source.to_owned(),
        target: target.to_owned(),
        kind: kind.to_owned(),
        confidence: 1.0,
        verified: true,
        source_ref: None,
        active: true,
        muted: false,
        emails: Vec::new(),
        assertion_id: None,
        assertion_source: None,
        observed_at: None,
        detail: None,
    }
}

fn mail(id: i64, date_utc: Option<&str>, ingested_at: &str) -> MailSummary {
    MailSummary {
        id,
        message_id: format!("m{id}@example.test"),
        thread_id: None,
        subject: Some(format!("Mail {id}")),
        from_addr: Some("Alice <alice@example.test>".to_owned()),
        to_addrs: None,
        cc_addrs: None,
        date_utc: date_utc.map(str::to_owned),
        agenda_item: None,
        meeting_id: Some("SA3#900".to_owned()),
        ingested_at: ingested_at.to_owned(),
        inference: None,
    }
}

fn fixture_lineage() -> LineageResponse {
    let mut original = node("S3-264202");
    original.title = Some("Original CR".to_owned());
    original.decision = Some("revised".to_owned());
    original.agenda_item = Some("5.3.1.3".to_owned());
    original.topic = Some("Security".to_owned());
    original.tdoc_type = Some("CR".to_owned());
    original.source = Some("Huawei".to_owned());
    original.is_tracked = true;
    original.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    original.notes_count = 1;
    original.node_status = Some("Support".to_owned());

    let mut revised = node("S3-264203");
    revised.title = Some("Revised CR".to_owned());
    revised.decision = Some("agreed".to_owned());
    revised.agenda_item = Some("5.3.1.3".to_owned());
    revised.topic = Some("Security".to_owned());
    revised.tdoc_type = Some("CR".to_owned());
    revised.source = Some("Huawei".to_owned());
    revised.first_seen_at = Some("2026-10-16T10:05:00.000000Z".to_owned());

    let mut revision = edge("S3-264202", "S3-264203", "revision_of");
    revision.source_ref = Some("agenda".to_owned());
    revision.emails = vec![
        mail(1, Some("2026-10-16T12:00:00.000000Z"), ""),
        mail(2, Some("2026-10-16T12:30:00.000000Z"), ""),
    ];

    LineageResponse {
        nodes: vec![original, revised],
        edges: vec![revision],
    }
}

fn node_ids(lineage: &LineageResponse) -> Vec<&str> {
    lineage
        .nodes
        .iter()
        .map(|node| node.tdoc_number.as_str())
        .collect()
}

#[test]
fn filters_defaults_legacy_normalization_and_serde_roundtrip() {
    let default = LineageFilters::default();
    assert!(default.agenda.is_empty());
    assert!(default.r#type.is_empty());
    assert!(default.state.is_empty());
    assert!(default.source.is_empty());
    assert!(!default.tracked);
    assert!(default.include_ephemeral);
    assert!(!default.hide_withdrawn);
    assert!(!default.hide_not_treated);
    assert!(!default.hide_unknown);
    assert!(!default.show_hidden);
    assert!(!default.has_filters());
    assert!(default.is_active_for_lineage());

    let legacy = filters_from_config(&json!({
        "agenda": "5.3.1.3",
        "type": "CR",
        "state": "agreed",
        "source": "Huawei"
    }));
    assert_eq!(legacy.agenda, vec!["5.3.1.3"]);
    assert_eq!(legacy.r#type, vec!["CR"]);
    assert_eq!(legacy.state, vec!["agreed"]);
    assert_eq!(legacy.source, vec!["Huawei"]);
    assert!(legacy.include_ephemeral);

    let parsed = LineageFilters::from_json_value(&json!({
        "agenda": ["5.1", "5.1", "", 7, null, "5.2"],
        "type": null,
        "tracked": "yes",
        "include_ephemeral": "yes",
        "hide_withdrawn": 1,
        "hide_not_treated": true,
        "hide_unknown": null,
        "show_hidden": false,
        "unknown_field": true
    }));
    assert_eq!(parsed.agenda, vec!["5.1", "5.2"]);
    assert!(parsed.r#type.is_empty());
    assert!(!parsed.tracked);
    assert!(parsed.include_ephemeral);
    assert!(!parsed.hide_withdrawn);
    assert!(parsed.hide_not_treated);
    assert!(!parsed.hide_unknown);
    assert!(!parsed.show_hidden);

    let camel = LineageFilters::from_json_value(&json!({
        "includeEphemeral": false,
        "showHidden": true,
        "hideWithdrawn": true
    }));
    assert!(!camel.include_ephemeral);
    assert!(camel.show_hidden);
    assert!(camel.hide_withdrawn);

    assert_eq!(LineageFilters::from_json_value(&json!(null)), default);
    assert_eq!(LineageFilters::from_config_value(&json!(null)), default);
    assert_eq!(
        normalize_filter_values(Some(&json!(""))),
        Vec::<String>::new()
    );
    assert_eq!(
        normalize_filter_values(Some(&json!(["A", "A", 1, "", "B"]))),
        vec!["A", "B"]
    );
    assert_eq!(normalize_filter_values(None), Vec::<String>::new());

    let filters = LineageFilters {
        agenda: vec!["5.3.1.3".to_owned(), "5.3.1.4".to_owned()],
        r#type: vec!["CR".to_owned(), "LS in".to_owned()],
        state: vec!["agreed".to_owned(), "revised".to_owned()],
        source: vec!["Huawei".to_owned(), "Nokia".to_owned()],
        tracked: true,
        include_ephemeral: false,
        hide_withdrawn: true,
        hide_not_treated: false,
        hide_unknown: false,
        show_hidden: false,
    };
    let value = filters_to_config(&filters);
    assert_eq!(value["agenda"], json!(["5.3.1.3", "5.3.1.4"]));
    assert_eq!(value["type"], json!(["CR", "LS in"]));
    assert_eq!(value["include_ephemeral"], json!(false));
    assert_eq!(value["hide_withdrawn"], json!(true));
    let round_trip: LineageFilters = serde_json::from_value(value).expect("deserialize");
    assert_eq!(round_trip, filters);
    assert_eq!(
        serde_json::to_string(&filters).expect("serialize"),
        serde_json::to_string(&round_trip).expect("serialize again")
    );

    let config_filters: ConfigLineageFilters = (&filters).into();
    assert_eq!(config_filters.agenda, filters.agenda);
    assert_eq!(config_filters.r#type, filters.r#type);
    assert_eq!(config_filters.include_ephemeral, filters.include_ephemeral);
    let back: LineageFilters = (&config_filters).into();
    assert_eq!(back, filters);

    let shown = LineageFilters {
        show_hidden: true,
        ..LineageFilters::default()
    };
    assert!(shown.has_filters());
    assert!(!shown.is_active_for_lineage());
}

#[test]
fn source_helpers_match_legacy_source_filter_tests() {
    assert_eq!(
        split_sources(Some("Huawei, HiSilicon")),
        vec!["Huawei", "HiSilicon"]
    );
    assert_eq!(split_sources(Some("vivo,Nokia")), vec!["vivo", "Nokia"]);
    assert_eq!(
        split_sources(Some("  Ericsson ,  BSI (DE) ")),
        vec!["Ericsson", "BSI (DE)"]
    );
    assert!(split_sources(None).is_empty());
    assert!(split_sources(Some("")).is_empty());

    assert_eq!(
        unique_source_companies([
            Some("Huawei, HiSilicon"),
            Some("Ericsson"),
            Some("HUAWEI"),
            None,
            Some("Nokia, Ericsson"),
        ]),
        vec!["Ericsson", "HiSilicon", "Huawei", "Nokia"]
    );

    assert!(source_matches("HiSilicon", Some("Huawei, HiSilicon")));
    assert!(source_matches("huawei", Some("Huawei, HiSilicon")));
    assert!(!source_matches("Nokia", Some("Huawei, HiSilicon")));
    assert!(!source_matches("Huawei", None));
    assert!(!source_matches("   ", Some("Huawei")));
}

#[test]
fn agenda_helpers_match_legacy_agenda_filter_tests() {
    let mut tenth = node("S3-264310");
    tenth.agenda_item = Some("5.1.10".to_owned());
    tenth.topic = Some("Tenth".to_owned());
    let mut second = node("S3-264311");
    second.agenda_item = Some("5.1.2".to_owned());
    second.topic = Some("Second".to_owned());
    let mut first = node("S3-264312");
    first.agenda_item = Some("5.1.1".to_owned());
    first.topic = Some("First".to_owned());
    let mut twentieth = node("S3-264313");
    twentieth.agenda_item = Some("5.1.20".to_owned());
    twentieth.topic = Some("Twentieth".to_owned());
    let mut third = node("S3-264314");
    third.agenda_item = Some("5.1.3".to_owned());
    third.topic = Some("Third".to_owned());

    let options = agenda_filter_options(&[tenth, second, first, twentieth, third]);
    assert_eq!(
        options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5.1.1", "5.1.2", "5.1.3", "5.1.10", "5.1.20"]
    );

    let mut spaced = node("S3-264320");
    spaced.agenda_item = Some("5.1.2".to_owned());
    spaced.topic = Some("  Security   and privacy  ".to_owned());
    let mut empty_topic = node("S3-264321");
    empty_topic.agenda_item = Some("5.1.3".to_owned());
    empty_topic.topic = Some(String::new());
    assert_eq!(
        agenda_filter_options(&[spaced, empty_topic]),
        vec![
            glue_meetings::lineage::filter::FilterOption {
                value: "5.1.2".to_owned(),
                label: "5.1.2 — Security and privacy".to_owned(),
            },
            glue_meetings::lineage::filter::FilterOption {
                value: "5.1.3".to_owned(),
                label: "5.1.3".to_owned(),
            },
        ]
    );

    let mut duplicate_empty = node("S3-264330");
    duplicate_empty.agenda_item = Some("5.1.2".to_owned());
    duplicate_empty.topic = Some(String::new());
    let mut duplicate_topic = node("S3-264331");
    duplicate_topic.agenda_item = Some("5.1.2".to_owned());
    duplicate_topic.topic = Some("Security".to_owned());
    let mut blank = node("S3-264332");
    blank.agenda_item = Some("   ".to_owned());
    blank.topic = Some("Ignored".to_owned());
    let mut none = node("S3-264333");
    none.topic = Some("Ignored".to_owned());
    let options = agenda_filter_options(&[duplicate_empty, duplicate_topic, blank, none]);
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].value, "5.1.2");
    assert_eq!(options[0].label, "5.1.2 — Security");

    assert_eq!(
        agenda_topic_label("5.1.2", Some("  Security   and privacy  ")),
        "5.1.2 — Security and privacy"
    );
    assert_eq!(agenda_topic_label("5.1.2", None), "5.1.2");
    assert_eq!(agenda_topic_label("5.1.2", Some("   ")), "5.1.2");
    assert!(agenda_sort_key("5.1.2") < agenda_sort_key("5.1.10"));
    assert_eq!(compare_agenda("5.1.2", "5.1.02"), std::cmp::Ordering::Equal);
    assert_eq!(
        compare_agenda("5.1.10", "5.1.2"),
        std::cmp::Ordering::Greater
    );
}

#[test]
fn filter_options_exclude_drafts_and_sort_all_lists() {
    let mut first = node("S3-264310");
    first.agenda_item = Some("5.1.10".to_owned());
    first.topic = Some("Tenth".to_owned());
    first.tdoc_type = Some("CR".to_owned());
    first.decision = Some("revised".to_owned());
    first.source = Some("Huawei, HiSilicon".to_owned());
    let mut second = node("S3-264311");
    second.agenda_item = Some("5.1.2".to_owned());
    second.topic = Some("Second".to_owned());
    second.tdoc_type = Some("LS in".to_owned());
    second.decision = Some("agreed".to_owned());
    second.source = Some("Nokia".to_owned());
    let mut third = node("S3-264312");
    third.agenda_item = Some("5.1.2".to_owned());
    third.tdoc_type = Some("CR".to_owned());
    third.decision = Some("revised".to_owned());
    third.source = Some("HUAWEI".to_owned());
    let mut draft = draft_node("draft:1", "S3-264310", 1);
    draft.agenda_item = Some("9.9".to_owned());
    draft.tdoc_type = Some("working draft".to_owned());
    draft.decision = Some("present".to_owned());
    draft.source = Some("Draft Corp".to_owned());

    let options = filter_options(&[first, second, third, draft]);
    assert_eq!(
        options
            .agendas
            .iter()
            .map(|option| option.label.as_str())
            .collect::<Vec<_>>(),
        vec!["5.1.2 — Second", "5.1.10 — Tenth"]
    );
    assert_eq!(
        options
            .types
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["CR", "LS in"]
    );
    assert_eq!(
        options
            .states
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["agreed", "revised"]
    );
    assert_eq!(
        options
            .sources
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["HiSilicon", "Huawei", "Nokia"]
    );
}

#[test]
fn filter_matches_uses_or_within_lists_and_and_across_lists_case_insensitively() {
    let mut tdoc = node("S3-264202");
    tdoc.agenda_item = Some("5.1.2".to_owned());
    tdoc.tdoc_type = Some("CR".to_owned());
    tdoc.decision = Some("agreed".to_owned());
    tdoc.source = Some("Huawei, HiSilicon".to_owned());

    let context = FilterContext::default();
    assert!(filter_matches(&tdoc, &LineageFilters::default(), &context));

    let mut filters = LineageFilters {
        agenda: vec!["5.1.10".to_owned(), "5.1.2".to_owned()],
        r#type: vec!["cr".to_owned()],
        state: vec!["AGREED".to_owned()],
        source: vec!["hisilicon".to_owned()],
        ..LineageFilters::default()
    };
    assert!(filter_matches(&tdoc, &filters, &context));

    filters.agenda = vec!["5.1.10".to_owned()];
    assert!(!filter_matches(&tdoc, &filters, &context));
    filters.agenda = vec!["5.1.2".to_owned()];

    filters.r#type = vec!["LS in".to_owned()];
    assert!(!filter_matches(&tdoc, &filters, &context));
    filters.r#type = vec!["CR".to_owned()];

    filters.state = vec!["revised".to_owned()];
    assert!(!filter_matches(&tdoc, &filters, &context));
    filters.state = vec!["agreed".to_owned()];

    filters.source = vec!["Nokia".to_owned()];
    assert!(!filter_matches(&tdoc, &filters, &context));
    filters.source = vec!["Nokia".to_owned(), "HiSilicon".to_owned()];
    assert!(filter_matches(&tdoc, &filters, &context));

    let mut case_agenda = tdoc.clone();
    case_agenda.agenda_item = Some("5.1.A".to_owned());
    filters.agenda = vec!["5.1.a".to_owned()];
    assert!(filter_matches(&case_agenda, &filters, &context));

    let tracked_filters = LineageFilters {
        tracked: true,
        ..LineageFilters::default()
    };
    assert!(!filter_matches(&tdoc, &tracked_filters, &context));
    let mut tracked = tdoc.clone();
    tracked.is_tracked = true;
    assert!(filter_matches(&tracked, &tracked_filters, &context));
    let context = FilterContext {
        html_connected: Default::default(),
        tracked_connected: Some(["S3-264202".to_owned()].into_iter().collect()),
    };
    assert!(filter_matches(&tdoc, &tracked_filters, &context));
}

#[test]
fn hidden_by_controls_matches_legacy_state_and_visibility_rules() {
    let html_connected: std::collections::BTreeSet<String> =
        ["S3-264230".to_owned()].into_iter().collect();
    let mut hidden = node("S3-264221");
    hidden.is_hidden = true;
    let default = LineageFilters::default();
    assert!(hidden_by_controls(&hidden, &default, &html_connected));
    let mut show_hidden = default.clone();
    show_hidden.show_hidden = true;
    assert!(!hidden_by_controls(&hidden, &show_hidden, &html_connected));

    let mut unknown = node("S3-264232");
    unknown.decision = Some("revised".to_owned());
    unknown.state_source = Some("filename".to_owned());
    let mut hide_unknown = default.clone();
    hide_unknown.hide_unknown = true;
    assert!(hidden_by_controls(&unknown, &hide_unknown, &html_connected));
    let mut known = node("S3-264230");
    known.decision = Some("revised".to_owned());
    assert!(!hidden_by_controls(&known, &hide_unknown, &html_connected));

    let mut hide_withdrawn = default.clone();
    hide_withdrawn.hide_withdrawn = true;
    for decision in ["withdrawn", "rejected", " WITHDRAWN "] {
        let mut candidate = node("S3-264210");
        candidate.decision = Some(decision.to_owned());
        assert!(hidden_by_controls(
            &candidate,
            &hide_withdrawn,
            &html_connected
        ));
    }
    let mut agreed = node("S3-264214");
    agreed.decision = Some("agreed".to_owned());
    assert!(!hidden_by_controls(
        &agreed,
        &hide_withdrawn,
        &html_connected
    ));

    let mut hide_not_treated = default.clone();
    hide_not_treated.hide_not_treated = true;
    for decision in ["not treated", "not-treated", "reserved", " Not Treated "] {
        let mut candidate = node("S3-264212");
        candidate.decision = Some(decision.to_owned());
        assert!(hidden_by_controls(
            &candidate,
            &hide_not_treated,
            &html_connected
        ));
    }
    assert!(!hidden_by_controls(
        &agreed,
        &hide_not_treated,
        &html_connected
    ));

    let filters = LineageFilters {
        hide_withdrawn: true,
        hide_not_treated: true,
        hide_unknown: true,
        ..LineageFilters::default()
    };
    let lineage = LineageResponse {
        nodes: vec![
            hidden.clone(),
            unknown.clone(),
            known.clone(),
            agreed.clone(),
        ],
        edges: Vec::new(),
    };
    let hidden_set = hidden_ids(&lineage, &filters);
    assert_eq!(
        hidden_set,
        ["S3-264221", "S3-264232"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
}

#[test]
fn html_connected_ids_walks_undirected_component_from_html_nodes() {
    let mut html = node("S3-264230");
    html.state_source = Some("html".to_owned());
    let mut linked = node("S3-264231");
    linked.state_source = Some("filename".to_owned());
    let mut second_hop = node("S3-264233");
    second_hop.state_source = Some("excel".to_owned());
    let mut unknown = node("S3-264232");
    unknown.state_source = Some("filename".to_owned());
    let draft = draft_node("draft:9", "S3-264230", 9);
    let mut has_draft = edge("S3-264230", "draft:9", "has_draft");
    has_draft.emails.clear();

    let lineage = LineageResponse {
        nodes: vec![html, linked, second_hop, unknown, draft],
        edges: vec![
            edge("S3-264231", "S3-264230", "revision_of"),
            edge("S3-264231", "S3-264233", "based_on"),
            has_draft,
        ],
    };
    let connected = html_connected_ids(&lineage);
    assert_eq!(
        connected,
        ["S3-264230", "S3-264231", "S3-264233", "draft:9"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    assert!(!connected.contains("S3-264232"));
    assert!(html_connected_ids(&LineageResponse::default()).is_empty());
}

#[test]
fn tracked_connected_ids_is_tracked_plus_direct_neighbours_only() {
    let mut tracked = node("S3-264240");
    tracked.is_tracked = true;
    let neighbour = node("S3-264241");
    let second_hop = node("S3-264242");
    let isolated = node("S3-264243");
    let mut draft_neighbour = draft_node("draft:1", "S3-264240", 1);
    draft_neighbour.is_tracked = true;
    let mut draft_seed = draft_node("draft:2", "S3-264240", 2);
    draft_seed.is_tracked = true;

    let lineage = LineageResponse {
        nodes: vec![
            tracked,
            neighbour,
            second_hop,
            isolated,
            draft_neighbour,
            draft_seed,
        ],
        edges: vec![
            edge("S3-264240", "S3-264241", "revision_of"),
            edge("S3-264241", "S3-264242", "revision_of"),
            edge("S3-264240", "draft:1", "has_draft"),
        ],
    };
    let connected = tracked_connected_ids(&lineage);
    assert_eq!(
        connected,
        ["S3-264240", "S3-264241", "draft:1"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    assert!(!connected.contains("S3-264242"));
    assert!(!connected.contains("S3-264243"));
    assert!(!connected.contains("draft:2"));
}

#[test]
fn filter_lineage_replays_legacy_state_tracked_and_display_control_cases() {
    let lineage = fixture_lineage();

    let state_filter = LineageFilters {
        state: vec!["agreed".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &state_filter);
    assert_eq!(node_ids(&filtered), vec!["S3-264203"]);
    assert!(filtered.edges.is_empty());

    let base = node("S3-264202");
    let mut tracked = base.clone();
    tracked.tdoc_number = "S3-264240".to_owned();
    tracked.title = Some("Tracked CR".to_owned());
    tracked.decision = Some("revised".to_owned());
    tracked.is_tracked = true;
    let mut neighbour = base.clone();
    neighbour.tdoc_number = "S3-264241".to_owned();
    neighbour.title = Some("Neighbour CR".to_owned());
    neighbour.decision = Some("revised".to_owned());
    let mut isolated = base;
    isolated.tdoc_number = "S3-264242".to_owned();
    isolated.title = Some("Isolated CR".to_owned());
    isolated.decision = Some("revised".to_owned());
    let lineage = LineageResponse {
        nodes: vec![tracked, neighbour, isolated],
        edges: vec![edge("S3-264240", "S3-264241", "revision_of")],
    };
    let filters = LineageFilters {
        tracked: true,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264240", "S3-264241"]);
    assert_eq!(filtered.edges.len(), 1);

    let nodes = [
        ("S3-264210", "Withdrawn CR", "withdrawn"),
        ("S3-264211", "Rejected CR", "rejected"),
        ("S3-264212", "Untreated CR", "not treated"),
        ("S3-264213", "Reserved CR", "reserved"),
        ("S3-264214", "Agreed CR", "agreed"),
    ]
    .into_iter()
    .map(|(id, title, decision)| {
        let mut node = node(id);
        node.title = Some(title.to_owned());
        node.decision = Some(decision.to_owned());
        node
    })
    .collect();
    let lineage = LineageResponse {
        nodes,
        edges: Vec::new(),
    };
    let filters = LineageFilters {
        hide_withdrawn: true,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(
        node_ids(&filtered),
        vec!["S3-264212", "S3-264213", "S3-264214"]
    );
    let filters = LineageFilters {
        hide_withdrawn: true,
        hide_not_treated: true,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264214"]);
}

#[test]
fn filter_lineage_hidden_unknown_and_source_controls_match_legacy() {
    let mut visible = node("S3-264220");
    visible.title = Some("Visible CR".to_owned());
    visible.decision = Some("agreed".to_owned());
    let mut hidden = node("S3-264221");
    hidden.title = Some("Hidden CR".to_owned());
    hidden.decision = Some("agreed".to_owned());
    hidden.is_hidden = true;
    let lineage = LineageResponse {
        nodes: vec![visible, hidden],
        edges: Vec::new(),
    };
    let filtered = filter_lineage(&lineage, &LineageFilters::default());
    assert_eq!(node_ids(&filtered), vec!["S3-264220"]);
    let show_hidden = LineageFilters {
        show_hidden: true,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &show_hidden);
    assert_eq!(node_ids(&filtered), vec!["S3-264220", "S3-264221"]);
    assert_eq!(filtered, lineage);

    let mut html = node("S3-264230");
    html.title = Some("HTML CR".to_owned());
    html.decision = Some("agreed".to_owned());
    let mut linked = node("S3-264231");
    linked.title = Some("Linked CR".to_owned());
    linked.decision = Some("revised".to_owned());
    linked.state_source = Some("filename".to_owned());
    let mut unknown = node("S3-264232");
    unknown.title = Some("Unknown CR".to_owned());
    unknown.decision = Some("revised".to_owned());
    unknown.state_source = Some("filename".to_owned());
    let mut draft = draft_node("draft:9", "S3-264230", 9);
    draft.title = Some("draft S3-264230-r1.docx".to_owned());
    let lineage = LineageResponse {
        nodes: vec![html, linked, unknown, draft],
        edges: vec![
            edge("S3-264231", "S3-264230", "revision_of"),
            edge("S3-264230", "draft:9", "has_draft"),
        ],
    };
    let filters = LineageFilters {
        hide_unknown: true,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(
        node_ids(&filtered),
        vec!["S3-264230", "S3-264231", "draft:9"]
    );
    assert_eq!(filtered.edges.len(), 2);

    let mut combined = node("S3-264250");
    combined.title = Some("Combined source CR".to_owned());
    combined.source = Some("Huawei, HiSilicon".to_owned());
    let mut nokia = node("S3-264251");
    nokia.title = Some("Nokia CR".to_owned());
    nokia.source = Some("Nokia".to_owned());
    let lineage = LineageResponse {
        nodes: vec![combined, nokia],
        edges: Vec::new(),
    };
    let filters = LineageFilters {
        source: vec!["HiSilicon".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264250"]);
    let filters = LineageFilters {
        source: vec!["hisilicon".to_owned(), "Nokia".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264250", "S3-264251"]);
    let filters = LineageFilters {
        source: vec!["Nokia".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264251"]);
}

#[test]
fn filter_lineage_multi_select_and_case_insensitive_combinations() {
    let mut first = node("S3-264260");
    first.agenda_item = Some("5.1.2".to_owned());
    first.tdoc_type = Some("CR".to_owned());
    first.decision = Some("agreed".to_owned());
    first.source = Some("Huawei, HiSilicon".to_owned());
    let mut second = node("S3-264261");
    second.agenda_item = Some("5.1.10".to_owned());
    second.tdoc_type = Some("LS in".to_owned());
    second.decision = Some("revised".to_owned());
    second.source = Some("Nokia".to_owned());
    let mut third = node("S3-264262");
    third.agenda_item = Some("5.1.2".to_owned());
    third.tdoc_type = Some("CR".to_owned());
    third.decision = Some("withdrawn".to_owned());
    third.source = Some("Huawei".to_owned());
    let lineage = LineageResponse {
        nodes: vec![first, second, third],
        edges: vec![
            edge("S3-264260", "S3-264262", "revision_of"),
            edge("S3-264260", "S3-264261", "based_on"),
        ],
    };
    let filters = LineageFilters {
        agenda: vec!["5.1.2".to_owned()],
        r#type: vec!["cr".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264260", "S3-264262"]);
    assert_eq!(filtered.edges.len(), 1);

    let filters = LineageFilters {
        agenda: vec!["5.1.2".to_owned()],
        r#type: vec!["cr".to_owned()],
        state: vec!["agreed".to_owned(), "withdrawn".to_owned()],
        source: vec!["huawei".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264260", "S3-264262"]);
    let filters = LineageFilters {
        agenda: vec!["5.1.2".to_owned()],
        r#type: vec!["cr".to_owned()],
        state: vec!["agreed".to_owned()],
        source: vec!["huawei".to_owned()],
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(node_ids(&filtered), vec!["S3-264260"]);
    assert!(filtered.edges.is_empty());
}

#[test]
fn draft_visibility_is_separate_from_filter_lineage_detail() {
    let mut original = node("S3-264202");
    original.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    let mut revised = node("S3-264203");
    revised.first_seen_at = Some("2026-10-16T10:10:00.000000Z".to_owned());
    let mut draft = draft_node("draft:1", "S3-264203", 1);
    draft.remote_mtime = Some("2026-10-16T10:03:00.000000Z".to_owned());
    let mut revision = edge("S3-264202", "S3-264203", "revision_of");
    revision.emails = vec![mail(1, Some("2026-10-16T10:05:00.000000Z"), "")];
    let lineage = LineageResponse {
        nodes: vec![original, revised, draft],
        edges: vec![revision, edge("S3-264203", "draft:1", "has_draft")],
    };

    let filters = LineageFilters {
        include_ephemeral: false,
        ..LineageFilters::default()
    };
    let filtered = filter_lineage(&lineage, &filters);
    assert_eq!(
        node_ids(&filtered),
        vec!["S3-264202", "S3-264203", "draft:1"]
    );
    assert_eq!(filtered.edges.len(), 2);

    let hidden_drafts = visible_lineage(&lineage, &filters);
    assert_eq!(node_ids(&hidden_drafts), vec!["S3-264202", "S3-264203"]);
    assert_eq!(hidden_drafts.edges.len(), 1);
    assert_eq!(hidden_drafts.edges[0].kind, "revision_of");
    assert_eq!(hidden_drafts.edges[0].emails.len(), 1);

    let filters = LineageFilters {
        include_ephemeral: true,
        ..LineageFilters::default()
    };
    let visible = visible_lineage(&lineage, &filters);
    assert_eq!(
        node_ids(&visible),
        vec!["S3-264202", "S3-264203", "draft:1"]
    );
    assert_eq!(visible.edges.len(), 2);
    let before = visible
        .edges
        .iter()
        .find(|edge| edge.source == "S3-264202" && edge.target == "draft:1")
        .expect("first segment");
    assert_eq!(before.kind, "revision_of");
    assert!(before.emails.is_empty());
    let after = visible
        .edges
        .iter()
        .find(|edge| edge.source == "draft:1" && edge.target == "S3-264203")
        .expect("last segment");
    assert_eq!(after.kind, "revision_of");
    assert_eq!(after.emails.len(), 1);
}

#[test]
fn chain_drafts_replays_legacy_chain_and_deterministic_output() {
    let base = fixture_lineage();
    let original = base.nodes[0].clone();
    let revised = base.nodes[1].clone();
    let mut draft_one = draft_node("draft:1", "S3-264203", 1);
    draft_one.title = Some("draft S3-264202-r1.docx".to_owned());
    draft_one.remote_mtime = Some("2026-10-16T09:00:00".to_owned());
    let mut draft_two = draft_node("draft:2", "S3-264203", 2);
    draft_two.title = Some("draft S3-264202-r2.docx".to_owned());
    draft_two.remote_mtime = Some("2026-10-16T10:00:00".to_owned());
    let input = LineageResponse {
        nodes: vec![original, draft_one, draft_two, revised],
        edges: vec![
            base.edges[0].clone(),
            edge("S3-264203", "draft:1", "has_draft"),
            edge("S3-264203", "draft:2", "has_draft"),
        ],
    };

    let chained = chain_drafts(&input);
    assert_eq!(chained.nodes, input.nodes);
    assert_eq!(chained.edges.len(), 3);
    assert_eq!(
        (
            chained.edges[0].source.as_str(),
            chained.edges[0].target.as_str(),
            chained.edges[0].kind.as_str()
        ),
        ("S3-264202", "draft:1", "revision_of")
    );
    assert_eq!(chained.edges[0].source_ref.as_deref(), Some("agenda"));
    assert!(chained.edges[0].emails.is_empty());
    assert_eq!(
        (
            chained.edges[1].source.as_str(),
            chained.edges[1].target.as_str(),
            chained.edges[1].kind.as_str()
        ),
        ("draft:1", "draft:2", "has_draft")
    );
    assert_eq!(
        (
            chained.edges[2].source.as_str(),
            chained.edges[2].target.as_str(),
            chained.edges[2].kind.as_str()
        ),
        ("draft:2", "S3-264203", "revision_of")
    );
    assert_eq!(
        chained.edges[2]
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(!chained
        .edges
        .iter()
        .any(|edge| edge.source == "S3-264202" && edge.target == "S3-264203"));

    let again = chain_drafts(&input);
    assert_eq!(chained, again);
    assert_eq!(
        serde_json::to_string(&chained).expect("serialize"),
        serde_json::to_string(&again).expect("serialize again")
    );
    assert_eq!(chain_drafts(&base), base);
}

#[test]
fn chain_drafts_spreads_mails_across_segments_by_timestamp() {
    let mut source = node("S3-264202");
    source.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    let mut target = node("S3-264203");
    target.first_seen_at = Some("2026-10-16T10:10:00.000000Z".to_owned());
    let mut draft_one = draft_node("draft:1", "S3-264203", 1);
    draft_one.title = Some("draft 1".to_owned());
    draft_one.remote_mtime = Some("2026-10-16T10:02:00.000000Z".to_owned());
    let mut draft_two = draft_node("draft:2", "S3-264203", 2);
    draft_two.title = Some("draft 2".to_owned());
    draft_two.remote_mtime = Some("2026-10-16T10:07:00.000000Z".to_owned());
    let mut revision = edge("S3-264202", "S3-264203", "revision_of");
    revision.emails = vec![
        mail(13, Some("2026-10-16T10:09:00.000000Z"), ""),
        mail(11, Some("2026-10-16T10:01:00.000000Z"), ""),
        mail(12, Some("2026-10-16T10:04:00.000000Z"), ""),
    ];
    let chained = chain_drafts(&LineageResponse {
        nodes: vec![source, draft_one, draft_two, target],
        edges: vec![revision],
    });
    let mails_for = |from: &str, to: &str| -> Vec<&str> {
        chained
            .edges
            .iter()
            .find(|edge| edge.source == from && edge.target == to)
            .map(|edge| {
                edge.emails
                    .iter()
                    .map(|mail| mail.subject.as_deref().unwrap_or(""))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(mails_for("S3-264202", "draft:1"), vec!["Mail 11"]);
    assert_eq!(mails_for("draft:1", "draft:2"), vec!["Mail 12"]);
    assert_eq!(mails_for("draft:2", "S3-264203"), vec!["Mail 13"]);
}

#[test]
fn chain_drafts_handles_outgoing_only_and_no_edge_parents() {
    let mut parent = node("S3-264300");
    parent.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    let mut draft = draft_node("draft:1", "S3-264300", 1);
    draft.remote_mtime = Some("2026-10-16T10:02:00.000000Z".to_owned());
    let mut target = node("S3-264301");
    target.first_seen_at = Some("2026-10-16T10:10:00.000000Z".to_owned());
    let mut based = edge("S3-264300", "S3-264301", "based_on");
    based.source_ref = Some("filename".to_owned());
    based.emails = vec![
        mail(3, Some("2026-10-16T10:09:00.000000Z"), ""),
        mail(1, Some("2026-10-16T10:01:00.000000Z"), ""),
        mail(2, Some("2026-10-16T10:04:00.000000Z"), ""),
    ];
    let chained = chain_drafts(&LineageResponse {
        nodes: vec![parent, draft, target],
        edges: vec![based],
    });
    assert_eq!(chained.edges.len(), 2);
    assert_eq!(
        (
            chained.edges[0].source.as_str(),
            chained.edges[0].target.as_str(),
            chained.edges[0].kind.as_str()
        ),
        ("S3-264300", "draft:1", "has_draft")
    );
    assert_eq!(
        chained.edges[0]
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        (
            chained.edges[1].source.as_str(),
            chained.edges[1].target.as_str(),
            chained.edges[1].kind.as_str()
        ),
        ("draft:1", "S3-264301", "based_on")
    );
    assert_eq!(chained.edges[1].source_ref.as_deref(), Some("filename"));
    assert_eq!(
        chained.edges[1]
            .emails
            .iter()
            .map(|mail| mail.id)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );

    let mut only_parent = node("S3-264310");
    only_parent.first_seen_at = Some("2026-10-16T10:00:00.000000Z".to_owned());
    let mut first = draft_node("draft:1", "S3-264310", 1);
    first.remote_mtime = Some("2026-10-16T10:02:00.000000Z".to_owned());
    let mut second = draft_node("draft:2", "S3-264310", 2);
    second.remote_mtime = Some("2026-10-16T10:04:00.000000Z".to_owned());
    let chained = chain_drafts(&LineageResponse {
        nodes: vec![only_parent, first, second],
        edges: Vec::new(),
    });
    assert_eq!(chained.edges.len(), 2);
    assert_eq!(chained.edges[0].source, "S3-264310");
    assert_eq!(chained.edges[0].target, "draft:1");
    assert_eq!(chained.edges[0].kind, "has_draft");
    assert_eq!(chained.edges[1].source, "draft:1");
    assert_eq!(chained.edges[1].target, "draft:2");
    assert_eq!(chained.edges[1].kind, "has_draft");
}

#[test]
fn chain_drafts_sorts_by_time_then_numeric_title_then_artifact_id() {
    let parent = node("S3-264400");
    let mut early = draft_node("draft:1", "S3-264400", 1);
    early.title = Some("draft early".to_owned());
    early.first_seen_at = Some("2026-10-16T09:00:00".to_owned());
    let mut r2 = draft_node("draft:2", "S3-264400", 2);
    r2.title = Some("draft r2".to_owned());
    r2.remote_mtime = Some("2026-10-16T10:00:00".to_owned());
    let mut r10 = draft_node("draft:10", "S3-264400", 10);
    r10.title = Some("draft r10".to_owned());
    r10.remote_mtime = Some("2026-10-16T10:00:00".to_owned());
    let mut tie = draft_node("draft:3", "S3-264400", 3);
    tie.title = Some("draft r2".to_owned());
    tie.remote_mtime = Some("2026-10-16T10:00:00".to_owned());

    let chained = chain_drafts(&LineageResponse {
        nodes: vec![parent, r10, r2, tie, early],
        edges: Vec::new(),
    });
    let chain: Vec<(&str, &str)> = chained
        .edges
        .iter()
        .map(|edge| (edge.source.as_str(), edge.target.as_str()))
        .collect();
    assert_eq!(
        chain,
        vec![
            ("S3-264400", "draft:1"),
            ("draft:1", "draft:2"),
            ("draft:2", "draft:3"),
            ("draft:3", "draft:10"),
        ]
    );
}

#[test]
fn distribute_mails_bucket_and_fallback_rules_match_legacy() {
    let moments = vec![
        "2026-10-16T10:00:00.000000Z".to_owned(),
        "2026-10-16T10:02:00.000000Z".to_owned(),
        "2026-10-16T10:07:00.000000Z".to_owned(),
        "2026-10-16T10:10:00.000000Z".to_owned(),
    ];
    let mails = vec![
        mail(1, Some("2026-10-16T10:01:00.000000Z"), ""),
        mail(2, Some("2026-10-16T10:04:00.000000Z"), ""),
        mail(3, Some("2026-10-16T10:09:00.000000Z"), ""),
        mail(4, Some("2026-10-16T10:11:00.000000Z"), ""),
    ];
    let buckets = distribute_mails(&mails, &moments);
    assert_eq!(
        buckets
            .iter()
            .map(|bucket| bucket.iter().map(|mail| mail.id).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        vec![vec![1], vec![2], vec![3, 4]]
    );

    let fallback_moments = vec![
        "2026-10-16T10:00:00.000000Z".to_owned(),
        "".to_owned(),
        "2026-10-16T10:10:00.000000Z".to_owned(),
    ];
    let fallback_mails = vec![mail(5, Some("2026-10-16T10:20:00.000000Z"), "")];
    let buckets = distribute_mails(&fallback_mails, &fallback_moments);
    assert_eq!(
        buckets
            .iter()
            .map(|bucket| bucket.iter().map(|mail| mail.id).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        vec![vec![], vec![5]]
    );

    let ingested_fallback = mail(6, None, "2026-10-16T10:03:00.000000Z");
    let buckets = distribute_mails(&[ingested_fallback], &moments);
    assert_eq!(buckets[1].len(), 1);
    assert_eq!(buckets[1][0].id, 6);

    let empty_date = mail(7, Some(""), "2026-10-16T10:03:00.000000Z");
    let buckets = distribute_mails(&[empty_date], &moments);
    assert_eq!(buckets[0].len(), 1);
    assert_eq!(buckets[0][0].id, 7);
    assert!(distribute_mails(&mails, &[]).is_empty());
}
