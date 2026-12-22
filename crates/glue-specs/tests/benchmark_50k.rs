//! Correctness and non-brittle 50k-entry smoke test mirroring the repeatable
//! `specs_bench` example corpus. Timing is only a generous runaway guard; the
//! measured benchmark output lives in the example.

use std::collections::BTreeMap;
use std::time::Instant;

use glue_3gpp::{Catalog, CatalogEntry};
use glue_specs::{build_entries, search_entries, ArchiveFile, DEFAULT_CUTOFF};

const DOC_COUNT: usize = 10_000;
const VERSIONS_PER_DOC: usize = 5;
const ENTRY_COUNT: usize = DOC_COUNT * VERSIONS_PER_DOC;
const VERSION_CODES: [&str; VERSIONS_PER_DOC] = ["g00", "h10", "i20", "j30", "k40"];
const TOPICS: [&str; 8] = [
    "security",
    "mobility",
    "management",
    "radio",
    "charging",
    "analytics",
    "ims",
    "assurance",
];

fn generate_corpus() -> (Vec<ArchiveFile>, Catalog) {
    let mut files = Vec::with_capacity(ENTRY_COUNT);
    let mut specs = BTreeMap::new();
    let series: Vec<String> = (21..=38).map(|number| number.to_string()).collect();

    for doc_index in 0..DOC_COUNT {
        let series_number = 21 + doc_index % 18;
        let document_number = 1 + doc_index / 18;
        let doc_key = format!("{series_number}.{document_number:03}");
        let topic = TOPICS[doc_index % TOPICS.len()];
        let release_number = 17 + (doc_index % 4);
        let title =
            format!("Synthetic {topic} specification title for {doc_key} release {release_number}");
        specs.insert(
            doc_key.clone(),
            CatalogEntry::new("TS", doc_key.clone(), title, series_number.to_string()),
        );

        let digits = format!("{series_number}{document_number:03}");
        for (version_index, code) in VERSION_CODES.iter().enumerate() {
            let filename = format!("{digits}-{code}.pdf");
            let size = 10_000 + ((doc_index * 7 + version_index * 13) as u64 % 50_000);
            let mtime = 1_700_000_000.0 + (doc_index * 5 + version_index) as f64;
            files.push(ArchiveFile::new(filename, size, mtime));
        }
    }

    let catalog = Catalog {
        generated_at: Some("2026-01-01T00:00:00+00:00".to_owned()),
        source: Some("benchmark_50k synthetic corpus".to_owned()),
        series,
        specs,
    };
    (files, catalog)
}

#[test]
fn fifty_thousand_entries_build_and_search_correctness() {
    let start = Instant::now();
    let (files, catalog) = generate_corpus();
    let entries = build_entries(files, &catalog);

    assert_eq!(entries.len(), ENTRY_COUNT);
    assert_eq!(
        entries.iter().filter(|entry| entry.latest).count(),
        DOC_COUNT
    );
    assert_eq!(entries.iter().filter(|entry| entry.duplicate).count(), 0);

    let latest_known = entries
        .iter()
        .find(|entry| entry.filename == "33117-k40.pdf")
        .expect("known synthetic latest entry");
    assert!(latest_known.latest);
    assert_eq!(latest_known.doc_key, "33.117");
    assert_eq!(latest_known.release, Some(20));

    let release_known = entries
        .iter()
        .find(|entry| entry.filename == "33117-h10.pdf")
        .expect("known synthetic release entry");
    assert!(!release_known.latest);
    assert_eq!(release_known.release, Some(17));
    assert_eq!(release_known.release_label, "Rel-17");
    assert_eq!(
        release_known.title,
        "Synthetic charging specification title for 33.117 release 17"
    );

    let exact = search_entries(&entries, "33.117", false, None, DEFAULT_CUTOFF);
    assert_eq!(exact.len(), VERSIONS_PER_DOC);
    assert_eq!(exact[0].filename, "33117-k40.pdf");

    let latest = search_entries(&entries, "33.117", true, None, DEFAULT_CUTOFF);
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].filename, "33117-k40.pdf");

    let compact = search_entries(&entries, "33117k40", true, None, DEFAULT_CUTOFF);
    assert_eq!(compact.len(), 1);
    assert_eq!(compact[0].filename, "33117-k40.pdf");

    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 30,
        "50k correctness smoke unexpectedly slow: {elapsed:?}"
    );
}
