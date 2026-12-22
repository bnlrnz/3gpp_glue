//! Organisation name normalization, qualifier stripping and candidate keys
//! (P4-03), ported from `gpp_stats/resolve/entities.py` and
//! `ownership._candidates`.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

/// Legal forms and geographic qualifiers that may trail a company name.
///
/// Kept identical to `gpp_stats.resolve.ownership._STOPWORDS`.
pub const STOPWORDS: &[&str] = &[
    "inc",
    "ltd",
    "limited",
    "corp",
    "corporation",
    "plc",
    "gmbh",
    "ag",
    "se",
    "oy",
    "ab",
    "as",
    "sa",
    "nv",
    "bv",
    "co",
    "company",
    "llc",
    "kk",
    "sas",
    "sarl",
    "spa",
    "srl",
    "group",
    "holding",
    "holdings",
    "the",
    "germany",
    "india",
    "uk",
    "france",
    "us",
    "china",
    "japan",
    "korea",
    "sweden",
    "finland",
    "europe",
    "international",
    "technologies",
    "technology",
    "communications",
    "telecom",
    "mobile",
    "electronics",
    "networks",
    "network",
];

static STOPWORD_SET: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| STOPWORDS.iter().copied().collect());

/// Qualifier regexes stripped by [`base_name`], in the exact legacy order.
static QUALIFIERS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        Regex::new(
            r"\s+(germany|india|uk|france|us|united states|china|japan|korea|sweden|finland).*$",
        )
        .expect("valid qualifier regex"),
        Regex::new(
            r"\s+(r&d|research|institute|lab|limited|ltd|inc|corporation|corp|co\.?|company|gmbh|ag|se|plc|oy).*$",
        )
        .expect("valid qualifier regex"),
        Regex::new(
            r"\s+(communications|telecommunications|telecom|mobile|electronics|technologies|technology).*$",
        )
        .expect("valid qualifier regex"),
    ]
});

/// Normalize an organisation name: lowercase, replace any run of characters
/// outside `[0-9a-z&]` with a single space, collapse whitespace and trim.
pub fn normalize_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut pending_space = false;
    for ch in lower.chars() {
        if ch.is_ascii_digit() || ch.is_ascii_lowercase() || ch == '&' {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Strip geographic and legal qualifiers: `Nokia Germany` -> `nokia`.
pub fn base_name(name: &str) -> String {
    let mut result = normalize_name(name);
    for pattern in QUALIFIERS.iter() {
        result = pattern.replace_all(&result, "").into_owned();
    }
    result.trim().to_owned()
}

/// True when `token` is a legal/geographic stopword.
pub fn is_stopword(token: &str) -> bool {
    STOPWORD_SET.contains(token)
}

/// Candidate lookup keys for a normalized name (legacy `_candidates`):
/// the full normalized name followed by progressively shorter prefixes
/// without legal/geographic stopword tokens, deduplicated in order.
pub fn candidates(normalized: &str) -> Vec<String> {
    let tokens: Vec<&str> = normalized
        .split_whitespace()
        .filter(|token| !is_stopword(token))
        .collect();
    let mut out = vec![normalized.to_owned()];
    for i in (1..=tokens.len()).rev() {
        out.push(tokens[..i].join(" "));
    }
    let mut seen = HashSet::new();
    out.retain(|candidate| seen.insert(candidate.clone()));
    out
}
