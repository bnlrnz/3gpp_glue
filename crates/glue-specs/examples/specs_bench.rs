//! Repeatable 50,000-entry Specs build/search/memory benchmark.
//!
//! Run with:
//!   cargo run --release -p glue-specs --example specs_bench
//!
//! The synthetic corpus is 10,000 documents across series 21..=38 with five
//! release versions each (`g00`, `h10`, `i20`, `j30`, `k40`). No external
//! network, files, or fixtures are needed. Metrics are printed as
//! `specs_bench key=value` lines; timing goals are measured, not hard failures.

use std::collections::BTreeMap;
use std::time::Instant;

use glue_3gpp::{Catalog, CatalogEntry};
use glue_specs::{build_entries, search_entries, ArchiveFile, SpecEntry, DEFAULT_CUTOFF};

const DOC_COUNT: usize = 10_000;
const VERSIONS_PER_DOC: usize = 5;
const ENTRY_COUNT: usize = DOC_COUNT * VERSIONS_PER_DOC;
const QUERY_ITERATIONS: usize = 20;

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

const QUERIES: [&str; 5] = ["33.117", "33.1", "33117k40", "mobility", "mobilty"];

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
        source: Some("specs_bench synthetic corpus".to_owned()),
        series,
        specs,
    };
    (files, catalog)
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn read_rss_kib() -> (u64, u64) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0);
    };
    let mut peak = 0;
    let mut current = 0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            current = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    (peak, current)
}

fn search_results(entries: &[SpecEntry], query: &str) -> Vec<SpecEntry> {
    search_entries(entries, query, false, None, DEFAULT_CUTOFF)
}

fn main() {
    let process_start = Instant::now();
    let (files, catalog) = generate_corpus();
    let build_start = Instant::now();
    let entries = build_entries(files, &catalog);
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(entries.len(), ENTRY_COUNT);
    let latest_count = entries.iter().filter(|entry| entry.latest).count();
    let duplicate_count = entries.iter().filter(|entry| entry.duplicate).count();
    assert_eq!(latest_count, DOC_COUNT);
    assert_eq!(duplicate_count, 0);

    let known_latest = entries
        .iter()
        .find(|entry| entry.filename == "33117-k40.pdf")
        .expect("synthetic latest entry 33117-k40.pdf");
    assert!(known_latest.latest);
    assert_eq!(known_latest.doc_key, "33.117");
    assert_eq!(known_latest.release, Some(20));
    assert_eq!(known_latest.version.as_deref(), Some("20.4.0"));

    let known_release = entries
        .iter()
        .find(|entry| entry.filename == "33117-h10.pdf")
        .expect("synthetic release entry 33117-h10.pdf");
    assert!(!known_release.latest);
    assert_eq!(known_release.release, Some(17));
    assert_eq!(known_release.release_label, "Rel-17");

    println!(
        "specs_bench entries={ENTRY_COUNT} build_ms={build_ms:.3} latest={latest_count} duplicates={duplicate_count}"
    );

    let known_results = search_results(&entries, "33.117");
    assert_eq!(known_results.len(), VERSIONS_PER_DOC);
    assert_eq!(known_results[0].filename, "33117-k40.pdf");
    let latest_known = search_entries(&entries, "33.117", true, None, DEFAULT_CUTOFF);
    assert_eq!(latest_known.len(), 1);
    assert_eq!(latest_known[0].filename, "33117-k40.pdf");

    for query in QUERIES {
        let mut durations = Vec::with_capacity(QUERY_ITERATIONS);
        let mut result_count = 0;
        for _ in 0..QUERY_ITERATIONS {
            let start = Instant::now();
            let results = search_results(&entries, query);
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            assert!(
                !results.is_empty(),
                "benchmark query {query:?} returned no results"
            );
            result_count = results.len();
            durations.push(elapsed_ms);
        }
        durations.sort_by(f64::total_cmp);
        let p50 = percentile(&durations, 0.50);
        let p95 = percentile(&durations, 0.95);
        println!(
            "specs_bench entries={ENTRY_COUNT} build_ms={build_ms:.3} query={query} iterations={QUERY_ITERATIONS} p50_ms={p50:.3} p95_ms={p95:.3} results={result_count}"
        );
    }

    let process_ms = process_start.elapsed().as_secs_f64() * 1000.0;
    let (peak_kib, current_kib) = read_rss_kib();
    println!(
        "specs_bench entries={ENTRY_COUNT} rss_peak_kib={peak_kib} rss_current_kib={current_kib} process_ms={process_ms:.3}"
    );
}
