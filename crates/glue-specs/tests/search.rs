use std::collections::BTreeMap;

use glue_3gpp::Catalog;
use glue_specs::{
    build_entries, score_entry, search_entries, search_entries_with, ArchiveFile, SearchOptions,
    SpecEntry, DEFAULT_CUTOFF,
};

const LEGACY_FILES: [&str; 4] = [
    "33328-h10.pdf",
    "33328-i00.pdf",
    "33116-h00.pdf",
    "33116-h00 (1).pdf",
];

fn fixture_catalog() -> Catalog {
    Catalog::from_json_str(
        r#"{
            "specs": {
                "33.328": {
                    "type": "TS",
                    "number": "33.328",
                    "title": "IP Multimedia Subsystem (IMS) media plane security"
                },
                "33.116": {
                    "type": "TS",
                    "number": "33.116",
                    "title": "Security Assurance Specification (SCAS) for the MME network product class"
                },
                "28.541": {
                    "type": "TS",
                    "number": "28.541",
                    "title": "Management and orchestration"
                },
                "33.129-1": {
                    "type": "TS",
                    "number": "33.129-1",
                    "title": "Part 1"
                }
            }
        }"#,
    )
    .expect("test catalog is valid JSON")
}

fn entries_with_catalog(names: &[&str], catalog: &Catalog) -> Vec<SpecEntry> {
    let files: Vec<ArchiveFile> = names
        .iter()
        .enumerate()
        .map(|(index, name)| ArchiveFile::new(*name, index as u64 + 1, index as f64 + 1.0))
        .collect();
    build_entries(files, catalog)
}

fn fixture_entries(names: &[&str]) -> Vec<SpecEntry> {
    entries_with_catalog(names, &fixture_catalog())
}

fn by_name(entries: &[SpecEntry]) -> BTreeMap<&str, &SpecEntry> {
    entries
        .iter()
        .map(|entry| (entry.filename.as_str(), entry))
        .collect()
}

fn filenames(entries: &[SpecEntry]) -> Vec<&str> {
    entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect()
}

#[test]
fn score_tiers_match_legacy_exact_values() {
    let entries = fixture_entries(&["33328-h10.pdf", "33129-1-010.pdf", "33116-h00.pdf"]);
    let map = by_name(&entries);
    let h10 = map["33328-h10.pdf"];
    let multipart = map["33129-1-010.pdf"];

    let cases: [(&SpecEntry, &str, f64); 15] = [
        (h10, "", 1.0),
        (h10, "   ", 1.0),
        (h10, "33.328", 130.0),
        (h10, " 33328 ", 130.0),
        (h10, "33_328", 130.0),
        (h10, "33", 120.0),
        (multipart, "33.129-1", 130.0),
        (multipart, "331291", 130.0),
        (multipart, "33129", 120.0),
        (h10, "33328h10", 110.0),
        (h10, "h10", 110.0),
        (h10, "33328 h10", 110.0),
        (h10, "Media plane", 105.0),
        (h10, "TS 33", 100.0),
        (h10, "-", 95.0),
    ];
    for (entry, query, expected) in cases {
        assert_eq!(
            score_entry(entry, query),
            expected,
            "query {query:?} on {}",
            entry.filename
        );
    }

    let numeric_fuzzy = score_entry(h10, "33.329");
    assert!(
        numeric_fuzzy > 0.0 && numeric_fuzzy <= 80.0,
        "numeric fuzzy {numeric_fuzzy}"
    );
    let text_fuzzy = score_entry(h10, "zzzz");
    assert!((0.0..=100.0).contains(&text_fuzzy));
    let typo_fuzzy = score_entry(h10, "multimeda");
    assert!(
        typo_fuzzy > 0.0 && typo_fuzzy <= 100.0,
        "typo fuzzy {typo_fuzzy}"
    );
}

#[test]
fn numeric_search_title_and_filters_match_legacy_fixture() {
    let entries = fixture_entries(&LEGACY_FILES);

    let numeric = search_entries(&entries, "33.328", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&numeric), ["33328-i00.pdf", "33328-h10.pdf"]);

    let title = search_entries(&entries, "SCAS MME", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&title), ["33116-h00.pdf", "33116-h00 (1).pdf"]);
    assert!(title
        .iter()
        .all(|entry| entry.title.starts_with("Security Assurance Specification")));

    let latest = search_entries(&entries, "", true, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&latest), ["33116-h00.pdf", "33328-i00.pdf"]);

    let release_17 = search_entries(&entries, "", false, Some(17), DEFAULT_CUTOFF);
    assert!(release_17.iter().all(|entry| entry.release == Some(17)));
    assert_eq!(
        filenames(&release_17),
        ["33116-h00.pdf", "33116-h00 (1).pdf", "33328-h10.pdf"]
    );

    let latest_17 = search_entries(&entries, "", true, Some(17), DEFAULT_CUTOFF);
    assert_eq!(filenames(&latest_17), ["33116-h00.pdf"]);

    let release_17_query = search_entries(&entries, "33.328", false, Some(17), DEFAULT_CUTOFF);
    assert_eq!(filenames(&release_17_query), ["33328-h10.pdf"]);

    let latest_18_query = search_entries(&entries, "33.328", true, Some(18), DEFAULT_CUTOFF);
    assert_eq!(filenames(&latest_18_query), ["33328-i00.pdf"]);

    let whitespace = search_entries(&entries, "   \t ", false, None, DEFAULT_CUTOFF);
    let empty = search_entries(&entries, "", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&whitespace), filenames(&empty));
}

#[test]
fn duplicate_rank_breaks_equal_score_ties() {
    let entries = fixture_entries(&LEGACY_FILES);
    let result = search_entries(&entries, "33.116", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&result), ["33116-h00.pdf", "33116-h00 (1).pdf"]);
}

#[test]
fn results_rank_by_tier_using_legacy_score_key() {
    let catalog = Catalog::from_json_str(
        r#"{
            "specs": {
                "33.116": {
                    "type": "target phrase",
                    "number": "33.116",
                    "title": "unrelated"
                },
                "33.328": {
                    "type": "TS",
                    "number": "33.328",
                    "title": "target phrase overview"
                }
            }
        }"#,
    )
    .unwrap();
    let entries = entries_with_catalog(
        &["33116-h00.pdf", "33328-h00.pdf", "target-phrase.pdf"],
        &catalog,
    );
    let map = by_name(&entries);
    assert_eq!(
        score_entry(map["target-phrase.pdf"], "target phrase"),
        110.0
    );
    assert_eq!(score_entry(map["33328-h00.pdf"], "target phrase"), 105.0);
    assert_eq!(score_entry(map["33116-h00.pdf"], "target phrase"), 100.0);

    let result = search_entries(&entries, "target phrase", false, None, DEFAULT_CUTOFF);
    assert_eq!(
        filenames(&result),
        ["target-phrase.pdf", "33328-h00.pdf", "33116-h00.pdf"]
    );
}

#[test]
fn search_options_and_custom_cutoff_apply() {
    let entries = fixture_entries(&LEGACY_FILES);
    let options = SearchOptions {
        query: "Media plane",
        latest_only: false,
        release: None,
        cutoff: 105.0,
    };
    let included = search_entries_with(&entries, options);
    assert_eq!(filenames(&included), ["33328-i00.pdf", "33328-h10.pdf"]);

    let excluded = search_entries_with(
        &entries,
        SearchOptions {
            cutoff: 105.5,
            ..options
        },
    );
    assert!(excluded.is_empty());

    let only_latest = search_entries_with(
        &entries,
        SearchOptions {
            query: "Media plane",
            latest_only: true,
            ..SearchOptions::default()
        },
    );
    assert_eq!(filenames(&only_latest), ["33328-i00.pdf"]);
}

#[test]
fn effective_cutoff_is_85_for_long_numeric_and_70_for_short() {
    let short_entries = fixture_entries(&["1234-h00.pdf", "1323-h00.pdf"]);
    let short_map = by_name(&short_entries);
    assert_eq!(score_entry(short_map["1234-h00.pdf"], "123"), 120.0);
    assert_eq!(score_entry(short_map["1323-h00.pdf"], "123"), 75.0);
    let short = search_entries(&short_entries, "123", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&short), ["1234-h00.pdf", "1323-h00.pdf"]);

    let long_entries = fixture_entries(&["1234-h00.pdf", "1235-h00.pdf"]);
    let long_map = by_name(&long_entries);
    assert_eq!(score_entry(long_map["1234-h00.pdf"], "1234"), 130.0);
    assert_eq!(score_entry(long_map["1235-h00.pdf"], "1234"), 75.0);
    let long = search_entries(&long_entries, "1234", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&long), ["1234-h00.pdf"]);
}

fn doc_key_filename(doc_key: &str) -> String {
    let digits: String = doc_key.chars().filter(char::is_ascii_digit).collect();
    format!("{digits}-h00.pdf")
}

#[test]
fn numeric_typo_fallback_returns_top_20_deterministically() {
    let doc_keys = [
        "13.999", "23.999", "30.999", "31.999", "32.999", "34.999", "35.999", "36.999", "37.999",
        "38.999", "39.999", "43.999", "53.999", "63.999", "73.999", "83.999", "93.999", "33.199",
        "33.299", "33.399", "33.499", "33.599", "33.699", "33.799", "33.899",
    ];
    let names: Vec<String> = doc_keys.iter().map(|key| doc_key_filename(key)).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let entries = entries_with_catalog(&name_refs, &Catalog::empty());
    assert_eq!(entries.len(), 25);
    assert!(entries
        .iter()
        .all(|entry| score_entry(entry, "33.999") == 80.0));

    let result = search_entries(&entries, "33.999", false, None, DEFAULT_CUTOFF);
    assert_eq!(result.len(), 20);
    assert!(result
        .iter()
        .all(|entry| score_entry(entry, "33.999") >= DEFAULT_CUTOFF));
    let keys: Vec<_> = result.iter().map(SpecEntry::sort_key).collect();
    let mut sorted_keys = keys.clone();
    sorted_keys.sort();
    assert_eq!(keys, sorted_keys);

    for _ in 0..3 {
        let repeated = search_entries(&entries, "33.999", false, None, DEFAULT_CUTOFF);
        assert_eq!(filenames(&result), filenames(&repeated));
    }
}

#[test]
fn unparsed_entries_are_included_and_sort_last() {
    let entries = fixture_entries(&["33328-h10.pdf", "misc-33328.pdf"]);
    let map = by_name(&entries);
    let unparsed = map["misc-33328.pdf"];
    assert!(unparsed.doc_key.is_empty());
    assert_eq!(unparsed.sort_key().0, "~");

    let by_name_only = search_entries(&entries, "misc", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&by_name_only), ["misc-33328.pdf"]);
    assert_eq!(score_entry(unparsed, "misc"), 110.0);

    let combined = search_entries(&entries, "33328", false, None, DEFAULT_CUTOFF);
    assert_eq!(filenames(&combined), ["33328-h10.pdf", "misc-33328.pdf"]);
}

#[test]
fn docx_fallback_entry_is_latest_and_searchable_by_title() {
    let entries = fixture_entries(&["33328-h10.pdf", "33328-i00.pdf", "33328-j00.docx"]);
    let latest = search_entries(&entries, "33.328", true, None, DEFAULT_CUTOFF);
    assert_eq!(latest.len(), 1);
    let newest = &latest[0];
    assert_eq!(newest.filename, "33328-j00.docx");
    assert_eq!(newest.format, "docx");
    assert!(newest.fallback);
    assert_eq!(
        newest.title,
        "IP Multimedia Subsystem (IMS) media plane security"
    );
    assert_eq!(newest.url, "/static/33328-j00.docx");

    let title = search_entries(&entries, "IMS media", false, None, DEFAULT_CUTOFF);
    assert!(title.iter().any(|entry| entry.filename == "33328-j00.docx"));
}

#[test]
fn search_order_is_deterministic_across_repeated_runs() {
    let entries = fixture_entries(&LEGACY_FILES);
    for query in ["", "33.328", "SCAS MME", "zzzz"] {
        let first = filenames(&search_entries(
            &entries,
            query,
            false,
            None,
            DEFAULT_CUTOFF,
        ))
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        for _ in 0..4 {
            let repeated = filenames(&search_entries(
                &entries,
                query,
                false,
                None,
                DEFAULT_CUTOFF,
            ))
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            assert_eq!(first, repeated, "query {query:?}");
        }
    }
}
