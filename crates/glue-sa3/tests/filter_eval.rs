//! S5-06 tests: SA3 filter evaluator over TDoc rows and filter-options helpers.

use glue_sa3::filter::{
    apply_filter, apply_legacy_filter, evaluate_filter_plan, evaluate_legacy_filter,
    filter_options_from_index, filter_options_from_rows, filter_options_json, filter_options_value,
    parse_legacy_filter, parse_simple_filters, BooleanFilter, BooleanFilterPlan, Field,
    FilterBuilder, FilterOptions, FilterPath, FilterPlan, SimpleFilterPlan, SimpleFilters,
    TITLE_FILTER_HINT,
};
use glue_sa3::index::{FilterOptions as IndexFilterOptions, MeetingIndex};
use glue_sa3::model::Sa3Tdoc;
use serde_json::json;

fn sample_rows() -> Vec<Sa3Tdoc> {
    vec![
        Sa3Tdoc {
            tdoc: "S3-250001".to_owned(),
            agenda_item: "6.1".to_owned(),
            agenda_description: "Security Assurance".to_owned(),
            spec: "33.501".to_owned(),
            title: "SCAS security test".to_owned(),
            source: "Nokia".to_owned(),
            doc_type: "CR".to_owned(),
            release: "Rel-18".to_owned(),
            current_version: "1".to_owned(),
            related_wis: "WI1".to_owned(),
            tdoc_status: "Agreed".to_owned(),
            ..Sa3Tdoc::default()
        },
        Sa3Tdoc {
            tdoc: "S3-250002".to_owned(),
            agenda_item: "7.2".to_owned(),
            agenda_description: "Post Quantum".to_owned(),
            spec: "33.128".to_owned(),
            title: "Femto architecture".to_owned(),
            source: "BSI, Ericsson".to_owned(),
            doc_type: "LS".to_owned(),
            release: "Rel-19".to_owned(),
            current_version: "1".to_owned(),
            related_wis: "WI2".to_owned(),
            tdoc_status: "Revised".to_owned(),
            ..Sa3Tdoc::default()
        },
        Sa3Tdoc {
            tdoc: "S3-250003".to_owned(),
            agenda_item: "6.1".to_owned(),
            agenda_description: "Machine Learning".to_owned(),
            spec: "33.501".to_owned(),
            title: "Security R&D notes".to_owned(),
            source: "Huawei".to_owned(),
            doc_type: "CR".to_owned(),
            release: "Rel-18".to_owned(),
            current_version: "1".to_owned(),
            related_wis: "WI1,WI3".to_owned(),
            tdoc_status: "Agreed".to_owned(),
            ..Sa3Tdoc::default()
        },
        Sa3Tdoc {
            tdoc: "S3-250004".to_owned(),
            agenda_item: " 7.2 ".to_owned(),
            agenda_description: "Network Slicing".to_owned(),
            spec: "24.501".to_owned(),
            title: "TS 32.328 test".to_owned(),
            source: "Nokia".to_owned(),
            doc_type: "report".to_owned(),
            release: "Rel-17".to_owned(),
            current_version: "1".to_owned(),
            related_wis: "WI4".to_owned(),
            tdoc_status: "withdrawn".to_owned(),
            ..Sa3Tdoc::default()
        },
    ]
}

fn filtered_ids(rows: &[Sa3Tdoc], raw: &str) -> Vec<String> {
    apply_legacy_filter(rows, raw)
        .into_iter()
        .map(|row| row.tdoc)
        .collect()
}

fn ids(expected: &[&str]) -> Vec<String> {
    expected.iter().map(|id| (*id).to_owned()).collect()
}

fn and_plan(raw: &str) -> FilterPlan {
    FilterPlan::Simple(SimpleFilterPlan {
        filters: parse_simple_filters(raw).expect("simple filters tokenize"),
        tokenization_failed: true,
        tokenization_error: Some("forced legacy AND fallback".to_owned()),
    })
}

#[test]
fn identity_and_empty_filter_plans_return_all_rows_in_order() {
    let rows = sample_rows();
    let all: Vec<String> = rows.iter().map(|row| row.tdoc.clone()).collect();

    for raw in ["", "   ", "\t\n"] {
        let result = evaluate_legacy_filter(&rows, raw);
        assert_eq!(result.path, FilterPath::Identity, "raw={raw:?}");
        assert_eq!(result.indices, vec![0, 1, 2, 3]);
        assert_eq!(filtered_ids(&rows, raw), all);
    }

    // Empty plans on every path leave rows unchanged.
    for plan in [
        FilterPlan::Identity,
        FilterPlan::Simple(SimpleFilterPlan {
            filters: SimpleFilters::default(),
            tokenization_failed: false,
            tokenization_error: None,
        }),
        FilterPlan::Simple(SimpleFilterPlan {
            filters: SimpleFilters::default(),
            tokenization_failed: true,
            tokenization_error: Some("No closing quotation".to_owned()),
        }),
        FilterPlan::Boolean(BooleanFilterPlan {
            expression: Some(BooleanFilter::default()),
            parse_error: None,
            simple_fallback: SimpleFilterPlan {
                filters: SimpleFilters::default(),
                tokenization_failed: false,
                tokenization_error: None,
            },
        }),
    ] {
        let result = evaluate_filter_plan(&rows, &plan);
        assert_eq!(result.indices, vec![0, 1, 2, 3], "plan={plan:?}");
        assert_eq!(apply_filter(&rows, &plan).len(), 4);
    }

    // Empty input stays empty for all paths.
    let empty: Vec<Sa3Tdoc> = Vec::new();
    assert!(evaluate_legacy_filter(&empty, "").indices.is_empty());
    assert!(apply_legacy_filter(&empty, "title=anything").is_empty());
    assert!(apply_legacy_filter(&empty, "title=x & source=y").is_empty());
    assert!(evaluate_filter_plan(&empty, &and_plan("title=x"))
        .indices
        .is_empty());

    // Builder-produced empty expression is identity.
    let builder = FilterBuilder::new().build();
    let plan = FilterPlan::Boolean(BooleanFilterPlan {
        expression: Some(builder),
        parse_error: None,
        simple_fallback: SimpleFilterPlan {
            filters: SimpleFilters::default(),
            tokenization_failed: false,
            tokenization_error: None,
        },
    });
    assert_eq!(
        apply_filter(&rows, &plan)
            .into_iter()
            .map(|row| row.tdoc)
            .collect::<Vec<_>>(),
        all
    );
}

#[test]
fn boolean_path_table_with_negation_operators_and_regexes() {
    let rows = sample_rows();
    let cases: &[(&str, &[&str], Option<FilterPath>)] = &[
        // Case-insensitive regex contains, raw keyword as regex.
        (
            "title=SCAS & source=Nokia",
            &["S3-250001"],
            Some(FilterPath::Boolean),
        ),
        ("title=scas & source=NOKIA", &["S3-250001"], None),
        // Left-to-right with no operator precedence:
        // title=security & source=nokia | type=X  == ((title & source) | type)
        // versus
        // title=security | source=nokia & type=X  == ((title | source) & type)
        (
            "title=security & source=nokia | type=X",
            &["S3-250001"],
            None,
        ),
        ("title=security | source=nokia & type=X", &[], None),
        // Negation applies to its condition; conditions combine left-to-right.
        ("~title=security", &["S3-250002", "S3-250004"], None),
        ("~title=security & source=nokia", &["S3-250004"], None),
        ("agenda=6.1 & ~source=Huawei", &["S3-250001"], None),
        (
            "agenda=6.1 & ~source=Huawei | title=architecture",
            &["S3-250001", "S3-250002"],
            None,
        ),
        // Comma values OR together inside one condition.
        (
            "title=Security,architecture & ~type=Nope",
            &["S3-250001", "S3-250002", "S3-250003"],
            None,
        ),
        (
            "source=Nokia,Ericsson & ~type=Nope",
            &["S3-250001", "S3-250002", "S3-250004"],
            None,
        ),
        // Boolean agenda is exact after trimming both row and keyword.
        ("agenda=6.1 & ~type=Nope", &["S3-250001", "S3-250003"], None),
        (
            "agenda=6.1,7.2 & ~type=Nope",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
            None,
        ),
        ("agenda= 6.1  & source=Nokia", &["S3-250001"], None),
        // Empty agenda value list is all-false; negated is all-true.
        ("agenda= & source=Nokia", &[], None),
        ("~agenda= & source=Nokia", &["S3-250001", "S3-250004"], None),
        // Other fields default to regex .* semantics in the boolean path.
        (
            "title=\".*\" & ~title=security",
            &["S3-250002", "S3-250004"],
            None,
        ),
        ("title=\"TS 3[23].*\" & source=Nokia", &["S3-250004"], None),
        // Raw column names resolve when they match a typed workbook column,
        // and still use regex contains (not lowercase `agenda` exact match).
        ("Title=security & source=Nokia", &["S3-250001"], None),
        ("Agenda item=6.1 & source=Huawei", &["S3-250003"], None),
        // Trailing operator ignored; leading operator pairs positionally.
        (
            "title=SCAS & source=Nokia &",
            &["S3-250001"],
            Some(FilterPath::Boolean),
        ),
        (
            "| title=SCAS & source=Nokia",
            &["S3-250001", "S3-250004"],
            None,
        ),
        // Stray/trailing ~ does not clear or apply beyond its condition.
        ("title=security & ~", &["S3-250001", "S3-250003"], None),
        // Naive operator spacing also splits a quoted `|`, leaving spaces
        // inside each alternation branch (`Femto ` / ` SCAS`).
        ("title=\"Femto|SCAS\" & source=Nokia", &[], None),
    ];

    for (raw, expected, path) in cases {
        let result = evaluate_legacy_filter(&rows, raw);
        assert_eq!(
            result.indices,
            expected
                .iter()
                .map(|id| {
                    rows.iter()
                        .position(|row| row.tdoc == *id)
                        .expect("expected id exists")
                })
                .collect::<Vec<_>>(),
            "raw={raw:?}"
        );
        assert_eq!(filtered_ids(&rows, raw), ids(expected), "raw={raw:?}");
        if let Some(path) = path {
            assert_eq!(result.path, *path, "raw={raw:?}");
        }
    }
}

#[test]
fn boolean_errors_and_fallback_chain_match_legacy() {
    let rows = sample_rows();

    // Invalid regex: boolean evaluation raises -> simple fallback over raw text.
    // In simple mode title=[ is an escaped literal (no title contains '['),
    // while source=Nokia remains an OR-retained term.
    let result = evaluate_legacy_filter(&rows, "title=[ & source=Nokia");
    assert_eq!(result.indices, vec![0, 3]);
    assert_eq!(result.path, FilterPath::SimpleOr);

    // Unknown field (not a typed raw column) -> fallback simple ignores it.
    let result = evaluate_legacy_filter(&rows, "foo=bar | title=security");
    assert_eq!(result.indices, vec![0, 2]);
    assert_eq!(result.path, FilterPath::SimpleOr);

    // Empty non-agenda keyword list -> legacy IndexError -> simple fallback.
    let result = evaluate_legacy_filter(&rows, "title= & source=Nokia");
    assert_eq!(result.indices, vec![0, 3]);
    assert_eq!(result.path, FilterPath::SimpleOr);

    // Boolean parse failure (token without '=') -> simple fallback.
    let result = evaluate_legacy_filter(&rows, "title=security & bogus");
    assert_eq!(result.indices, vec![0, 2]);
    assert_eq!(result.path, FilterPath::SimpleOr);

    // Parse failure with a second retained field: simple OR semantics.
    let result = evaluate_legacy_filter(&rows, "title=x & bogus & source=Nokia");
    assert_eq!(result.indices, vec![0, 3]);
    assert_eq!(result.path, FilterPath::SimpleOr);

    // Boolean parse failure where simple shlex also fails -> AND with {} = all rows.
    let result = evaluate_legacy_filter(&rows, "title=security & \"unclosed");
    assert_eq!(result.indices, vec![0, 1, 2, 3]);
    assert_eq!(result.path, FilterPath::SimpleAndFallback);

    // Simple path tokenization failure (no boolean chars in input) -> all rows.
    let result = evaluate_legacy_filter(&rows, "title=\"unclosed");
    assert_eq!(result.indices, vec![0, 1, 2, 3]);
    assert_eq!(result.path, FilterPath::SimpleAndFallback);

    // A condition beyond the effective operator prefix still raises during
    // eager condition construction and triggers fallback.
    let expression = BooleanFilter {
        conditions: vec![
            glue_sa3::filter::Condition {
                field: Field::Title,
                values: vec!["section".to_owned()],
                negated: false,
            },
            glue_sa3::filter::Condition {
                field: Field::Title,
                values: vec!["[".to_owned()],
                negated: false,
            },
        ],
        operators: vec![],
    };
    let plan = FilterPlan::Boolean(BooleanFilterPlan {
        expression: Some(expression),
        parse_error: None,
        simple_fallback: SimpleFilterPlan {
            filters: SimpleFilters {
                title: Some("security".to_owned()),
                ..SimpleFilters::default()
            },
            tokenization_failed: false,
            tokenization_error: None,
        },
    });
    let result = evaluate_filter_plan(&rows, &plan);
    assert_eq!(result.indices, vec![0, 2]);
    assert_eq!(result.path, FilterPath::SimpleOr);
}

#[test]
fn simple_or_path_quirk_table() {
    let rows = sample_rows();
    let cases: &[(&str, &[&str])] = &[
        // Retained: title, source, agenda_desc, agenda.
        ("title=SCAS", &["S3-250001"]),
        ("title=scas", &["S3-250001"]),
        (
            "title=Security,architecture",
            &["S3-250001", "S3-250002", "S3-250003"],
        ),
        // Regex metacharacters are literals in the simple path.
        ("title=.*", &[]),
        ("title=TS 3[23].*", &["S3-250004"]),
        // Ignored fields are parsed but do not constrain OR results.
        (
            "spec=99.999 status=Nope title=security",
            &["S3-250001", "S3-250003"],
        ),
        (
            "spec=33.501 release=Rel-18 type=CR wi=WI1",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
        // OR across retained fields.
        ("title=security source=Huawei", &["S3-250001", "S3-250003"]),
        // Simple agenda is exact, case-sensitive and does not trim row cells.
        ("agenda=7.2 source=Huawei", &["S3-250002", "S3-250003"]),
        ("agenda= 7.2 ", &[]),
        // Quoted simple values split on commas / trim around parse_keywords.
        ("agenda_desc=\"Post Quantum\"", &["S3-250002"]),
        (
            "source=\"Nokia,Ericsson\"",
            &["S3-250001", "S3-250002", "S3-250004"],
        ),
        // Empty raw strings are falsy/skipped; quote-empty tag collapses into
        // an empty regex alternative that matches every non-empty cell.
        (
            "title=",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
        (
            "title=,",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
        (
            "source=",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
        // agenda= -> list [""] is truthy but matches no non-empty agenda cell.
        ("agenda=", &[]),
        // source=Nokia, with trailing comma -> list ["Nokia", ""] -> empty
        // regex alternative matches every non-empty source cell.
        (
            "source=Nokia,",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
        // A token without '=' is ignored; unknown keys are ignored.
        ("title=security standalone", &["S3-250001", "S3-250003"]),
        ("foo=bar title=security", &["S3-250001", "S3-250003"]),
    ];

    for (raw, expected) in cases {
        let result = evaluate_legacy_filter(&rows, raw);
        assert_eq!(
            result.path,
            FilterPath::SimpleOr,
            "raw={raw:?} should stay on simple OR path"
        );
        assert_eq!(filtered_ids(&rows, raw), ids(expected), "raw={raw:?}");
    }
}

#[test]
fn simple_and_fallback_semantics_table() {
    let rows = sample_rows();
    let cases: &[(&str, &[&str])] = &[
        // OR would keep title=security rows; AND with source=Huawei keeps row 3.
        ("title=security source=Huawei", &["S3-250003"]),
        // Ignored-by-OR fields constrain the AND fallback with exact isin.
        ("spec=33.501 title=security", &["S3-250001", "S3-250003"]),
        ("spec=33.128 title=security", &[]),
        ("type=CR title=security", &["S3-250001", "S3-250003"]),
        ("type=LS title=security", &[]),
        ("status=Agreed spec=33.501", &["S3-250001", "S3-250003"]),
        ("status=Revised spec=33.501", &[]),
        ("release=Rel-18 type=CR", &["S3-250001", "S3-250003"]),
        ("release=Rel-18 type=LS", &[]),
        // wi/source/title/agenda_desc are escaped case-insensitive contains.
        ("wi=WI1 spec=33.501", &["S3-250001", "S3-250003"]),
        ("wi=WI1,WI2 title=security", &["S3-250001", "S3-250003"]),
        ("source=Nokia,Ericsson title=security", &["S3-250001"]),
        // Simple AND agenda is exact membership in parsed list (untrimmed row).
        ("agenda=6.1,7.2 title=security", &["S3-250001", "S3-250003"]),
        ("agenda=7.2 title=architecture", &["S3-250002"]),
        // title raw string is keyword-parsed before escaped substring match.
        ("title=Femto,SCAS release=Rel-18", &["S3-250001"]),
        // Empty raw title is falsy/skipped; empty source list entry matches
        // every non-empty source cell via empty escaped alternative.
        (
            "title= source=Nokia,",
            &["S3-250001", "S3-250002", "S3-250003", "S3-250004"],
        ),
    ];

    for (raw, expected) in cases {
        let plan = and_plan(raw);
        let result = evaluate_filter_plan(&rows, &plan);
        assert_eq!(result.path, FilterPath::SimpleAndFallback, "raw={raw:?}");
        assert_eq!(
            result.indices,
            expected
                .iter()
                .map(|id| {
                    rows.iter()
                        .position(|row| row.tdoc == *id)
                        .expect("expected id exists")
                })
                .collect::<Vec<_>>(),
            "raw={raw:?}"
        );
        assert_eq!(apply_filter(&rows, &plan).len(), expected.len());
    }
}

#[test]
fn quoted_operator_text_selects_boolean_path_with_naive_spacing() {
    let rows = sample_rows();
    for raw in ["title=\"R&D\"", "title=\"a|b\"", "title=\"~foo\""] {
        let plan = parse_legacy_filter(raw);
        assert!(plan.uses_boolean_path(), "raw={raw:?}");
        let result = evaluate_filter_plan(&rows, &plan);
        assert_eq!(result.path, FilterPath::Boolean, "raw={raw:?}");
    }

    // R&D becomes the regex value `R & D` (spaces around the & inside quotes).
    let result = evaluate_legacy_filter(&rows, "title=\"R&D\"");
    assert!(result.indices.is_empty());

    // The raw AST can also be evaluated without re-parsing legacy text.
    let builder = FilterBuilder::new()
        .and_field(Field::Title, ["security"])
        .or_field(Field::Source, ["Huawei"]);
    let built = builder.build();
    let plan = FilterPlan::Boolean(BooleanFilterPlan {
        expression: Some(built.clone()),
        parse_error: None,
        simple_fallback: SimpleFilterPlan {
            filters: SimpleFilters::default(),
            tokenization_failed: false,
            tokenization_error: None,
        },
    });
    let result = evaluate_filter_plan(&rows, &plan);
    assert_eq!(result.indices, vec![0, 2]);
    assert_eq!(result.path, FilterPath::Boolean);

    // Builder text round-trips to the same indices.
    let text = built.to_legacy_text();
    let from_text = evaluate_legacy_filter(&rows, &text);
    assert_eq!(from_text.path, FilterPath::Boolean);
    assert_eq!(from_text.indices, result.indices);
}

#[test]
fn filter_helpers_preserve_order_and_apply_legacy_end_to_end() {
    let rows = sample_rows();
    let result = evaluate_legacy_filter(&rows, "source=Nokia | title=security");
    assert_eq!(result.path, FilterPath::Boolean);
    assert_eq!(result.indices, vec![0, 2, 3]);
    assert_eq!(result.len(), 3);
    assert!(!result.is_empty());
    assert_eq!(
        result
            .rows(&rows)
            .into_iter()
            .map(|row| row.tdoc.as_str())
            .collect::<Vec<_>>(),
        vec!["S3-250001", "S3-250003", "S3-250004"]
    );
    assert_eq!(
        filtered_ids(&rows, "source=Nokia | title=security"),
        ids(&["S3-250001", "S3-250003", "S3-250004"])
    );

    let empty_result = evaluate_legacy_filter(&rows, "title=no-such-document");
    assert!(empty_result.is_empty());
    assert!(empty_result.rows(&rows).is_empty());
    assert!(apply_legacy_filter(&rows, "title=no-such-document").is_empty());
}

#[test]
fn blank_typed_cells_follow_na_false_and_negation_semantics() {
    let rows = vec![
        Sa3Tdoc {
            tdoc: "S3-BLANK".to_owned(),
            ..Sa3Tdoc::default()
        },
        Sa3Tdoc {
            tdoc: "S3-DATA".to_owned(),
            title: "alpha".to_owned(),
            source: "Nokia".to_owned(),
            agenda_item: "6.1".to_owned(),
            ..Sa3Tdoc::default()
        },
    ];

    // `.*` matches non-empty titles; the typed blank title behaves like
    // legacy pandas NaN with na=False (raw condition false), so `~` flips it
    // to true.
    let result = evaluate_legacy_filter(&rows, "title=.* & ~title=nomatch");
    assert_eq!(result.path, FilterPath::Boolean);
    assert_eq!(result.indices, vec![1]);

    let result = evaluate_legacy_filter(&rows, "~title=.*");
    assert_eq!(result.path, FilterPath::Boolean);
    assert_eq!(result.indices, vec![0]);

    // Simple OR `source=` produces an empty escaped alternative; blank source
    // behaves like NA and does not match, non-empty source matches.
    let result = evaluate_legacy_filter(&rows, "source=");
    assert_eq!(result.path, FilterPath::SimpleOr);
    assert_eq!(result.indices, vec![1]);

    // Rust `regex` unsupported Python look-around fails compile -> legacy
    // simple fallback instead of panicking; source=Nokia still matches row 1.
    let result = evaluate_legacy_filter(&rows, "title=(?=alpha) & source=Nokia");
    assert_eq!(result.path, FilterPath::SimpleOr);
    assert_eq!(result.indices, vec![1]);
}

#[test]
fn filter_options_reexport_and_helpers_match_legacy_shape() {
    let rows = sample_rows();

    let options = filter_options_from_rows(&rows);
    let index = MeetingIndex::new(Vec::new(), rows.clone());
    let from_index = filter_options_from_index(&index);
    assert_eq!(options, from_index);
    assert_eq!(options, FilterOptions::from_rows(&rows));
    assert_eq!(options, IndexFilterOptions::from_rows(&rows));

    assert_eq!(options.agenda, vec![" 7.2 ", "6.1", "7.2"]);
    assert_eq!(
        options.agenda_desc,
        vec![
            "Machine Learning",
            "Network Slicing",
            "Post Quantum",
            "Security Assurance"
        ]
    );
    assert_eq!(options.source, vec!["BSI, Ericsson", "Huawei", "Nokia"]);
    assert_eq!(options.doc_type, vec!["CR", "LS", "report"]);
    assert_eq!(options.release, vec!["Rel-17", "Rel-18", "Rel-19"]);
    assert_eq!(options.spec, vec!["24.501", "33.128", "33.501"]);
    assert_eq!(options.status, vec!["Agreed", "Revised", "withdrawn"]);
    assert_eq!(options.wi, vec!["WI1", "WI1,WI3", "WI2", "WI4"]);
    assert_eq!(options.title, vec![TITLE_FILTER_HINT]);

    let encoded = filter_options_json(&options).expect("filter options serialize");
    assert_eq!(
        encoded,
        r#"{"agenda":[" 7.2 ","6.1","7.2"],"agenda_desc":["Machine Learning","Network Slicing","Post Quantum","Security Assurance"],"source":["BSI, Ericsson","Huawei","Nokia"],"type":["CR","LS","report"],"release":["Rel-17","Rel-18","Rel-19"],"spec":["24.501","33.128","33.501"],"status":["Agreed","Revised","withdrawn"],"wi":["WI1","WI1,WI3","WI2","WI4"],"title":["Use: title=keyword1,keyword2 or title=\"multi word keyword\""]}"#
    );

    let value = filter_options_value(&options).expect("filter options value");
    assert_eq!(
        value,
        json!({
            "agenda": [" 7.2 ", "6.1", "7.2"],
            "agenda_desc": ["Machine Learning", "Network Slicing", "Post Quantum", "Security Assurance"],
            "source": ["BSI, Ericsson", "Huawei", "Nokia"],
            "type": ["CR", "LS", "report"],
            "release": ["Rel-17", "Rel-18", "Rel-19"],
            "spec": ["24.501", "33.128", "33.501"],
            "status": ["Agreed", "Revised", "withdrawn"],
            "wi": ["WI1", "WI1,WI3", "WI2", "WI4"],
            "title": [TITLE_FILTER_HINT],
        })
    );

    // Blank/missing cells are omitted; table-only Status does not leak into
    // the legacy status options (which come from TDoc Status only).
    let sparse = Sa3Tdoc {
        status: "table-only".to_owned(),
        ..Sa3Tdoc::default()
    };
    let options = filter_options_from_rows(&[sparse]);
    assert!(options.agenda.is_empty());
    assert!(options.status.is_empty());
    assert_eq!(options.title, vec![TITLE_FILTER_HINT]);
    assert_eq!(
        filter_options_json(&FilterOptions::default()).unwrap(),
        r#"{"agenda":[],"agenda_desc":[],"source":[],"type":[],"release":[],"spec":[],"status":[],"wi":[],"title":["Use: title=keyword1,keyword2 or title=\"multi word keyword\""]}"#
    );
}
