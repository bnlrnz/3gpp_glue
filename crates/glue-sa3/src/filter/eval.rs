//! SA3 filter evaluator over typed [`Sa3Tdoc`] rows (S5-06).
//!
//! The evaluator consumes the [`FilterPlan`] produced by S5-05's parser (or a
//! structured [`crate::filter::FilterBuilder`] expression) and reproduces the
//! legacy `sa3_document_manager.py` row filtering pipeline without re-parsing
//! raw text:
//!
//! * [`FilterPlan::Identity`] leaves every row unchanged.
//! * [`FilterPlan::Boolean`] evaluates all conditions eagerly (so unknown
//!   columns, empty non-agenda keyword lists and invalid regexes trigger the
//!   attached simple fallback even if a condition would be skipped by the
//!   truncated operator prefix), then combines the boolean masks strictly
//!   left-to-right with `&`/`|` and no operator precedence. `~` inverts the
//!   combined mask of its condition.
//! * [`FilterPlan::Simple`] runs the legacy
//!   `apply_filters_simple_fallback` -> `apply_filters_with_or_logic` path.
//!   Only `agenda`, `agenda_desc`, `source` and `title` are evaluated there;
//!   `spec`, `type`, `status`, `release` and `wi` stay in the dictionary for
//!   diagnostics and for the older `apply_filters` AND fallback. If OR
//!   evaluation raises (defensively handled here; escaped keywords cannot
//!   normally fail to compile) or simple tokenization failed, the evaluator
//!   falls back to legacy `apply_filters` AND semantics over the same
//!   dictionary.
//!
//! ## Legacy field semantics preserved
//!
//! * **Boolean `agenda`**: exact match of the trimmed row value against each
//!   trimmed keyword (`col.astype(str).str.strip().isin(values)`). Values
//!   come pre-split by `parse_filter_keywords`; hand-built AST values are
//!   trimmed here as legacy did. An empty keyword list is all-false (then
//!   negated if `~` was set).
//! * **Boolean other fields**: case-insensitive regex search with the raw
//!   keyword (`pandas.Series.str.contains(values[i], case=False, na=False)`),
//!   comma values ORed together. Invalid regexes, empty keyword lists and
//!   unknown columns raise in legacy and therefore fall back to the simple
//!   plan.
//! * **Boolean unknown fields**: legacy used the raw field text as a column
//!   name. Unknown fields matching one of this crate's typed workbook columns
//!   (`Title`, `Agenda item`, `TDoc Status`, ...) are evaluated with the same
//!   regex-contains behavior as other non-`agenda` fields (so
//!   `Agenda item=x` is a regex match, not the lowercase `agenda` exact
//!   match). Any other raw column name is unavailable in the typed rows and
//!   triggers the fallback.
//! * **Simple OR path** (legacy `apply_filters_with_or_logic`): `agenda` is
//!   exact `isin` (case-sensitive, untrimmed row and keywords); `source` is
//!   an OR of escaped literals; `agenda_desc` and `title` first run
//!   `parse_filter_keywords` on the raw string, then an OR of escaped
//!   literals. All contains checks are case-insensitive regex searches on
//!   non-empty cells. Empty raw strings (`title=`, `agenda_desc=`) are falsy
//!   and skipped; list values such as `source=[""]` are truthy and produce an
//!   empty regex alternative that matches every non-empty cell. Conditions
//!   are ORed across retained fields; no conditions means all rows.
//! * **Simple AND fallback** (legacy `apply_filters`): AND across every
//!   parsed key. `agenda_desc`/`title` parse keywords and combine with
//!   `re.escape` OR-contains; `source`/`wi` escape their list values into an
//!   OR-contains; `agenda`/`spec`/`type`/`release` use exact, case-sensitive,
//!   untrimmed membership (`isin`); `status` compares the raw string exactly
//!   (see limitations below).
//!
//! ## Known legacy / pandas differences
//!
//! * **Typed blank cells**: [`Sa3Tdoc`] stores missing/blank workbook cells as
//!   `""` (the model cannot distinguish blank from missing). Legacy pandas
//!   treated blank cells as `NaN`: `str.contains(..., na=False)` yielded
//!   false, `isin` did not match, and a negated boolean condition became true.
//!   This evaluator treats `""` as a missing/NA cell for contains and exact
//!   checks (raw condition false), so negation still yields true. The one
//!   legacy oddity not reproduced is boolean `agenda` on a `NaN` cell:
//!   `astype(str)` turned it into the literal `"nan"`, which could match
//!   `agenda=nan`; typed `""` does not.
//! * **Python regex vs Rust `regex`**: boolean non-agenda values are raw
//!   Python regexes in legacy. The Rust `regex` crate supports the common
//!   syntax (literals, `.`, classes, quantifiers, alternation, groups,
//!   anchors, Unicode classes, inline flags) with case-insensitive matching,
//!   but deliberately has no look-around, backreferences, conditionals or
//!   backtracking-specific constructs, and a few anchor/case-folding edge
//!   cases differ (`$` before a trailing newline, exotic Unicode folds).
//!   Patterns using unsupported-but-valid Python constructs fail to compile
//!   here and trigger the legacy fallback chain instead of matching;
//!   genuinely invalid patterns trigger the same fallback as legacy.
//! * **Simple `agenda` AND fallback**: legacy `apply_filters` compared
//!   `Series == filters['agenda']` with a list (pandas raised a length error
//!   or compared positionally in rare equal-length cases). This evaluator
//!   applies the documented "agenda exact" semantics as exact membership in
//!   the keyword list, case-sensitive and untrimmed.
//! * **Simple `status` AND fallback**: legacy passed the raw string to
//!   `Series.isin(str)`, which current pandas rejects (`TypeError`). This
//!   evaluator treats the raw status string as a single exact `isin` value.
//! * Simple `source` splitting for display/company grouping is a web/table
//!   concern, not part of filtering; `source` filters match the combined raw
//!   workbook cell.
//! * Extra workbook columns outside [`Sa3Tdoc`] are not carried by the typed
//!   rows, so raw-column boolean conditions targeting them trigger the
//!   fallback instead of reading the extra column.

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::filter::ast::{
    BoolOp, BooleanFilter, BooleanFilterPlan, Condition, Field, FilterPlan, SimpleFilterPlan,
    SimpleFilters,
};
use crate::filter::parse::{parse_filter_keywords, parse_legacy_filter};
use crate::model::Sa3Tdoc;

/// Final evaluation strategy used for a filter request.
///
/// Legacy could move from the boolean path to the simple fallback, and from
/// the simple OR path to the older AND fallback. This records the strategy
/// that actually produced [`FilterResult::indices`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterPath {
    /// No filter applied (empty/whitespace input or identity plan).
    #[default]
    Identity,
    /// Legacy boolean expression evaluation succeeded.
    Boolean,
    /// Legacy simple OR path (`apply_filters_with_or_logic`) succeeded.
    SimpleOr,
    /// Legacy older AND path (`apply_filters`) was used, including the
    /// empty-dictionary path after simple tokenization failure.
    SimpleAndFallback,
}

/// Result of evaluating a [`FilterPlan`] over rows.
///
/// `indices` are zero-based positions into the input slice, always in
/// original row order. No rows are ever reordered or duplicated.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterResult {
    /// Matching original row indices, in input order.
    pub indices: Vec<usize>,
    /// Strategy that produced `indices`.
    pub path: FilterPath,
}

impl FilterResult {
    /// Number of matching rows.
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    /// Whether no rows matched.
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// Matching rows borrowed from the input slice, in original order.
    ///
    /// Out-of-range indices cannot be produced by the evaluator; if a caller
    /// mutates the public `indices` field they are skipped rather than
    /// panicking.
    pub fn rows<'a>(&self, rows: &'a [Sa3Tdoc]) -> Vec<&'a Sa3Tdoc> {
        self.indices
            .iter()
            .filter_map(|&index| rows.get(index))
            .collect()
    }

    /// Matching rows cloned from the input slice, in original order.
    pub fn into_rows(self, rows: &[Sa3Tdoc]) -> Vec<Sa3Tdoc> {
        self.indices
            .into_iter()
            .filter_map(|index| rows.get(index).cloned())
            .collect()
    }
}

/// Evaluates a parsed/structure filter plan over typed TDoc rows.
///
/// This is the primary evaluator entry point used by the web API, CLI and MCP
/// adapters. It never panics on malformed plans or row strings; legacy
/// evaluation errors are handled through the plan's fallback chain.
pub fn evaluate_filter_plan(rows: &[Sa3Tdoc], plan: &FilterPlan) -> FilterResult {
    match plan {
        FilterPlan::Identity => FilterResult {
            indices: all_indices(rows.len()),
            path: FilterPath::Identity,
        },
        FilterPlan::Simple(simple) => evaluate_simple_plan(rows, simple),
        FilterPlan::Boolean(boolean) => evaluate_boolean_plan(rows, boolean),
    }
}

/// Applies a filter plan and returns matching rows cloned in original order.
pub fn apply_filter(rows: &[Sa3Tdoc], plan: &FilterPlan) -> Vec<Sa3Tdoc> {
    evaluate_filter_plan(rows, plan).into_rows(rows)
}

/// Applies a filter plan and returns matching original row indices.
pub fn apply_filter_indices(rows: &[Sa3Tdoc], plan: &FilterPlan) -> Vec<usize> {
    evaluate_filter_plan(rows, plan).indices
}

/// Parses legacy filter text and evaluates it, returning indices and path.
///
/// Convenience wrapper around S5-05's
/// [`parse_legacy_filter`](crate::filter::parse::parse_legacy_filter).
pub fn evaluate_legacy_filter(rows: &[Sa3Tdoc], filter_text: &str) -> FilterResult {
    let plan = parse_legacy_filter(filter_text);
    evaluate_filter_plan(rows, &plan)
}

/// Parses legacy filter text and returns matching rows in original order.
pub fn apply_legacy_filter(rows: &[Sa3Tdoc], filter_text: &str) -> Vec<Sa3Tdoc> {
    evaluate_legacy_filter(rows, filter_text).into_rows(rows)
}

fn all_indices(len: usize) -> Vec<usize> {
    (0..len).collect()
}

fn mask_to_indices(mask: Vec<bool>) -> Vec<usize> {
    mask.into_iter()
        .enumerate()
        .filter_map(|(index, matched)| matched.then_some(index))
        .collect()
}

fn evaluate_boolean_plan(rows: &[Sa3Tdoc], plan: &BooleanFilterPlan) -> FilterResult {
    let Some(expression) = &plan.expression else {
        // Legacy parse failure: apply_filters_simple_fallback(raw).
        return evaluate_simple_plan(rows, &plan.simple_fallback);
    };

    match evaluate_boolean_expression(rows, expression) {
        Ok(indices) => FilterResult {
            indices,
            path: FilterPath::Boolean,
        },
        Err(_) => evaluate_simple_plan(rows, &plan.simple_fallback),
    }
}

fn evaluate_simple_plan(rows: &[Sa3Tdoc], plan: &SimpleFilterPlan) -> FilterResult {
    if !plan.starts_with_or() {
        // Tokenization failure: legacy's except branch calls apply_filters({}),
        // which leaves rows unchanged. A manually constructed plan with
        // non-empty filters evaluates the same AND fallback with those filters.
        let indices = evaluate_simple_and(rows, plan.and_fallback_filters()).unwrap_or_default();
        return FilterResult {
            indices,
            path: FilterPath::SimpleAndFallback,
        };
    }

    match evaluate_simple_or(rows, &plan.filters) {
        Ok(indices) => FilterResult {
            indices,
            path: FilterPath::SimpleOr,
        },
        Err(_) => {
            let indices =
                evaluate_simple_and(rows, plan.and_fallback_filters()).unwrap_or_default();
            FilterResult {
                indices,
                path: FilterPath::SimpleAndFallback,
            }
        }
    }
}

enum PreparedCondition {
    AgendaExact {
        values: Vec<String>,
        negated: bool,
    },
    Regex {
        field: Field,
        patterns: Vec<Regex>,
        negated: bool,
    },
}

impl PreparedCondition {
    fn matches(&self, row: &Sa3Tdoc) -> bool {
        let (raw, negated) = match self {
            Self::AgendaExact { values, negated } => {
                let value = &row.agenda_item;
                let matches = !value.is_empty()
                    && values
                        .iter()
                        .any(|expected| expected.as_str() == value.trim());
                (matches, *negated)
            }
            Self::Regex {
                field,
                patterns,
                negated,
            } => {
                let value = field_value(row, field).unwrap_or("");
                let matches = !value.is_empty() && patterns.iter().any(|re| re.is_match(value));
                (matches, *negated)
            }
        };
        if negated {
            !raw
        } else {
            raw
        }
    }
}

fn prepare_condition(condition: &Condition) -> Result<PreparedCondition, String> {
    let column = condition.field.column_name();
    if !field_available(&condition.field) {
        return Err(format!("Column '{column}' not found in rows"));
    }

    if condition.field == Field::Agenda {
        let values = condition
            .values
            .iter()
            .map(|value| value.trim().to_owned())
            .collect();
        Ok(PreparedCondition::AgendaExact {
            values,
            negated: condition.negated,
        })
    } else {
        if condition.values.is_empty() {
            // Legacy non-agenda empty values index conditions[0] and raise.
            return Err(format!("No keyword values for column '{column}'"));
        }
        let patterns = condition
            .values
            .iter()
            .map(|value| {
                RegexBuilder::new(value)
                    .case_insensitive(true)
                    .build()
                    .map_err(|error| {
                        format!("Invalid regular expression {value:?} for '{column}': {error}")
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PreparedCondition::Regex {
            field: condition.field.clone(),
            patterns,
            negated: condition.negated,
        })
    }
}

fn evaluate_boolean_expression(
    rows: &[Sa3Tdoc],
    filter: &BooleanFilter,
) -> Result<Vec<usize>, String> {
    if filter.conditions.is_empty() {
        return Ok(all_indices(rows.len()));
    }

    // Legacy constructs every condition before combining any operator, so an
    // error in any condition (even one beyond the truncated operator prefix)
    // raises and triggers the simple fallback.
    let prepared = filter
        .conditions
        .iter()
        .map(prepare_condition)
        .collect::<Result<Vec<_>, _>>()?;

    let mut mask: Vec<bool> = rows.iter().map(|row| prepared[0].matches(row)).collect();

    for (index, operator) in filter.operators.iter().enumerate() {
        let Some(condition) = prepared.get(index + 1) else {
            break;
        };
        for (matched, row) in mask.iter_mut().zip(rows) {
            let next = condition.matches(row);
            match operator {
                BoolOp::And => *matched &= next,
                BoolOp::Or => *matched |= next,
            }
        }
    }

    Ok(mask_to_indices(mask))
}

fn evaluate_simple_or(rows: &[Sa3Tdoc], filters: &SimpleFilters) -> Result<Vec<usize>, String> {
    let mut combined: Option<Vec<bool>> = None;

    if let Some(values) = filters.agenda.as_deref() {
        if !values.is_empty() {
            let mask = rows
                .iter()
                .map(|row| {
                    !row.agenda_item.is_empty()
                        && values.iter().any(|value| value == &row.agenda_item)
                })
                .collect();
            or_into(&mut combined, mask);
        }
    }

    if let Some(raw) = filters.agenda_desc.as_deref() {
        if !raw.is_empty() {
            let keywords = parse_filter_keywords(raw);
            if !keywords.is_empty() {
                let regex = compile_escaped_or(&keywords)?;
                let mask = rows
                    .iter()
                    .map(|row| contains_match(&regex, &row.agenda_description))
                    .collect();
                or_into(&mut combined, mask);
            }
        }
    }

    if let Some(values) = filters.source.as_deref() {
        if !values.is_empty() {
            let regex = compile_escaped_or(values)?;
            let mask = rows
                .iter()
                .map(|row| contains_match(&regex, &row.source))
                .collect();
            or_into(&mut combined, mask);
        }
    }

    if let Some(raw) = filters.title.as_deref() {
        if !raw.is_empty() {
            let keywords = parse_filter_keywords(raw);
            if !keywords.is_empty() {
                let regex = compile_escaped_or(&keywords)?;
                let mask = rows
                    .iter()
                    .map(|row| contains_match(&regex, &row.title))
                    .collect();
                or_into(&mut combined, mask);
            }
        }
    }

    // Legacy OR path silently ignores wi/spec/type/status/release.
    Ok(match combined {
        Some(mask) => mask_to_indices(mask),
        None => all_indices(rows.len()),
    })
}

fn evaluate_simple_and(rows: &[Sa3Tdoc], filters: &SimpleFilters) -> Result<Vec<usize>, String> {
    let mut keep = vec![true; rows.len()];

    if let Some(values) = filters.agenda.as_deref() {
        if !values.is_empty() {
            retain_rows(&mut keep, rows, |row| {
                !row.agenda_item.is_empty() && values.iter().any(|value| value == &row.agenda_item)
            });
        }
    }

    if let Some(raw) = filters.agenda_desc.as_deref() {
        if !raw.is_empty() {
            let keywords = parse_filter_keywords(raw);
            if !keywords.is_empty() {
                let regex = compile_escaped_or(&keywords)?;
                retain_rows(&mut keep, rows, |row| {
                    contains_match(&regex, &row.agenda_description)
                });
            }
        }
    }

    if let Some(values) = filters.source.as_deref() {
        if !values.is_empty() {
            let regex = compile_escaped_or(values)?;
            retain_rows(&mut keep, rows, |row| contains_match(&regex, &row.source));
        }
    }

    if let Some(raw) = filters.title.as_deref() {
        if !raw.is_empty() {
            let keywords = parse_filter_keywords(raw);
            if !keywords.is_empty() {
                let regex = compile_escaped_or(&keywords)?;
                retain_rows(&mut keep, rows, |row| contains_match(&regex, &row.title));
            }
        }
    }

    if let Some(values) = filters.wi.as_deref() {
        if !values.is_empty() {
            let regex = compile_escaped_or(values)?;
            retain_rows(&mut keep, rows, |row| {
                contains_match(&regex, &row.related_wis)
            });
        }
    }

    if let Some(values) = filters.spec.as_deref() {
        if !values.is_empty() {
            retain_rows(&mut keep, rows, |row| {
                !row.spec.is_empty() && values.iter().any(|value| value == &row.spec)
            });
        }
    }

    if let Some(values) = filters.doc_type.as_deref() {
        if !values.is_empty() {
            retain_rows(&mut keep, rows, |row| {
                !row.doc_type.is_empty() && values.iter().any(|value| value == &row.doc_type)
            });
        }
    }

    if let Some(status) = filters.status.as_deref() {
        if !status.is_empty() {
            retain_rows(&mut keep, rows, |row| {
                !row.tdoc_status.is_empty() && row.tdoc_status == status
            });
        }
    }

    if let Some(values) = filters.release.as_deref() {
        if !values.is_empty() {
            retain_rows(&mut keep, rows, |row| {
                !row.release.is_empty() && values.iter().any(|value| value == &row.release)
            });
        }
    }

    Ok(mask_to_indices(keep))
}

fn compile_escaped_or(values: &[String]) -> Result<Regex, String> {
    let pattern = values
        .iter()
        .map(|value| regex::escape(value))
        .collect::<Vec<_>>()
        .join("|");
    RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .map_err(|error| format!("Invalid escaped simple-filter regex: {error}"))
}

fn contains_match(regex: &Regex, value: &str) -> bool {
    !value.is_empty() && regex.is_match(value)
}

fn or_into(combined: &mut Option<Vec<bool>>, mask: Vec<bool>) {
    match combined {
        Some(existing) => {
            for (matched, next) in existing.iter_mut().zip(mask) {
                *matched |= next;
            }
        }
        None => *combined = Some(mask),
    }
}

fn retain_rows(keep: &mut [bool], rows: &[Sa3Tdoc], predicate: impl Fn(&Sa3Tdoc) -> bool) {
    for (kept, row) in keep.iter_mut().zip(rows) {
        if *kept && !predicate(row) {
            *kept = false;
        }
    }
}

fn field_available(field: &Field) -> bool {
    match field {
        Field::Unknown(column) => raw_column_available(column),
        _ => true,
    }
}

fn field_value<'a>(row: &'a Sa3Tdoc, field: &Field) -> Option<&'a str> {
    match field {
        Field::Title => Some(&row.title),
        Field::AgendaDesc => Some(&row.agenda_description),
        Field::Source => Some(&row.source),
        Field::Agenda => Some(&row.agenda_item),
        Field::Spec => Some(&row.spec),
        Field::Type => Some(&row.doc_type),
        Field::Release => Some(&row.release),
        Field::Wi => Some(&row.related_wis),
        Field::Status => Some(&row.tdoc_status),
        Field::Unknown(column) => raw_column_value(row, column),
    }
}

fn raw_column_available(column: &str) -> bool {
    matches!(
        column,
        "TDoc"
            | "Agenda item"
            | "Spec"
            | "Title"
            | "Source"
            | "Type"
            | "Agenda item description"
            | "Release"
            | "Current Version"
            | "Related WIs"
            | "TDoc Status"
            | "Comment"
            | "Status"
    )
}

fn raw_column_value<'a>(row: &'a Sa3Tdoc, column: &str) -> Option<&'a str> {
    match column {
        "TDoc" => Some(&row.tdoc),
        "Agenda item" => Some(&row.agenda_item),
        "Spec" => Some(&row.spec),
        "Title" => Some(&row.title),
        "Source" => Some(&row.source),
        "Type" => Some(&row.doc_type),
        "Agenda item description" => Some(&row.agenda_description),
        "Release" => Some(&row.release),
        "Current Version" => Some(&row.current_version),
        "Related WIs" => Some(&row.related_wis),
        "TDoc Status" => Some(&row.tdoc_status),
        "Comment" => Some(&row.comment),
        "Status" => Some(&row.status),
        _ => None,
    }
}
