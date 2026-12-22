//! SA3 per-meeting contribution metrics, ported from
//! `gppstats/metrics.py::compute_meeting`.
//!
//! # Intentional change: uniform clean revision filtering
//!
//! Legacy `compute_meeting` excluded rows whose `TDoc Status` contains
//! `revised` from most clean metrics, but `delegate` counted every row and
//! `coop` counted all selected-source rows regardless of revision. Per SPEC
//! §9.5 and PARITY.md, the clean variant here excludes revised TDocs from
//! **every** metric, including `delegate` and `coop`; the unclean variant
//! includes revised TDocs everywhere (it has no revision filter). The
//! remaining semantics are unchanged:
//!
//! - `delegate` still ignores the selected-source filter (it matches
//!   `Contact` across all rows) and keeps the fixed [`DELEGATES`] order.
//! - `coop` still considers only selected-source rows, parses partners via
//!   [`split_sources`], strips every BSI spelling from each part, merges case
//!   variants deterministically, applies [`COOP_GROUPING`] and drops zeros.
//! - `bsi_positive` is `source & positive status` and is not revision
//!   filtered, exactly like legacy.
//! - `spec`, `wi` and `agenda` retain the legacy matching quirks (spec
//!   normalization/title regex, whole-cell WI equality, all-source agenda).
//!
//! Ordered maps are represented as [`CountList`] (`Vec<(String, i64)>`) so
//! legacy order is explicit and deterministic: `scas` and `delegate` use the
//! fixed config order, `spec`/`agenda` use first appearance order, `wi` uses
//! deterministic first appearance of unique cells (legacy Python `set` order
//! was arbitrary), and `coop` uses grouped-category order followed by
//! ungrouped partners in first appearance order.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::resolve::source_bridge::split_sources;
use crate::sa3::config::{
    compile_regex, BSI_SOURCE_REGEX, COOP_GROUPING, DELEGATES, SCAS_CONTRIBUTORS, SCAS_WI_REGEX,
};
use crate::sa3::meetings::TdocWorkbook;
use crate::sa3::Sa3Error;

/// Ordered count entries: `(key, count)` in documented deterministic order.
pub type CountList = Vec<(String, i64)>;

static REVISED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("revised").expect("valid revised status regex"));
static POSITIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("approved|agreed|merged|endorsed").expect("valid positive status regex")
});
static SHORT_SPEC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d\d\.\d\d$").expect("valid short spec regex"));
static SCAS_WI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SCAS_WI_REGEX).expect("valid SCAS WI regex"));
static BSI_SOURCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(BSI_SOURCE_REGEX).expect("valid BSI source regex"));
static CONTRIBUTOR_RES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    SCAS_CONTRIBUTORS
        .iter()
        .map(|(name, pattern)| {
            (
                *name,
                Regex::new(pattern).expect("valid SCAS contributor regex"),
            )
        })
        .collect()
});
static DELEGATE_RES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    DELEGATES
        .iter()
        .map(|name| (*name, Regex::new(name).expect("valid delegate regex")))
        .collect()
});

/// Per-meeting contribution metrics (removed legacy `roaming`, `status_*` and
/// `type` fields are intentionally absent).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MeetingMetrics {
    pub bsi_total: i64,
    pub bsi_clean: i64,
    pub bsi_count: i64,
    pub bsi_positive: i64,
    pub spec: CountList,
    pub wi: CountList,
    pub agenda: CountList,
    pub scas: CountList,
    pub delegate: CountList,
    pub coop: CountList,
}

/// Compute per-meeting metrics from a TDoc workbook.
pub fn compute_meeting(
    workbook: &TdocWorkbook,
    source_regex: &str,
    unclean: bool,
) -> Result<MeetingMetrics, Sa3Error> {
    let source = compile_regex(source_regex)?;
    compute_meeting_with_regex(workbook, &source, unclean)
}

/// Compute per-meeting metrics with an already-compiled source regex.
pub fn compute_meeting_with_regex(
    workbook: &TdocWorkbook,
    source_regex: &Regex,
    unclean: bool,
) -> Result<MeetingMetrics, Sa3Error> {
    let source_col = workbook.required_column_index("Source")?;
    let spec_col = workbook.required_column_index("Spec")?;
    let status_col = workbook.required_column_index("TDoc Status")?;
    let wis_col = workbook.required_column_index("Related WIs")?;
    let agenda_col = workbook.required_column_index("Agenda item description")?;
    let contact_col = workbook.required_column_index("Contact")?;
    let title_col = workbook.required_column_index("Title")?;

    struct RowRef<'a> {
        source: &'a str,
        spec: &'a str,
        status: &'a str,
        related_wis: &'a str,
        agenda: &'a str,
        contact: &'a str,
        title: &'a str,
    }

    let rows: Vec<RowRef<'_>> = workbook
        .rows()
        .iter()
        .map(|row| RowRef {
            source: row.get(source_col),
            spec: row.get(spec_col),
            status: row.get(status_col),
            related_wis: row.get(wis_col),
            agenda: row.get(agenda_col),
            contact: row.get(contact_col),
            title: row.get(title_col),
        })
        .collect();

    let source_match: Vec<bool> = rows
        .iter()
        .map(|row| source_regex.is_match(row.source))
        .collect();
    let revised: Vec<bool> = rows
        .iter()
        .map(|row| REVISED_RE.is_match(row.status))
        .collect();
    let positive: Vec<bool> = rows
        .iter()
        .map(|row| POSITIVE_RE.is_match(row.status))
        .collect();
    let keep: Vec<bool> = (0..rows.len())
        .map(|index| {
            if unclean {
                source_match[index]
            } else {
                source_match[index] && !revised[index]
            }
        })
        .collect();
    let not_revised: Vec<bool> = (0..rows.len())
        .map(|index| unclean || !revised[index])
        .collect();

    let bsi_total = source_match.iter().filter(|&&flag| flag).count() as i64;
    let bsi_clean = source_match
        .iter()
        .zip(&revised)
        .filter(|(source, revised)| **source && !**revised)
        .count() as i64;
    let bsi_count = if unclean { bsi_total } else { bsi_clean };
    let bsi_positive = source_match
        .iter()
        .zip(&positive)
        .filter(|(source, positive)| **source && **positive)
        .count() as i64;

    // Spec: unique non-missing Spec values among source rows (first appearance
    // order); NN.NN normalizes to NN.NN0; count keep rows where Spec equals
    // the normalized spec or Title matches it as a regex (fallback: escaped).
    let mut spec: CountList = Vec::new();
    let mut seen_specs: HashSet<String> = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        if !source_match[index] || row.spec.is_empty() {
            continue;
        }
        if !seen_specs.insert(row.spec.to_owned()) {
            continue;
        }
        let mut normalized = row.spec.to_owned();
        if SHORT_SPEC_RE.is_match(&normalized) {
            normalized.push('0');
        }
        let title_re = match Regex::new(&normalized) {
            Ok(regex) => regex,
            Err(_) => {
                Regex::new(&regex::escape(&normalized)).map_err(|error| Sa3Error::InvalidRegex {
                    pattern: normalized.clone(),
                    message: error.to_string(),
                })?
            }
        };
        let count = rows
            .iter()
            .enumerate()
            .filter(|(row_index, candidate)| {
                keep[*row_index]
                    && (candidate.spec == normalized || title_re.is_match(candidate.title))
            })
            .count() as i64;
        add_count(&mut spec, &normalized, count);
    }

    // WI: unique non-missing Related WIs cells among source rows; split each
    // on ", "; skip "nan"; count keep rows whose whole cell equals the
    // fragment; only positive counts are recorded. Duplicate fragments from
    // distinct unique cells accumulate, matching legacy.
    let mut wi: CountList = Vec::new();
    let mut seen_wis: HashSet<String> = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        if !source_match[index] || row.related_wis.is_empty() {
            continue;
        }
        if !seen_wis.insert(row.related_wis.to_owned()) {
            continue;
        }
        for fragment in row.related_wis.split(", ") {
            if fragment == "nan" {
                continue;
            }
            let count = rows
                .iter()
                .enumerate()
                .filter(|(row_index, candidate)| {
                    keep[*row_index] && candidate.related_wis == fragment
                })
                .count() as i64;
            if count > 0 {
                add_count(&mut wi, fragment, count);
            }
        }
    }

    // Agenda: unique non-missing agenda descriptions among all rows, counted
    // against all rows that are not revised (all rows in unclean).
    let mut agenda: CountList = Vec::new();
    let mut seen_agenda: HashSet<String> = HashSet::new();
    for row in &rows {
        if row.agenda.is_empty() || !seen_agenda.insert(row.agenda.to_owned()) {
            continue;
        }
        let count = rows
            .iter()
            .enumerate()
            .filter(|(row_index, candidate)| {
                not_revised[*row_index] && candidate.agenda == row.agenda
            })
            .count() as i64;
        if count > 0 {
            add_count(&mut agenda, row.agenda, count);
        }
    }

    // SCAS: not-revised rows matching SCAS_WI_REGEX; contributor keys in the
    // exact fixed order including zeros.
    let scas_mask: Vec<bool> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| not_revised[index] && SCAS_WI_RE.is_match(row.related_wis))
        .collect();
    let mut scas: CountList = Vec::new();
    for (contributor, regex) in CONTRIBUTOR_RES.iter() {
        let count = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| scas_mask[*index] && regex.is_match(row.source))
            .count() as i64;
        scas.push(((*contributor).to_owned(), count));
    }

    // Delegate: fixed DELEGATES order; legacy has no source filter. Clean now
    // excludes revised rows (intentional change); unclean keeps all rows.
    let mut delegate: CountList = Vec::new();
    for (name, regex) in DELEGATE_RES.iter() {
        let count = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| not_revised[*index] && regex.is_match(row.contact))
            .count() as i64;
        delegate.push(((*name).to_owned(), count));
    }

    // Coop: selected-source rows; clean now excludes revised rows
    // (intentional change), unclean keeps all selected-source rows.
    let mut coop_raw: CountList = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if !keep[index] {
            continue;
        }
        let source_name = row.source.replace("Nokia, Nokia Shanghai Bell", "Nokia");
        let parts = split_sources(Some(&source_name));
        if parts.len() < 2 {
            continue;
        }
        for part in parts {
            let stripped = BSI_SOURCE_RE.replace_all(&part, "");
            let partner = stripped
                .trim_matches(|character: char| character == ' ' || character == ',')
                .to_owned();
            if !partner.is_empty() {
                add_count(&mut coop_raw, &partner, 1);
            }
        }
    }
    let merged = merge_case_variants(&coop_raw);
    let grouped = sum_categories_keep_others(&merged, COOP_GROUPING);
    let coop = grouped
        .into_iter()
        .filter(|(_, value)| *value != 0)
        .collect();

    Ok(MeetingMetrics {
        bsi_total,
        bsi_clean,
        bsi_count,
        bsi_positive,
        spec,
        wi,
        agenda,
        scas,
        delegate,
        coop,
    })
}

fn add_count(counts: &mut CountList, key: &str, value: i64) {
    if let Some((_, existing)) = counts.iter_mut().find(|entry| entry.0.as_str() == key) {
        *existing += value;
    } else {
        counts.push((key.to_owned(), value));
    }
}

fn set_count(counts: &mut CountList, key: &str, value: i64) {
    if let Some((_, existing)) = counts.iter_mut().find(|entry| entry.0.as_str() == key) {
        *existing = value;
    } else {
        counts.push((key.to_owned(), value));
    }
}

/// Sum ordered count maps, preserving first-seen key order (legacy
/// `sum_dicts`).
pub fn sum_dicts<I, D>(dicts: I) -> CountList
where
    I: IntoIterator<Item = D>,
    D: AsRef<[(String, i64)]>,
{
    let mut result: CountList = Vec::new();
    for dict in dicts {
        for (key, value) in dict.as_ref() {
            add_count(&mut result, key, *value);
        }
    }
    result
}

/// Merge keys differing only in case, choosing a deterministic canonical
/// spelling (mixed case preferred, then alphabetical) and summing counts.
/// Callers merging across meetings must re-apply this after summation.
pub fn merge_case_variants(data: &[(String, i64)]) -> CountList {
    let mut groups: Vec<(String, Vec<(String, i64)>)> = Vec::new();
    for (key, value) in data {
        let lower = key.to_lowercase();
        if let Some((_, items)) = groups
            .iter_mut()
            .find(|(group_lower, _)| *group_lower == lower)
        {
            items.push((key.clone(), *value));
        } else {
            groups.push((lower, vec![(key.clone(), *value)]));
        }
    }
    groups
        .into_iter()
        .map(|(_, items)| {
            let canonical = items
                .iter()
                .min_by(|left, right| {
                    let left_key = (
                        left.0.to_uppercase() == left.0 || left.0.to_lowercase() == left.0,
                        left.0.as_str(),
                    );
                    let right_key = (
                        right.0.to_uppercase() == right.0 || right.0.to_lowercase() == right.0,
                        right.0.as_str(),
                    );
                    left_key.cmp(&right_key)
                })
                .map(|(key, _)| key.clone())
                .unwrap_or_default();
            let total = items.iter().map(|(_, value)| *value).sum();
            (canonical, total)
        })
        .collect()
}

/// Sum category keys into named categories, keeping ungrouped keys in their
/// original order (legacy `_sum_categories_keep_others`). Grouped categories
/// are emitted in config order, including zero values.
pub fn sum_categories_keep_others(
    data: &[(String, i64)],
    categories: &[(&str, &[&str])],
) -> CountList {
    let mut results: CountList = Vec::new();
    let mut used: Vec<&str> = Vec::new();
    let lookup = |key: &str| {
        data.iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| *value)
            .unwrap_or(0)
    };
    for (category, keys) in categories {
        let total = keys.iter().map(|key| lookup(key)).sum();
        set_count(&mut results, category, total);
        used.extend(keys.iter().copied());
    }
    for (key, value) in data {
        if !used.contains(&key.as_str()) {
            set_count(&mut results, key, *value);
        }
    }
    results
}
