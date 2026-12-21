//! Search scoring, filtering and ranking for Specs entries.
//!
//! The tiered scoring rules, numeric-query detection, release/latest filters,
//! effective cutoff, numeric typo fallback and final sort key mirror the
//! legacy Spec Butler `score_entry`/`search_entries` behavior.
//!
//! ## Fuzzy matching approximation
//!
//! Legacy used Python `thefuzz` (`WRatio` and `token_set_ratio`, backed by
//! RapidFuzz) when installed and fell back to `difflib.SequenceMatcher.ratio()`.
//! This module uses a deterministic pure-Rust approximation built on
//! [`strsim::normalized_levenshtein`], taking the maximum of:
//!
//! - the normalized Levenshtein similarity of the lowercased full strings;
//! - a token-set ratio over lowercased alphanumeric tokens (query tokens that
//!   are all present in the text score 100);
//! - the average per-query-token best token similarity (so a single-word typo
//!   still matches a similar word in a longer title).
//!
//! Scores are in `0..=100`. Exact/contains/compact tiers and the numeric score
//! cap are exact, so ranking, filters and cutoffs match legacy behavior even
//! though individual fuzzy scores are not bit-identical to RapidFuzz.

use std::collections::BTreeSet;
use std::path::Path;

use strsim::normalized_levenshtein;

use crate::index::SpecEntry;

/// Legacy default minimum score for `search_entries`.
pub const DEFAULT_CUTOFF: f64 = 70.0;

/// Options for [`search_entries_with`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchOptions<'a> {
    /// Free-form query; trimmed before scoring.
    pub query: &'a str,
    /// Keep only entries marked `latest`.
    pub latest_only: bool,
    /// Keep only entries with this release.
    pub release: Option<u32>,
    /// Minimum score (legacy default [`DEFAULT_CUTOFF`]).
    pub cutoff: f64,
}

impl Default for SearchOptions<'_> {
    fn default() -> Self {
        Self {
            query: "",
            latest_only: false,
            release: None,
            cutoff: DEFAULT_CUTOFF,
        }
    }
}

/// Remove all non-ASCII digits from `value`.
fn digits_only(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).collect()
}

/// Lowercase `value` and remove whitespace, `.`, `-`, `_` and `/`.
fn compact(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '.' | '-' | '_' | '/'))
        .collect()
}

/// Legacy `_numeric_like`: a number, or an archive-style name ending in a
/// letter plus two digits (optionally surrounded by whitespace).
fn is_numeric_like(query: &str) -> bool {
    if !query.chars().any(|ch| ch.is_ascii_digit()) {
        return false;
    }
    if !query.chars().any(|ch| ch.is_ascii_alphabetic()) {
        return true;
    }
    let bytes = query.trim().as_bytes();
    bytes.len() >= 3
        && bytes[bytes.len() - 3].is_ascii_alphabetic()
        && bytes[bytes.len() - 2].is_ascii_digit()
        && bytes[bytes.len() - 1].is_ascii_digit()
}

/// Legacy `doc_digits`: digits of the parsed doc key, or digits of the file
/// stem for unparsed filenames.
fn entry_doc_digits(entry: &SpecEntry) -> String {
    if !entry.doc_key.is_empty() {
        return digits_only(&entry.doc_key);
    }
    let stem = Path::new(&entry.filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(&entry.filename);
    digits_only(stem)
}

fn ratio(left: &str, right: &str) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    (normalized_levenshtein(left, right) * 100.0).clamp(0.0, 100.0)
}

fn tokenize(value: &str) -> BTreeSet<String> {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn token_set_ratio(left: &str, right: &str) -> f64 {
    let left_tokens = tokenize(left);
    let right_tokens = tokenize(right);
    if left_tokens.is_empty() || right_tokens.is_empty() {
        return 0.0;
    }
    let intersection: Vec<&str> = left_tokens
        .intersection(&right_tokens)
        .map(String::as_str)
        .collect();
    if intersection.is_empty() {
        return 0.0;
    }
    let common = intersection.join(" ");
    let left_joined = left_tokens
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let right_joined = right_tokens
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    ratio(&common, &left_joined).max(ratio(&common, &right_joined))
}

fn token_match_score(left: &str, right: &str) -> f64 {
    let left_tokens = tokenize(left);
    let right_tokens = tokenize(right);
    if left_tokens.is_empty() || right_tokens.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for left_token in &left_tokens {
        let best = right_tokens
            .iter()
            .map(|right_token| ratio(left_token, right_token))
            .fold(0.0, f64::max);
        total += best;
    }
    total / left_tokens.len() as f64
}

/// Deterministic pure-Rust approximation of legacy WRatio/token-set fuzzy
/// scoring (see module docs).
fn fuzzy_score(query: &str, text: &str) -> f64 {
    if query.is_empty() || text.is_empty() {
        return 0.0;
    }
    let query = query.to_lowercase();
    let text = text.to_lowercase();
    let direct = ratio(&query, &text);
    let token_set = token_set_ratio(&query, &text);
    let token_match = token_match_score(&query, &text);
    direct.max(token_set).max(token_match).clamp(0.0, 100.0)
}

/// Score one entry against a query. Higher is better.
///
/// Tiers match legacy `score_entry`:
///
/// - empty/whitespace query: `1.0`;
/// - numeric exact doc digits: `130.0`;
/// - numeric doc digits substring: `120.0`;
/// - compacted query in compacted filename: `110.0`;
/// - query in title: `105.0`;
/// - query in document number: `100.0`;
/// - query in filename: `95.0`;
/// - numeric fuzzy approximation capped at `80.0`;
/// - otherwise the best fuzzy title/doc-number/filename score.
pub fn score_entry(entry: &SpecEntry, query: &str) -> f64 {
    let query = query.trim();
    if query.is_empty() {
        return 1.0;
    }

    let query_lower = query.to_lowercase();
    let query_digits = digits_only(query);
    let query_compact = compact(query);
    let numeric_query = is_numeric_like(query);

    if numeric_query && !query_digits.is_empty() {
        let entry_digits = entry_doc_digits(entry);
        if query_digits == entry_digits {
            return 130.0;
        }
        if entry_digits.contains(&query_digits) {
            return 120.0;
        }
    }
    if !query_compact.is_empty() && compact(&entry.filename).contains(&query_compact) {
        return 110.0;
    }
    if entry.title.to_lowercase().contains(&query_lower) {
        return 105.0;
    }
    if entry.doc_number.to_lowercase().contains(&query_lower) {
        return 100.0;
    }
    if entry.filename.to_lowercase().contains(&query_lower) {
        return 95.0;
    }

    if numeric_query {
        // Never fuzzy-match a number against title words. Keep numeric fuzzy
        // scores below the primary 85 cutoff so a typo only falls back when no
        // exact/compact match exists.
        let entry_digits = entry_doc_digits(entry);
        let fuzzy = fuzzy_score(&query_digits, &entry_digits)
            .max(fuzzy_score(query, &entry.filename) * 0.9);
        return fuzzy.min(80.0);
    }

    let title_score = fuzzy_score(query, &entry.title);
    let doc_score = fuzzy_score(query, &entry.doc_number);
    let filename_score = fuzzy_score(query, &entry.filename) * 0.9;
    title_score.max(doc_score).max(filename_score)
}

/// Filter and rank entries like legacy `search_entries`.
///
/// Filters apply before scoring: `release` equality first, then `latest_only`.
/// An empty trimmed query returns all selected entries sorted by the legacy
/// entry sort key. Otherwise entries at or above the effective cutoff
/// (`max(cutoff, 85.0)` for numeric queries with at least four digits) are
/// ranked by `(-score, legacy entry sort key)`. When that set is empty for a
/// numeric query, the top 20 entries scoring at least `cutoff` are used
/// instead (and then re-sorted by the final key).
pub fn search_entries(
    entries: &[SpecEntry],
    query: &str,
    latest_only: bool,
    release: Option<u32>,
    cutoff: f64,
) -> Vec<SpecEntry> {
    search_entries_with(
        entries,
        SearchOptions {
            query,
            latest_only,
            release,
            cutoff,
        },
    )
}

/// Options-taking variant of [`search_entries`].
pub fn search_entries_with(entries: &[SpecEntry], options: SearchOptions<'_>) -> Vec<SpecEntry> {
    let mut selected: Vec<&SpecEntry> = entries.iter().collect();
    if let Some(release) = options.release {
        selected.retain(|entry| entry.release == Some(release));
    }
    if options.latest_only {
        selected.retain(|entry| entry.latest);
    }

    let query = options.query.trim();
    if query.is_empty() {
        selected.sort_by_key(|entry| entry.sort_key());
        return selected.into_iter().cloned().collect();
    }

    let query_digits = digits_only(query);
    let numeric_query = is_numeric_like(query);
    let effective_cutoff = if numeric_query && query_digits.len() >= 4 {
        options.cutoff.max(85.0)
    } else {
        options.cutoff
    };

    let scored: Vec<(f64, &SpecEntry)> = selected
        .into_iter()
        .map(|entry| (score_entry(entry, query), entry))
        .collect();
    let mut filtered: Vec<(f64, &SpecEntry)> = scored
        .iter()
        .copied()
        .filter(|(score, _)| *score >= effective_cutoff)
        .collect();

    if filtered.is_empty() && numeric_query {
        let mut fallback: Vec<(f64, &SpecEntry)> = scored
            .iter()
            .copied()
            .filter(|(score, _)| *score >= options.cutoff)
            .collect();
        fallback.sort_by(|left, right| right.0.total_cmp(&left.0));
        fallback.truncate(20);
        filtered = fallback;
    }

    filtered.sort_by(|(left_score, left_entry), (right_score, right_entry)| {
        right_score
            .total_cmp(left_score)
            .then_with(|| left_entry.sort_key().cmp(&right_entry.sort_key()))
    });
    filtered
        .into_iter()
        .map(|(_, entry)| entry.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_like_detection_matches_legacy_table() {
        let cases = [
            ("33.328", true),
            ("33328", true),
            ("33.328-h10", true),
            ("h10", true),
            ("33328h10", true),
            ("foo", false),
            ("33.328abc", false),
            ("", false),
            ("   ", false),
            (" 33.328-h10 ", true),
            ("33.129-1", true),
            ("TS 33", false),
            ("33.328abc12", true),
        ];
        for (query, expected) in cases {
            assert_eq!(is_numeric_like(query), expected, "{query:?}");
        }
    }

    #[test]
    fn fuzzy_score_handles_empty_and_bounds() {
        assert_eq!(fuzzy_score("", "title"), 0.0);
        assert_eq!(fuzzy_score("query", ""), 0.0);
        assert_eq!(fuzzy_score("", ""), 0.0);
        assert_eq!(fuzzy_score("security", "Security"), 100.0);
        for score in [
            fuzzy_score(
                "scas mme",
                "Security Assurance Specification (SCAS) for the MME network",
            ),
            fuzzy_score("multimeda", "IP Multimedia Subsystem"),
            fuzzy_score("zzzz", "IP Multimedia"),
        ] {
            assert!((0.0..=100.0).contains(&score), "{score}");
        }
    }
}
