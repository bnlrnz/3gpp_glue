//! Bridge raw TDoc *Source* cells to organisations and owner countries
//! (P4-04), ported from `gpp_stats/resolve/source_bridge.py`.
//!
//! A Source cell may list several organisations (`"Huawei, HiSilicon"`), a
//! single organisation whose legal suffix contains a comma (`"vivo Mobile
//! Communication Co., Ltd."`), or a functional role (`"SA WG3 Chair"`).
//! [`split_sources`] splits such a cell into individual organisations and
//! [`classify_part`] classifies each part as a company (with an owner country
//! from the P4-03 resolver) or an institution (no country, excluded from
//! country charts).
//!
//! Attribution weight downstream is `1 / len(parts)` per TDoc. It is not baked
//! into classification: [`classify_part`] returns `weight = 1.0` (a lone part)
//! and [`resolve_sources`] sets each part's weight to `1 / len(parts)`.
//!
//! [`company_key`] is the grouping key shared by TDoc Source parts and portal
//! attendance org names. It is deliberately distinct from
//! [`OrgInfo::canonical`], which preserves the part's own display form
//! (`HiSilicon` stays `HiSilicon` and keys to `hisilicon`; Huawei and
//! HiSilicon are separate entities).

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::entities::{base_name, candidates, normalize_name};
use super::labels::canonical_country;
use super::ownership::{resolve_v1, seed_key, seed_normalized};

/// Kind value for a company part.
pub const KIND_COMPANY: &str = "company";
/// Kind value for an institution part.
pub const KIND_INSTITUTION: &str = "institution";
/// Resolution method for an institution part.
pub const METHOD_INSTITUTION: &str = "institution";

/// Tokens that make up a legal-form suffix. A comma/semicolon fragment
/// consisting solely of these belongs to the previous organisation, e.g. the
/// `Ltd.` in `vivo Mobile Communication Co., Ltd.`.
pub const LEGAL_SUFFIX_TOKENS: &[&str] = &[
    "ltd",
    "limited",
    "inc",
    "incorporated",
    "corp",
    "corporation",
    "co",
    "company",
    "gmbh",
    "ag",
    "kg",
    "kgaa",
    "ohg",
    "plc",
    "llc",
    "llp",
    "lp",
    "pty",
    "bv",
    "nv",
    "sa",
    "sarl",
    "sas",
    "spa",
    "srl",
    "oy",
    "ab",
    "as",
    "se",
    "kk",
    "gk",
    "sdn",
    "bhd",
    "pte",
];

/// Functional roles: chair/secretary roles anywhere in a part.
pub static FUNCTIONAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(chair|secretary|vice[\s-]?chair)").expect("valid functional-role regex")
});

/// Shorthand group codes such as `SA3`, `RAN2`, `CT1`, `TSG SA`, `SA WG3`.
pub static GROUP_CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(SA|TSG|WG|RAN|CT)\d*(\s|$)").expect("valid group-code regex")
});

/// Known institutions / SDOs, by normalised name or normalised prefix.
/// These are institutions even where the seed lists them with country
/// `International`.
pub const INSTITUTION_NAMES: &[&str] = &[
    "ietf",
    "gcf",
    "sa3 li",
    "not treated",
    "mcc",
    "mobile competence centre",
    "mobile competence center",
    "etsi",
    "european telecommunications standards institute",
    "gsma",
    "gsm association",
    "itu",
    "itu t",
    "international telecommunication union",
    "3gpp",
    "sa wg",
    "tsg sa",
];

/// Normalised prefixes that identify known institutions.
pub const INSTITUTION_PREFIXES: &[&str] = &[
    "mcc",
    "mobile competence centre",
    "mobile competence center",
    "etsi",
    "gsma",
    "gsm association",
    "itu t",
    "itu",
    "3gpp",
    "sa wg",
];

/// Grouping aliases applied in [`company_key`]: subsidiary/parent and variant
/// names that denote one company. Huawei and HiSilicon are deliberately NOT
/// aliased: related, but handled as separate entities. The BSI variants are
/// one German federal office.
pub const GROUP_ALIASES: &[(&str, &str)] = &[
    ("radix security", "montsecure"),
    ("radix", "montsecure"),
    ("docomo", "ntt docomo"),
    ("xidian", "xidian university"),
    ("pml", "purple mountain laboratories"),
    ("home offi", "home office"),
    ("tim", "telecom italia"),
    ("telecom italia mobile", "telecom italia"),
    ("charter", "charter communications"),
    ("china telecommunications", "china telecom"),
    ("china telecommunications corp", "china telecom"),
    ("china telecomunication corp", "china telecom"),
    ("bsi de", "bsi"),
    ("bsi germany", "bsi"),
    ("federal office for information security bsi", "bsi"),
    ("federal office for information security", "bsi"),
];

/// A lone geographic fragment after a company name belongs to that company
/// (`"InterDigital, Europe, Ltd."`), not to a phantom `Europe`.
pub const GEOGRAPHIC_FRAGMENTS: &[&str] = &["europe", "international", "global", "worldwide"];

/// Source cells sometimes contain a bare TDoc number instead of a company
/// (`"C4-224418"`, `"S2-2306210"`): junk, never an organisation.
pub static TDOC_JUNK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]+[0-9]+-[0-9]+$").expect("valid TDoc junk regex"));

static COMPRESSED_TDOC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]{2,4}[0-9]{5,}$").expect("valid compressed TDoc regex"));

static WAS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\[was:[^\]]*\]").expect("valid [was: ...] regex"));

static RAPPORTEUR_PAREN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)rapporteurs?\s*\(([^)]*)\)").expect("valid rapporteur regex")
});

static RAPPORTEUR_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\[\s*rapporteurs?\s*\]").expect("valid rapporteur bracket regex")
});

/// Classification of one Source part: company or institution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrgInfo {
    /// Trimmed original part.
    pub raw: String,
    /// Display name for grouping; preserves original casing except for seed
    /// prefix matches.
    pub canonical: String,
    /// `"company"` ([`KIND_COMPANY`]) or `"institution"` ([`KIND_INSTITUTION`]).
    pub kind: String,
    /// Owner-country display name, or `None` (unresolved or institution).
    pub country: Option<String>,
    /// Resolver method, `"institution"`, or `"unresolved"`.
    pub method: String,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Attribution weight; `1/len(parts)` when set by [`resolve_sources`].
    pub weight: f64,
}

fn is_legal_fragment(fragment: &str) -> bool {
    let normalized = normalize_name(fragment);
    let mut tokens = normalized.split_whitespace();
    let mut any = false;
    for token in tokens.by_ref() {
        any = true;
        if !LEGAL_SUFFIX_TOKENS.contains(&token) {
            return false;
        }
    }
    any
}

fn is_geographic_fragment(fragment: &str) -> bool {
    let normalized = normalize_name(fragment);
    GEOGRAPHIC_FRAGMENTS.contains(&normalized.as_str())
}

/// Split a raw TDoc Source cell into individual organisations.
///
/// Splits on commas and semicolons outside parentheses, but merges a fragment
/// that is a legal suffix (`Ltd.`, `Inc.`, `Co.`, `GmbH`, ...) or a lone
/// geographic fragment (`Europe`, ...) back onto the previous fragment.
/// `None` and empty/whitespace input yield an empty list.
pub fn split_sources(raw: Option<&str>) -> Vec<String> {
    match raw {
        Some(raw) => split_sources_str(raw),
        None => Vec::new(),
    }
}

/// Split a non-optional Source cell; see [`split_sources`].
pub fn split_sources_str(raw: &str) -> Vec<String> {
    let text = raw.trim();
    if text.is_empty() {
        return Vec::new();
    }
    // Bracket annotations ("Ericsson [was: ...]", "[Rapporteur]",
    // "[OPPO, CATT]") are not organisations: drop "[was: ...]" spans and
    // remaining brackets, and unwrap "Rapporteur (Orange)".
    let text = WAS_RE.replace_all(text, "");
    let text = RAPPORTEUR_PAREN_RE.replace_all(&text, "$1");
    let text = RAPPORTEUR_BRACKET_RE.replace_all(&text, "");
    let text = text.replace(['[', ']'], "");

    let mut fragments: Vec<String> = Vec::new();
    let mut depth: usize = 0;
    let mut current = String::new();
    for ch in text.chars() {
        if ch == '(' {
            depth += 1;
        } else if ch == ')' && depth > 0 {
            depth -= 1;
        }
        if (ch == ',' || ch == ';') && depth == 0 {
            fragments.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fragments.push(current);

    let mut parts: Vec<String> = Vec::new();
    for fragment in fragments {
        let fragment = fragment.trim();
        if fragment.is_empty() {
            continue;
        }
        if !parts.is_empty() && (is_legal_fragment(fragment) || is_geographic_fragment(fragment)) {
            if let Some(last) = parts.last_mut() {
                last.push_str(", ");
                last.push_str(fragment);
            }
        } else {
            parts.push(fragment.to_owned());
        }
    }
    parts
}

/// Display name for grouping; see [`OrgInfo::canonical`]. Preserves the
/// stripped original casing unless `key` matches the normalised name or a
/// seed/base prefix.
pub fn canonical(part: &str, key: Option<&str>) -> String {
    let stripped = part.trim();
    let Some(key) = key else {
        return stripped.to_owned();
    };
    let normalized = normalize_name(stripped);
    if normalized == key {
        return stripped.to_owned();
    }
    // Seed/base prefix match: keep the original tokens that form the seed key,
    // e.g. "Qualcomm Incorporated" -> "Qualcomm".
    if normalized.starts_with(&format!("{key} ")) {
        let n_tokens = key.split_whitespace().count();
        let candidate = stripped
            .split_whitespace()
            .take(n_tokens)
            .collect::<Vec<_>>()
            .join(" ");
        let candidate = candidate.trim_matches(|ch| ch == ' ' || ch == ',');
        if normalize_name(candidate) == key {
            return candidate.to_owned();
        }
    }
    stripped.to_owned()
}

/// True when a Source part denotes an institution or functional role rather
/// than a company.
pub fn is_institution(part: &str) -> bool {
    let stripped = part.trim();
    if TDOC_JUNK_RE.is_match(stripped) {
        return true;
    }
    let normalized = normalize_name(part);
    if normalized.starts_with("rapporteur") {
        return true;
    }
    if normalized == "ietf" || normalized.starts_with("ietf ") {
        return true;
    }
    // Compressed TDoc numbers without a dash ("S3I230421", "RP242389").
    if COMPRESSED_TDOC_RE.is_match(&normalized) {
        return true;
    }
    if FUNCTIONAL_RE.is_match(part) || GROUP_CODE_RE.is_match(stripped) {
        return true;
    }
    if INSTITUTION_NAMES.contains(&normalized.as_str()) {
        return true;
    }
    INSTITUTION_PREFIXES.iter().any(|prefix| {
        normalized == *prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn group_alias(key: &str) -> Option<&'static str> {
    GROUP_ALIASES
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, alias)| *alias)
}

/// Classify one split Source part as a company or an institution.
pub fn classify_part(part: &str) -> OrgInfo {
    let raw = part.trim();
    if raw.is_empty() {
        return OrgInfo {
            raw: String::new(),
            canonical: String::new(),
            kind: KIND_COMPANY.to_owned(),
            country: None,
            method: super::ownership::METHOD_UNRESOLVED.to_owned(),
            confidence: 0.0,
            weight: 1.0,
        };
    }

    if is_institution(raw) {
        return OrgInfo {
            raw: raw.to_owned(),
            canonical: raw.to_owned(),
            kind: KIND_INSTITUTION.to_owned(),
            country: None,
            method: METHOD_INSTITUTION.to_owned(),
            confidence: 1.0,
            weight: 1.0,
        };
    }

    let resolution = resolve_v1(raw, None);
    let key = seed_key(raw);
    OrgInfo {
        raw: raw.to_owned(),
        canonical: canonical(raw, key.as_deref()),
        kind: KIND_COMPANY.to_owned(),
        country: canonical_country(resolution.owner_country.as_deref()),
        method: resolution.method,
        confidence: resolution.confidence,
        weight: 1.0,
    }
}

/// Grouping key rendering variants of one company identical.
///
/// Works across both vocabularies: single TDoc Source parts (split with
/// [`split_sources`] first) and portal attendance org names. Steps, on the
/// normalised name:
///
/// 1. explicit grouping aliases;
/// 2. the first [`candidates`] prefix present in [`seed_normalized`], mapped
///    through the same aliases;
/// 3. [`seed_key`] substring/override fallback (catches infixes such as
///    `Oy LM Ericsson AB` -> `ericsson`);
/// 4. [`base_name`] (legal/geographic qualifiers stripped);
/// 5. the normalised name itself.
///
/// Empty input -> `""`.
pub fn company_key(part: &str) -> String {
    let normalized = normalize_name(part);
    if normalized.is_empty() {
        return String::new();
    }
    if let Some(alias) = group_alias(&normalized) {
        return alias.to_owned();
    }

    let known = seed_normalized();
    for candidate in candidates(&normalized) {
        if known.contains_key(&candidate) {
            return group_alias(&candidate)
                .unwrap_or(candidate.as_str())
                .to_owned();
        }
    }

    if let Some(key) = seed_key(part) {
        return group_alias(&key).unwrap_or(key.as_str()).to_owned();
    }

    let base = base_name(part);
    let result = group_alias(&base).unwrap_or(base.as_str());
    if result.is_empty() {
        normalized
    } else {
        result.to_owned()
    }
}

/// Split a Source cell and classify each part.
///
/// Each part's `weight` is `1 / len(parts)`; downstream charts attribute that
/// share to the part's country (companies only).
pub fn resolve_sources(raw: Option<&str>) -> Vec<OrgInfo> {
    let parts = split_sources(raw);
    if parts.is_empty() {
        return Vec::new();
    }
    let weight = 1.0 / parts.len() as f64;
    parts
        .iter()
        .map(|part| {
            let mut info = classify_part(part);
            info.weight = weight;
            info
        })
        .collect()
}
