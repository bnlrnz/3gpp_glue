//! S5-05 tests: SA3 filter AST, legacy parser tables and structured builder.

use glue_sa3::filter::*;
use serde_json::json;

fn condition(field: Field, values: &[&str], negated: bool) -> Condition {
    Condition {
        field,
        values: values.iter().map(|value| (*value).to_owned()).collect(),
        negated,
    }
}

#[test]
fn parse_filter_keywords_matches_legacy_table() {
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("security", &["security"]),
        (
            "security,auth,\"post quantum\"",
            &["security", "auth", "post quantum"],
        ),
        ("a,, b, ", &["a", "b"]),
        ("\"a,b\"", &["a,b"]),
        ("\"a,b\",c", &["a,b", "c"]),
        ("a,\"b,c\"", &["a", "b,c"]),
        ("\"a", &["a"]),
        ("\"a,b", &["a,b"]),
        ("\"a\", \"b\"", &["a", "b"]),
        ("a, \" b , c \" ,d", &["a", "b,c", "d"]),
        ("\"a\"b\"", &["a\"b"]),
        ("\"\"", &[]),
        ("\"", &[]),
        ("a,\"b\",c", &["a", "b", "c"]),
        ("\"a,b\", \"c,d\"", &["a,b", "c,d"]),
        ("a\"b,c", &["a\"b", "c"]),
        ("a,b\"", &["a", "b\""]),
    ];

    for (input, expected) in cases {
        assert_eq!(
            parse_filter_keywords(input),
            *expected,
            "parse_filter_keywords({input:?})"
        );
    }
}

#[test]
fn shlex_split_matches_bounded_posix_rules() {
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("   \t\r\n  ", &[]),
        ("a b", &["a", "b"]),
        ("title=foo", &["title=foo"]),
        ("title=\"a b\"", &["title=a b"]),
        ("title='a b'", &["title=a b"]),
        ("title=a\\ b", &["title=a b"]),
        ("title=a\\&b", &["title=a&b"]),
        ("title=\"a \\\"b\\\" c\"", &["title=a \"b\" c"]),
        ("title=\"a\\&b\"", &["title=a\\&b"]),
        ("title=\"a\\\\b\"", &["title=a\\b"]),
        ("title=\"a\\$b\"", &["title=a\\$b"]),
        ("title='a\\b'", &["title=a\\b"]),
        ("#not comment", &["#not", "comment"]),
        ("\"\"", &[""]),
        ("''", &[""]),
        ("\"\" ''", &["", ""]),
        ("title=\"a\"b", &["title=ab"]),
    ];

    for (input, expected) in cases {
        assert_eq!(
            shlex_split(input).unwrap(),
            *expected,
            "shlex_split({input:?})"
        );
    }

    for (input, expected) in [
        ("title=\"unclosed", FilterParseError::NoClosingQuote),
        ("title='unclosed", FilterParseError::NoClosingQuote),
        ("title=\"a\"b\"", FilterParseError::NoClosingQuote),
        ("\\", FilterParseError::NoEscapedCharacter),
        ("title=\"a\\", FilterParseError::NoEscapedCharacter),
    ] {
        assert_eq!(shlex_split(input), Err(expected), "shlex_split({input:?})");
    }
}

#[test]
fn tokenize_filter_preserves_naive_operator_spacing_and_fallback() {
    let cases: &[(&str, &[&str])] = &[
        ("title=foo", &["title=foo"]),
        ("title = foo", &["title", "=", "foo"]),
        (
            "title=\"a b\" & source=Nokia",
            &["title=a b", "&", "source=Nokia"],
        ),
        ("title=\"R&D\"", &["title=R & D"]),
        (
            "title=\"R&D\" & source=X",
            &["title=R & D", "&", "source=X"],
        ),
        ("title=\"a|b\"", &["title=a | b"]),
        ("title=\"~foo\"", &["title= ~ foo"]),
        ("title=~Femto", &["title=", "~", "Femto"]),
        ("title='a b & c'", &["title=a b  &  c"]),
        (
            "title=\"a\" & \"&\" & source=b",
            &["title=a", "&", "&", "&", "source=b"],
        ),
        ("title=\"a \\\"b\\\" c\"", &["title=a \"b\" c"]),
        ("title=\"unclosed", &["title=\"unclosed"]),
        ("title='unclosed", &["title='unclosed"]),
        ("title=\"a & b", &["title=\"a", "&", "b"]),
        ("title=a\\&b", &["title=a &", "b"]),
        ("title=a\\ b", &["title=a b"]),
        ("title=foo\n& source=bar", &["title=foo", "&", "source=bar"]),
        ("\"\"", &[]),
        ("title= \"\" x=1", &["title=", "x=1"]),
        ("title=a & ", &["title=a", "&"]),
        (" & title=a", &["&", "title=a"]),
        (" | title=a & source=b", &["|", "title=a", "&", "source=b"]),
    ];

    for (input, expected) in cases {
        assert_eq!(
            tokenize_filter(input),
            *expected,
            "tokenize_filter({input:?})"
        );
    }
}

#[test]
fn parse_boolean_filter_matches_legacy_table() {
    let cases: &[(&str, Vec<Condition>, Vec<BoolOp>)] = &[
        (
            "title=foo",
            vec![condition(Field::Title, &["foo"], false)],
            vec![],
        ),
        (
            "title=a & source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=a | source=b & agenda=c",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
                condition(Field::Agenda, &["c"], false),
            ],
            vec![BoolOp::Or, BoolOp::And],
        ),
        (
            "~title=a",
            vec![condition(Field::Title, &["a"], true)],
            vec![],
        ),
        (
            "title=~foo",
            vec![condition(Field::Title, &["foo"], true)],
            vec![],
        ),
        (
            "source=~Femto",
            vec![condition(Field::Source, &["Femto"], true)],
            vec![],
        ),
        (
            "~ title=a & ~ source=b",
            vec![
                condition(Field::Title, &["a"], true),
                condition(Field::Source, &["b"], true),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=a ~ & source=b",
            vec![
                condition(Field::Title, &["a"], true),
                condition(Field::Source, &["b"], false),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=a & ~ source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], true),
            ],
            vec![BoolOp::And],
        ),
        // A stray operator does not clear the pending negation flag.
        (
            "title=a & ~ & source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], true),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=a & ~",
            vec![condition(Field::Title, &["a"], false)],
            vec![],
        ),
        // Trailing operators are ignored by legacy evaluation and dropped
        // from the canonical AST.
        (
            "title=a &",
            vec![condition(Field::Title, &["a"], false)],
            vec![],
        ),
        // Leading operator is paired positionally by legacy evaluation, so it
        // changes which operator sits between the two conditions.
        (
            "| title=a & source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
            ],
            vec![BoolOp::Or],
        ),
        (
            "title=a & & source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=a=b",
            vec![condition(Field::Title, &["a=b"], false)],
            vec![],
        ),
        ("title=", vec![condition(Field::Title, &[], false)], vec![]),
        (
            "=foo",
            vec![condition(Field::Unknown(String::new()), &["foo"], false)],
            vec![],
        ),
        (
            "foo=bar",
            vec![condition(Field::Unknown("foo".to_owned()), &["bar"], false)],
            vec![],
        ),
        (
            "agenda=1,2,3",
            vec![condition(Field::Agenda, &["1", "2", "3"], false)],
            vec![],
        ),
        (
            "title=security,auth,\"post quantum\"",
            vec![condition(
                Field::Title,
                &["security", "auth", "post quantum"],
                false,
            )],
            vec![],
        ),
        // Token concatenation quirks: tokens are joined without a separator.
        (
            "title = foo",
            vec![condition(Field::Title, &["foo"], false)],
            vec![],
        ),
        (
            "title =foo",
            vec![condition(Field::Title, &["foo"], false)],
            vec![],
        ),
        (
            "title=foo bar",
            vec![condition(Field::Title, &["foobar"], false)],
            vec![],
        ),
        (
            "title= \"\" x=1",
            vec![condition(Field::Title, &["x=1"], false)],
            vec![],
        ),
        // Quoting and escapes through tokenize_filter.
        (
            "title=\"a b\"",
            vec![condition(Field::Title, &["a b"], false)],
            vec![],
        ),
        (
            "title='a b'",
            vec![condition(Field::Title, &["a b"], false)],
            vec![],
        ),
        (
            "title=a\\ b",
            vec![condition(Field::Title, &["a b"], false)],
            vec![],
        ),
        (
            "title=\"a \\\"b\\\" c\"",
            vec![condition(Field::Title, &["a \"b\" c"], false)],
            vec![],
        ),
        // Unclosed quote: tokenize_filter falls back to whitespace splitting,
        // leaving a leading quote in the raw value; Condition stores the
        // parse_filter_keywords result (the quote opens an unclosed quoted
        // keyword and is dropped).
        (
            "title=\"unclosed",
            vec![condition(Field::Title, &["unclosed"], false)],
            vec![],
        ),
        // Tokens are joined without a separator even across what looks like
        // two words, producing an unknown single field name.
        (
            "title=a & bogus source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Unknown("bogussource".to_owned()), &["b"], false),
            ],
            vec![BoolOp::And],
        ),
        // Naive operator spacing even inside quotes.
        (
            "title=\"R&D\"",
            vec![condition(Field::Title, &["R & D"], false)],
            vec![],
        ),
        (
            "title=\"R&D\" & source=X",
            vec![
                condition(Field::Title, &["R & D"], false),
                condition(Field::Source, &["X"], false),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=\"a|b\"",
            vec![condition(Field::Title, &["a | b"], false)],
            vec![],
        ),
        (
            "title=\"~foo\"",
            vec![condition(Field::Title, &["~ foo"], false)],
            vec![],
        ),
        (
            "title=~foo,bar",
            vec![condition(Field::Title, &["foo", "bar"], true)],
            vec![],
        ),
        (
            "title=~\"a b\"",
            vec![condition(Field::Title, &["a b"], true)],
            vec![],
        ),
        // Quoted operator becomes an operator after spacing + trimming.
        (
            "title=\"a\" & \"&\" & source=b",
            vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
            ],
            vec![BoolOp::And],
        ),
        (
            "title=foo\n& source=bar",
            vec![
                condition(Field::Title, &["foo"], false),
                condition(Field::Source, &["bar"], false),
            ],
            vec![BoolOp::And],
        ),
        ("\"\"", vec![], vec![]),
        ("&", vec![], vec![]),
        ("~", vec![], vec![]),
    ];

    for (input, conditions, operators) in cases {
        let expected = BooleanFilter {
            conditions: conditions.clone(),
            operators: operators.clone(),
        };
        assert_eq!(
            parse_boolean_filter(input).unwrap(),
            expected,
            "parse_boolean_filter({input:?})"
        );
    }
}

#[test]
fn parse_boolean_filter_errors_on_invalid_condition_tokens() {
    for (input, token) in [
        ("title=a & bogus", "bogus"),
        ("title=\"a & b", "b"),
        ("title=a & & plain", "plain"),
    ] {
        assert_eq!(
            parse_boolean_filter(input),
            Err(FilterParseError::InvalidCondition(token.to_owned())),
            "parse_boolean_filter({input:?})"
        );
        assert_eq!(
            FilterParseError::InvalidCondition(token.to_owned()).to_string(),
            format!("Invalid condition format: {token}")
        );
    }
    assert_eq!(
        FilterParseError::NoClosingQuote.to_string(),
        "No closing quotation"
    );
    assert_eq!(
        FilterParseError::NoEscapedCharacter.to_string(),
        "No escaped character"
    );
}

#[test]
fn parse_simple_filters_matches_legacy_dictionary_rules() {
    let filters =
        parse_simple_filters("title=SCAS,Nokia agenda_desc=\"Security Assurance\"").unwrap();
    assert_eq!(filters.title.as_deref(), Some("SCAS,Nokia"));
    assert_eq!(filters.agenda_desc.as_deref(), Some("Security Assurance"));

    let filters = parse_simple_filters("agenda=1, 2,,3").unwrap();
    // shlex splits on the space after the comma; the remainder has no '='.
    assert_eq!(filters.agenda, Some(vec!["1".to_owned(), String::new()]));

    let filters = parse_simple_filters("agenda=\"1, 2,,3\"").unwrap();
    assert_eq!(
        filters.agenda,
        Some(vec![
            "1".to_owned(),
            "2".to_owned(),
            String::new(),
            "3".to_owned()
        ])
    );

    let filters = parse_simple_filters(
        "spec=33.501,24.501 release=Rel-18,Rel-19 status=Agreed wi=WI1,WI2 type=CR,LS source=Huawei,Nokia title=x",
    )
    .unwrap();
    assert_eq!(
        filters.spec,
        Some(vec!["33.501".to_owned(), "24.501".to_owned()])
    );
    assert_eq!(
        filters.release,
        Some(vec!["Rel-18".to_owned(), "Rel-19".to_owned()])
    );
    assert_eq!(filters.status.as_deref(), Some("Agreed"));
    assert_eq!(filters.wi, Some(vec!["WI1".to_owned(), "WI2".to_owned()]));
    assert_eq!(
        filters.doc_type,
        Some(vec!["CR".to_owned(), "LS".to_owned()])
    );
    assert_eq!(
        filters.source,
        Some(vec!["Huawei".to_owned(), "Nokia".to_owned()])
    );
    assert_eq!(filters.title.as_deref(), Some("x"));

    // Last assignment wins; unknown keys and tokens without '=' are ignored.
    let filters = parse_simple_filters("title=first foo=bar plain title=second").unwrap();
    assert_eq!(filters.title.as_deref(), Some("second"));
    assert!(filters.ignored_entries().is_empty());

    // Quoted commas are stripped by shlex before the legacy simple split, so
    // source/title values still split on commas in the simple path.
    let filters = parse_simple_filters("title=\"a,b\" source=a,").unwrap();
    assert_eq!(filters.title.as_deref(), Some("a,b"));
    assert_eq!(filters.source, Some(vec!["a".to_owned(), String::new()]));

    // `title=""` becomes `title=`, an empty raw string, not an empty list.
    let filters = parse_simple_filters("title=\"\"").unwrap();
    assert_eq!(filters.title.as_deref(), Some(""));

    // Whitespace around '=' is not recognised in the simple path.
    assert!(parse_simple_filters("title = foo").unwrap().is_empty());
    assert!(parse_simple_filters("   ").unwrap().is_empty());
    assert!(parse_simple_filters("=").unwrap().is_empty());

    assert_eq!(
        parse_simple_filters("title=\"unclosed"),
        Err(FilterParseError::NoClosingQuote)
    );
    assert_eq!(
        parse_simple_filters("title=a\\"),
        Err(FilterParseError::NoEscapedCharacter)
    );
}

#[test]
fn simple_path_retains_or_fields_and_keeps_ignored_fields_for_diagnostics() {
    let raw = "spec=33.501 release=Rel-18 status=Agreed wi=WI1 type=CR source=Huawei,Nokia title=x";
    let plan = parse_legacy_filter(raw);
    assert!(!plan.uses_boolean_path());
    let FilterPlan::Simple(simple) = &plan else {
        panic!("expected simple plan, got {plan:?}");
    };
    assert!(simple.starts_with_or());
    assert!(!simple.tokenization_failed);
    assert_eq!(simple.tokenization_error, None);

    let filters = plan.simple_filters().unwrap();
    assert_eq!(filters.spec, Some(vec!["33.501".to_owned()]));
    assert_eq!(filters.release, Some(vec!["Rel-18".to_owned()]));
    assert_eq!(filters.status.as_deref(), Some("Agreed"));
    assert_eq!(filters.wi, Some(vec!["WI1".to_owned()]));
    assert_eq!(filters.doc_type, Some(vec!["CR".to_owned()]));
    assert_eq!(
        filters.source,
        Some(vec!["Huawei".to_owned(), "Nokia".to_owned()])
    );
    assert_eq!(filters.title.as_deref(), Some("x"));

    let retained: Vec<_> = filters
        .retained_entries()
        .into_iter()
        .map(|entry| entry.field)
        .collect();
    assert_eq!(retained, vec![Field::Source, Field::Title]);
    let ignored: Vec<_> = filters
        .ignored_entries()
        .into_iter()
        .map(|entry| entry.field)
        .collect();
    assert_eq!(
        ignored,
        vec![
            Field::Wi,
            Field::Spec,
            Field::Type,
            Field::Status,
            Field::Release
        ]
    );
    assert_eq!(simple.and_fallback_filters(), filters);
}

#[test]
fn legacy_plan_identity_and_simple_fallback_chain() {
    for raw in ["", "   ", "\t\n"] {
        assert_eq!(parse_legacy_filter(raw), FilterPlan::Identity);
        assert!(parse_legacy_filter(raw).is_identity());
        assert!(!uses_boolean_path(raw));
    }

    // No operator characters: simple path with no filters.
    for raw in ["plain", "foo=bar", "title = foo", "="] {
        let plan = parse_legacy_filter(raw);
        let FilterPlan::Simple(simple) = &plan else {
            panic!("expected simple plan for {raw:?}");
        };
        assert!(simple.starts_with_or());
        assert!(!simple.tokenization_failed);
        assert!(simple.filters.is_empty(), "filters for {raw:?}");
    }

    // shlex failure in the simple path: legacy calls apply_filters({}).
    let plan = parse_legacy_filter("title=\"unclosed");
    let FilterPlan::Simple(simple) = &plan else {
        panic!("expected simple plan");
    };
    assert!(!simple.starts_with_or());
    assert!(simple.tokenization_failed);
    assert_eq!(
        simple.tokenization_error.as_deref(),
        Some("No closing quotation")
    );
    assert!(simple.filters.is_empty());
    assert!(simple.and_fallback_filters().is_empty());
    assert_eq!(plan.simple_filters(), Some(&simple.filters));

    // Simple success keeps raw values; plan accessors expose it.
    let plan = parse_legacy_filter("title=\"post quantum\" source=Huawei,Nokia");
    let filters = plan.simple_filters().expect("simple filters");
    assert_eq!(filters.title.as_deref(), Some("post quantum"));
    assert_eq!(
        filters.source,
        Some(vec!["Huawei".to_owned(), "Nokia".to_owned()])
    );
    assert_eq!(plan.boolean_expression(), None);
}

#[test]
fn legacy_plan_selects_boolean_path_on_raw_operator_characters() {
    for raw in [
        "title=a & source=b",
        "title=a | source=b",
        "~title=a",
        "title=~a",
        "title=\"R&D\"",
        "title=\"a|b\"",
        "title=\"~foo\"",
        "title='a & b'",
    ] {
        assert!(uses_boolean_path(raw), "{raw:?} should use boolean path");
        let plan = parse_legacy_filter(raw);
        assert!(plan.uses_boolean_path(), "{raw:?}");
        assert!(matches!(plan, FilterPlan::Boolean(_)), "{raw:?}");
    }

    let plan = parse_legacy_filter("title=a & source=b & agenda=c");
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(boolean.parse_error, None);
    assert_eq!(
        boolean.expression,
        Some(BooleanFilter {
            conditions: vec![
                condition(Field::Title, &["a"], false),
                condition(Field::Source, &["b"], false),
                condition(Field::Agenda, &["c"], false),
            ],
            operators: vec![BoolOp::And, BoolOp::And],
        })
    );
    assert_eq!(plan.boolean_expression(), boolean.expression.as_ref());

    // `title="R&D"` selects the boolean path even though the spaced operator
    // stays inside a quoted value. The simple fallback sees the unspaced raw
    // value because it uses shlex without operator spacing.
    let plan = parse_legacy_filter("title=\"R&D\"");
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(
        boolean.expression,
        Some(BooleanFilter::single(condition(
            Field::Title,
            &["R & D"],
            false
        )))
    );
    assert_eq!(
        boolean.simple_fallback.filters.title.as_deref(),
        Some("R&D")
    );
    assert!(!boolean.simple_fallback.tokenization_failed);

    let plan = parse_legacy_filter("title=\"R&D\" & source=X");
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(
        boolean.simple_fallback.filters.title.as_deref(),
        Some("R&D")
    );
    assert_eq!(
        boolean.simple_fallback.filters.source,
        Some(vec!["X".to_owned()])
    );
}

#[test]
fn legacy_plan_boolean_fallback_preserves_ops_as_simple_or_filters() {
    // Parse failure (token without '=') falls back to simple fallback over the
    // same raw text; the '&' tokens are ignored so title/source become OR.
    let plan = parse_legacy_filter("title=a & bogus & source=b");
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(boolean.expression, None);
    assert_eq!(
        boolean.parse_error.as_deref(),
        Some("Invalid condition format: bogus")
    );
    assert!(!boolean.simple_fallback.tokenization_failed);
    assert_eq!(boolean.simple_fallback.filters.title.as_deref(), Some("a"));
    assert_eq!(
        boolean.simple_fallback.filters.source,
        Some(vec!["b".to_owned()])
    );
    assert_eq!(plan.boolean_expression(), None);

    // Boolean parse fails and the simple fallback itself fails tokenization
    // on the unclosed quote: legacy ends up in apply_filters({}).
    let plan = parse_legacy_filter("title=\"a & b");
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(boolean.expression, None);
    assert_eq!(
        boolean.parse_error.as_deref(),
        Some("Invalid condition format: b")
    );
    assert!(boolean.simple_fallback.tokenization_failed);
    assert_eq!(
        boolean.simple_fallback.tokenization_error.as_deref(),
        Some("No closing quotation")
    );
    assert!(boolean.simple_fallback.filters.is_empty());

    // Unknown/empty fields parse in the boolean AST; legacy evaluation would
    // later raise for a missing column and trigger the attached fallback.
    let plan = parse_legacy_filter("foo=bar & =baz");
    let expression = plan.boolean_expression().expect("parsed expression");
    assert_eq!(
        expression.conditions,
        vec![
            condition(Field::Unknown("foo".to_owned()), &["bar"], false),
            condition(Field::Unknown(String::new()), &["baz"], false),
        ]
    );
    assert_eq!(expression.operators, vec![BoolOp::And]);
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert!(!boolean.simple_fallback.tokenization_failed);
    // Simple fallback ignores unknown keys entirely.
    assert!(boolean.simple_fallback.filters.is_empty());
}

#[test]
fn structured_builder_roundtrips_multiple_conditions_operators_and_negation() {
    let built = FilterBuilder::new()
        .and(Condition::new(Field::Title, ["post quantum"]).negated())
        .or(Condition::new(Field::Source, ["Huawei", "Nokia"]))
        .and_field(Field::Spec, ["33.501", "24.501"])
        .build();

    assert_eq!(
        built,
        BooleanFilter {
            conditions: vec![
                condition(Field::Title, &["post quantum"], true),
                condition(Field::Source, &["Huawei", "Nokia"], false),
                condition(Field::Spec, &["33.501", "24.501"], false),
            ],
            operators: vec![BoolOp::Or, BoolOp::And],
        }
    );

    let builder = FilterBuilder::new()
        .and(Condition::new(Field::Title, ["post quantum"]).negated())
        .or(Condition::new(Field::Source, ["Huawei", "Nokia"]))
        .and_field(Field::Spec, ["33.501", "24.501"]);
    assert_eq!(builder.len(), 3);
    assert!(!builder.is_empty());

    let text = builder.to_text();
    assert_eq!(
        text,
        "~ 'title=\"post quantum\"' | 'source=\"Huawei\",\"Nokia\"' & 'spec=\"33.501\",\"24.501\"'"
    );
    assert_eq!(text, built.to_legacy_text());
    assert_eq!(text, render_boolean_filter(&built));

    let plan = parse_legacy_filter(&text);
    assert!(plan.uses_boolean_path());
    let expression = plan.boolean_expression().expect("boolean expression");
    assert_eq!(expression, &built);
    assert_eq!(plan, parse_legacy_filter(&built.to_legacy_text()));

    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(boolean.parse_error, None);
    assert!(!boolean.simple_fallback.tokenization_failed);
    // The fallback keeps the raw rendered tokens (not the parsed condition
    // values); it is only evaluated if boolean evaluation raises.
    assert_eq!(
        boolean.simple_fallback.filters.title.as_deref(),
        Some("\"post quantum\"")
    );
    assert_eq!(
        boolean.simple_fallback.filters.source,
        Some(vec!["\"Huawei\"".to_owned(), "\"Nokia\"".to_owned()])
    );
    assert_eq!(
        boolean.simple_fallback.filters.spec,
        Some(vec!["\"33.501\"".to_owned(), "\"24.501\"".to_owned()])
    );
}

#[test]
fn structured_builder_single_condition_forces_boolean_path_for_every_field() {
    let fields = [
        Field::Title,
        Field::AgendaDesc,
        Field::Source,
        Field::Agenda,
        Field::Spec,
        Field::Type,
        Field::Release,
        Field::Wi,
        Field::Status,
        Field::Unknown("Custom Column".to_owned()),
    ];

    for field in fields {
        for negated in [false, true] {
            let condition = if negated {
                Condition::new(field.clone(), ["value"]).negated()
            } else {
                Condition::new(field.clone(), ["value"])
            };
            let builder = FilterBuilder::new().and(condition);
            let expected = builder.build();
            let text = builder.to_text();

            let plan = parse_legacy_filter(&text);
            assert!(
                plan.uses_boolean_path(),
                "field {field:?} negated={negated} text={text:?}"
            );
            assert_eq!(
                plan.boolean_expression(),
                Some(&expected),
                "field {field:?} negated={negated} text={text:?}"
            );
            if !negated {
                assert!(text.ends_with(" &"), "text={text:?}");
            }
        }
    }
}

#[test]
fn structured_builder_roundtrips_values_with_spaces_commas_quotes_and_escapes() {
    let built = FilterBuilder::new()
        .and(Condition::new(
            Field::Title,
            [
                "post quantum",
                "a,b",
                "say \"hi\"",
                "it's",
                "a=b",
                "back\\slash",
            ],
        ))
        .or(Condition::from_value(
            Field::AgendaDesc,
            "Security Assurance",
        ))
        .and(Condition::new(Field::Agenda, ["7.1", "7.2"]))
        .build();

    let text = built.to_legacy_text();
    let plan = parse_legacy_filter(&text);
    assert!(plan.uses_boolean_path());
    assert_eq!(
        plan.boolean_expression(),
        Some(&built),
        "rendered text: {text}"
    );

    // Values are canonicalised (trimmed, empties dropped) like the parser.
    let canonical = Condition::new(Field::Title, [" a ", "", "b "]);
    assert_eq!(canonical.values, vec!["a".to_owned(), "b".to_owned()]);
    let builder = FilterBuilder::new().and(canonical);
    assert_eq!(
        parse_legacy_filter(&builder.to_text()).boolean_expression(),
        Some(&builder.build())
    );

    // Empty values render `field=` and parse back to an empty value list.
    let empty = Condition {
        field: Field::Title,
        values: vec![],
        negated: false,
    };
    let builder = FilterBuilder::new().and(empty.clone());
    assert_eq!(
        parse_legacy_filter(&builder.to_text()).boolean_expression(),
        Some(&BooleanFilter::single(empty))
    );
}

#[test]
fn builder_keeps_left_to_right_order_without_precedence() {
    let built = FilterBuilder::new()
        .and_field(Field::Title, ["a"])
        .or_field(Field::AgendaDesc, ["Network Slicing"])
        .and_field(Field::Source, ["Nokia"])
        .build();

    assert_eq!(
        built.operators,
        vec![BoolOp::Or, BoolOp::And],
        "builder must keep the sequence as written, not apply precedence"
    );
    assert_eq!(
        built.conditions,
        vec![
            condition(Field::Title, &["a"], false),
            condition(Field::AgendaDesc, &["Network Slicing"], false),
            condition(Field::Source, &["Nokia"], false),
        ]
    );
    assert_eq!(built.operator_after(0), Some(BoolOp::Or));
    assert_eq!(built.operator_after(1), Some(BoolOp::And));
    assert_eq!(built.operator_after(2), None);
    assert_eq!(built.effective_operator_count(), 2);

    let text = built.to_legacy_text();
    assert_eq!(
        text,
        "'title=\"a\"' | 'agenda_desc=\"Network Slicing\"' & 'source=\"Nokia\"'"
    );
    assert_eq!(
        parse_legacy_filter(&text).boolean_expression(),
        Some(&built)
    );
}

#[test]
fn empty_builder_and_manual_ast_rendering() {
    let builder = FilterBuilder::new();
    assert!(builder.is_empty());
    assert_eq!(builder.len(), 0);
    assert_eq!(builder.to_text(), "");
    assert_eq!(builder.build(), BooleanFilter::default());
    assert_eq!(
        parse_legacy_filter(&builder.to_text()),
        FilterPlan::Identity
    );

    let negated = condition(Field::Title, &["x"], true);
    assert_eq!(negated.to_legacy_text(), "~ 'title=\"x\"'");
    assert_eq!(render_condition(&negated), "~ 'title=\"x\"'");

    // Hand-built AST with an extra trailing operator: renderer and parser both
    // use only the effective left-to-right operator prefix.
    let manual = BooleanFilter {
        conditions: vec![
            condition(Field::Title, &["a"], false),
            condition(Field::Source, &["b"], false),
        ],
        operators: vec![BoolOp::Or, BoolOp::And],
    };
    assert_eq!(manual.to_legacy_text(), "'title=\"a\"' | 'source=\"b\"'");
    assert_eq!(
        parse_legacy_filter(&manual.to_legacy_text()).boolean_expression(),
        Some(&BooleanFilter {
            conditions: manual.conditions.clone(),
            operators: vec![BoolOp::Or],
        })
    );
    assert_eq!(
        BooleanFilter::from_parts(manual.conditions.clone(), vec![BoolOp::Or, BoolOp::And]),
        BooleanFilter {
            conditions: manual.conditions,
            operators: vec![BoolOp::Or],
        }
    );
    assert_eq!(
        FilterBuilder::new().into_boolean_filter(),
        BooleanFilter::default()
    );
    let from_builder: BooleanFilter = FilterBuilder::new().and_field(Field::Title, ["a"]).into();
    assert_eq!(
        from_builder,
        BooleanFilter::single(condition(Field::Title, &["a"], false))
    );
}

#[test]
fn legacy_operator_spacing_is_pinned_for_values_containing_operators() {
    // Legacy inserts spaces around operator characters before shlex, even
    // inside quotes. A value containing '&' therefore cannot round-trip
    // verbatim through legacy text; the builder still quotes it safely so it
    // stays one condition instead of becoming an operator token.
    let built = FilterBuilder::new()
        .and(Condition::new(Field::Title, ["R&D"]))
        .build();
    let text = built.to_legacy_text();
    // Raw text already contains '&', so no trailing path-forcing '&' is added.
    assert_eq!(text, "'title=\"R&D\"'");

    let plan = parse_legacy_filter(&text);
    assert!(plan.uses_boolean_path());
    let parsed = plan.boolean_expression().expect("one condition");
    assert_eq!(parsed.conditions.len(), 1);
    assert_eq!(parsed.conditions[0].field, Field::Title);
    assert_eq!(parsed.conditions[0].values, vec!["R & D".to_owned()]);
    assert!(parsed.operators.is_empty());

    // Quoted phrase containing an operator character switches the path even
    // without any boolean operator token.
    let plan = parse_legacy_filter("title=\"a|b\"");
    assert!(plan.uses_boolean_path());
    assert_eq!(
        plan.boolean_expression(),
        Some(&BooleanFilter::single(condition(
            Field::Title,
            &["a | b"],
            false
        )))
    );
}

#[test]
fn ast_types_serde_roundtrip_and_legacy_key_spellings() {
    for (key, field, column) in [
        ("title", Field::Title, "Title"),
        ("agenda_desc", Field::AgendaDesc, "Agenda item description"),
        ("source", Field::Source, "Source"),
        ("agenda", Field::Agenda, "Agenda item"),
        ("spec", Field::Spec, "Spec"),
        ("type", Field::Type, "Type"),
        ("release", Field::Release, "Release"),
        ("wi", Field::Wi, "Related WIs"),
        ("status", Field::Status, "TDoc Status"),
    ] {
        let parsed = Field::from_legacy_key(key);
        assert_eq!(parsed, field);
        assert_eq!(parsed.legacy_key(), key);
        assert_eq!(parsed.column_name(), column);
        assert!(parsed.is_known());
        assert_eq!(key.parse::<Field>().unwrap(), field);
        assert_eq!(serde_json::to_value(&field).unwrap(), json!(key));
        assert_eq!(serde_json::from_value::<Field>(json!(key)).unwrap(), field);
    }

    let unknown = Field::from_legacy_key("Custom Column");
    assert_eq!(unknown, Field::Unknown("Custom Column".to_owned()));
    assert!(!unknown.is_known());
    assert_eq!(unknown.legacy_key(), "Custom Column");
    assert_eq!(unknown.column_name(), "Custom Column");
    assert_eq!(
        serde_json::to_value(&unknown).unwrap(),
        json!("Custom Column")
    );
    assert_eq!(
        serde_json::from_value::<Field>(json!("Custom Column")).unwrap(),
        unknown
    );

    for (op, symbol) in [(BoolOp::And, "&"), (BoolOp::Or, "|")] {
        assert_eq!(op.symbol(), symbol);
        assert_eq!(op.to_string(), symbol);
        assert_eq!(BoolOp::from_char(symbol.chars().next().unwrap()), Some(op));
        assert_eq!(BoolOp::from_char('~'), None);
        assert_eq!(serde_json::to_value(op).unwrap(), json!(symbol));
        assert_eq!(serde_json::from_value::<BoolOp>(json!(symbol)).unwrap(), op);
    }

    let cond = condition(Field::AgendaDesc, &["a,b", "post quantum"], true);
    let cond_value = serde_json::to_value(&cond).unwrap();
    assert_eq!(
        cond_value,
        json!({
            "field": "agenda_desc",
            "values": ["a,b", "post quantum"],
            "negated": true
        })
    );
    assert_eq!(
        serde_json::from_value::<Condition>(cond_value).unwrap(),
        cond
    );

    let boolean = BooleanFilter {
        conditions: vec![
            condition(Field::Title, &["a"], false),
            condition(Field::Unknown("Custom Column".to_owned()), &["b"], true),
        ],
        operators: vec![BoolOp::Or],
    };
    let boolean_value = serde_json::to_value(&boolean).unwrap();
    assert_eq!(
        boolean_value,
        json!({
            "conditions": [
                { "field": "title", "values": ["a"], "negated": false },
                { "field": "Custom Column", "values": ["b"], "negated": true }
            ],
            "operators": ["|"]
        })
    );
    assert_eq!(
        serde_json::from_value::<BooleanFilter>(boolean_value).unwrap(),
        boolean
    );

    let simple = parse_legacy_filter("spec=33.501,24.501 title=\"post quantum\" status=Agreed")
        .simple_filters()
        .unwrap()
        .clone();
    let simple_value = serde_json::to_value(&simple).unwrap();
    assert_eq!(simple_value["spec"], json!(["33.501", "24.501"]));
    assert_eq!(simple_value["title"], json!("post quantum"));
    assert_eq!(simple_value["status"], json!("Agreed"));
    assert!(simple_value.get("release").is_none());
    assert_eq!(
        serde_json::from_value::<SimpleFilters>(simple_value).unwrap(),
        simple
    );

    let type_filters = parse_legacy_filter("type=CR,LS")
        .simple_filters()
        .unwrap()
        .clone();
    assert_eq!(
        serde_json::to_value(&type_filters).unwrap(),
        json!({ "type": ["CR", "LS"] })
    );

    for raw in [
        "title=x | source=y",
        "title=x & bogus",
        "title=\"unclosed & x",
    ] {
        let plan = parse_legacy_filter(raw);
        let value = serde_json::to_value(&plan).unwrap();
        let decoded: FilterPlan = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded, plan, "plan serde roundtrip for {raw:?}");
        assert!(value.get("boolean").is_some(), "value={value}");
    }

    let simple_plan = parse_legacy_filter("title=x").simple_filters().cloned();
    let plan = FilterPlan::Simple(SimpleFilterPlan {
        filters: simple_plan.unwrap(),
        tokenization_failed: false,
        tokenization_error: None,
    });
    let value = serde_json::to_value(&plan).unwrap();
    assert_eq!(value["simple"]["filters"]["title"], json!("x"));
    assert_eq!(serde_json::from_value::<FilterPlan>(value).unwrap(), plan);

    assert_eq!(
        serde_json::to_value(FilterPlan::Identity).unwrap(),
        json!("identity")
    );
    assert_eq!(
        serde_json::from_value::<FilterPlan>(json!("identity")).unwrap(),
        FilterPlan::Identity
    );
}

#[test]
fn plan_fields_are_consistent_for_path_selection_boundaries() {
    let raw = "title=a&source=b";
    let plan = parse_legacy_filter(raw);
    let expression = plan.boolean_expression().expect("no spaces around &");
    assert_eq!(expression.conditions.len(), 2);
    assert_eq!(
        expression.conditions[0],
        condition(Field::Title, &["a"], false)
    );
    assert_eq!(
        expression.conditions[1],
        condition(Field::Source, &["b"], false)
    );
    assert_eq!(expression.operators, vec![BoolOp::And]);

    // The simple fallback uses raw shlex splitting; operators without spaces
    // remain embedded in the single token's value text.
    let FilterPlan::Boolean(boolean) = &plan else {
        panic!("expected boolean plan");
    };
    assert_eq!(
        boolean.simple_fallback.filters.title.as_deref(),
        Some("a&source=b")
    );
    assert_eq!(boolean.simple_fallback.filters.source, None);

    // A quoted phrase with commas still routes through the boolean path when
    // it contains an operator character and receives the naive spacing quirk.
    let plan = parse_legacy_filter("title=\"a,b & c\"");
    assert!(plan.uses_boolean_path());
    assert_eq!(
        plan.boolean_expression(),
        Some(&BooleanFilter::single(condition(
            Field::Title,
            &["a", "b  &  c"],
            false
        )))
    );
}
