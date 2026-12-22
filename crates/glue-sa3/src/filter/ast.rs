//! Filter AST shared by the structured builder, the legacy text parser and
//! the evaluator added in S5-06.
//!
//! The AST is deliberately shaped like the legacy `sa3_document_manager.py`
//! filter pipeline so a parsed legacy filter can be evaluated without
//! re-parsing:
//!
//! * [`Field`] knows the nine legacy filter keys and their workbook column
//!   names. [`Field::Unknown`] preserves any other key verbatim (legacy
//!   `create_pandas_condition` falls back to using the raw field as a column
//!   name; if that column does not exist evaluation raises and the boolean
//!   path falls back to the simple fallback path).
//! * [`Condition`] stores the quote-aware, comma-split keyword list that the
//!   legacy `parse_filter_keywords` produced from the raw `field=value` text.
//!   Values are therefore stored split (never as a single raw string); the
//!   legacy OR semantics across `values` are evaluated by S5-06.
//! * [`BooleanFilter`] keeps the left-to-right condition/operator sequence
//!   with **no operator precedence**: `conditions = [a, b, c]` and
//!   `operators = [&, |]` means `(a & b) | c` exactly like the legacy
//!   evaluator loop. Trailing operators that legacy never consults are
//!   dropped during parsing, while leading operators are kept because legacy
//!   pairs operators positionally with the following conditions (for example
//!   `| title=a & source=b` pairs `|` with `title`/`source`).
//! * [`FilterPlan`] captures the path selection and fallback chain that the
//!   legacy API/CLI/GUI used.
//!
//! Evaluator notes for S5-06 (the exact legacy quirks the plan preserves):
//!
//! * Boolean conditions: `agenda` used exact string `isin` after trimming the
//!   column and values; other fields used case-insensitive `.str.contains`
//!   with the raw keyword as a regex (legacy did not `re.escape` boolean
//!   values) and ORed multiple comma values. An empty value list yields an
//!   all-false condition for `agenda` but raised for other fields (triggering
//!   the simple fallback). Negation inverts the combined condition.
//! * Simple OR path: `apply_filters_with_or_logic` treated `Some("")` as
//!   falsy/skipped (`title=`, `agenda_desc=`), while list values such as
//!   `source=[""]` are truthy and produce an empty regex alternative.
//!   `agenda_desc`, `source` and `title` used `re.escape`-escaped
//!   case-insensitive contains; `agenda` used exact `isin`.
//! * Simple AND fallback: uses the same [`SimpleFilters`] dictionary with the
//!   older `apply_filters` semantics across all nine fields. If tokenization
//!   failed, the dictionary is empty and rows are unchanged.
//! * A missing unknown/raw column, missing expected column or non-list values
//!   raise in legacy pandas code; the plan's fallback fields capture where
//!   control goes next without re-parsing text.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Filterable SA3 document fields.
///
/// Known variants map the legacy filter keys to workbook columns:
///
/// | key | column |
/// | --- | --- |
/// | `title` | `Title` |
/// | `agenda_desc` | `Agenda item description` |
/// | `source` | `Source` |
/// | `agenda` | `Agenda item` |
/// | `spec` | `Spec` |
/// | `type` | `Type` |
/// | `release` | `Release` |
/// | `wi` | `Related WIs` |
/// | `status` | `TDoc Status` |
///
/// Unknown keys are preserved in [`Field::Unknown`] because legacy
/// `parse_condition` accepted any field token and `create_pandas_condition`
/// fell back to using the raw field string as a workbook column name (an
/// absent column raised an error, triggering the boolean-to-simple fallback).
/// In the simple fallback path unknown keys were silently ignored.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Title,
    AgendaDesc,
    Source,
    Agenda,
    Spec,
    Type,
    Release,
    Wi,
    Status,
    Unknown(String),
}

impl Field {
    /// All nine known legacy fields in the order used by the legacy
    /// `create_pandas_condition` field mapping.
    pub const KNOWN: [Field; 9] = [
        Field::Title,
        Field::AgendaDesc,
        Field::Source,
        Field::Agenda,
        Field::Spec,
        Field::Type,
        Field::Release,
        Field::Wi,
        Field::Status,
    ];

    /// Maps a legacy filter key to a [`Field`], preserving unknown keys.
    ///
    /// The comparison is exact and case-sensitive, matching legacy
    /// `field_mapping.get(field, field)`. Callers normally trim the key
    /// before calling this (legacy `parse_condition` did `.strip()`).
    pub fn from_legacy_key(key: &str) -> Self {
        match key {
            "title" => Self::Title,
            "agenda_desc" => Self::AgendaDesc,
            "source" => Self::Source,
            "agenda" => Self::Agenda,
            "spec" => Self::Spec,
            "type" => Self::Type,
            "release" => Self::Release,
            "wi" => Self::Wi,
            "status" => Self::Status,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Returns the legacy filter key spelling for this field.
    ///
    /// Unknown fields return their raw string. This is also the serde string
    /// representation of a field.
    pub fn legacy_key(&self) -> &str {
        match self {
            Self::Title => "title",
            Self::AgendaDesc => "agenda_desc",
            Self::Source => "source",
            Self::Agenda => "agenda",
            Self::Spec => "spec",
            Self::Type => "type",
            Self::Release => "release",
            Self::Wi => "wi",
            Self::Status => "status",
            Self::Unknown(key) => key,
        }
    }

    /// Returns the workbook column name used by legacy evaluation.
    ///
    /// Unknown fields return the raw field string because legacy
    /// `field_mapping.get(field, field)` did the same.
    pub fn column_name(&self) -> &str {
        match self {
            Self::Title => "Title",
            Self::AgendaDesc => "Agenda item description",
            Self::Source => "Source",
            Self::Agenda => "Agenda item",
            Self::Spec => "Spec",
            Self::Type => "Type",
            Self::Release => "Release",
            Self::Wi => "Related WIs",
            Self::Status => "TDoc Status",
            Self::Unknown(key) => key,
        }
    }

    /// Whether this field is one of the nine legacy keys.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }

    /// Whether the legacy simple OR path (`apply_filters_with_or_logic`)
    /// actually evaluates this field.
    ///
    /// Legacy only retained `agenda`, `agenda_desc`, `source` and `title`.
    /// The other known fields (`spec`, `type`, `status`, `release`, `wi`) were
    /// parsed into the filter dictionary and then silently ignored by the OR
    /// path; they are still available for diagnostics and for the older
    /// `apply_filters` AND fallback.
    pub fn is_retained_by_simple_or(&self) -> bool {
        matches!(
            self,
            Self::Title | Self::AgendaDesc | Self::Source | Self::Agenda
        )
    }
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.legacy_key())
    }
}

impl FromStr for Field {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_legacy_key(s))
    }
}

impl Serialize for Field {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.legacy_key())
    }
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let key = String::deserialize(deserializer)?;
        Ok(Self::from_legacy_key(&key))
    }
}

/// One boolean filter condition (`[~]field=value1,value2`).
///
/// `values` holds the keywords after legacy `parse_filter_keywords` (quoted
/// commas preserved, surrounding whitespace trimmed, empty keywords dropped).
/// Legacy semantics OR the values together (`agenda` uses exact `isin`,
/// other fields use case-insensitive substring matching). `negated` is the
/// legacy `~` flag, applied to the combined condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    pub field: Field,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub negated: bool,
}

impl Condition {
    /// Creates a non-negated condition.
    ///
    /// Values are canonicalised like legacy `parse_filter_keywords`: outer
    /// whitespace is trimmed and empty values are dropped. This keeps builder
    /// output stable when rendered back to legacy text.
    pub fn new<I, S>(field: Field, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let values = values
            .into_iter()
            .map(Into::into)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect();
        Self {
            field,
            values,
            negated: false,
        }
    }

    /// Convenience constructor for a single keyword value.
    pub fn from_value(field: Field, value: impl Into<String>) -> Self {
        Self::new(field, [value])
    }

    /// Marks the condition as negated (`~`).
    pub fn negated(mut self) -> Self {
        self.negated = true;
        self
    }

    /// Sets the negation flag explicitly.
    pub fn with_negated(mut self, negated: bool) -> Self {
        self.negated = negated;
        self
    }
}

/// Boolean operator between adjacent conditions.
///
/// Serialises as the legacy symbol (`&` or `|`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BoolOp {
    #[serde(rename = "&")]
    And,
    #[serde(rename = "|")]
    Or,
}

impl BoolOp {
    /// Legacy text symbol for this operator.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::And => "&",
            Self::Or => "|",
        }
    }

    /// Parses a standalone legacy operator character.
    pub fn from_char(ch: char) -> Option<Self> {
        match ch {
            '&' => Some(Self::And),
            '|' => Some(Self::Or),
            _ => None,
        }
    }
}

impl fmt::Display for BoolOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.symbol())
    }
}

/// Left-to-right boolean expression without precedence.
///
/// Evaluation order exactly mirrors legacy `apply_boolean_filters`:
///
/// ```text
/// result = conditions[0]
/// for i, op in operators.enumerate() {
///     if i + 1 < conditions.len() {
///         result = match op {
///             And => result & conditions[i + 1],
///             Or => result | conditions[i + 1],
///         };
///     }
/// }
/// ```
///
/// `operators[i]` combines conditions `i` and `i + 1`. When parsed from
/// legacy text, `operators` holds the effective prefix of at most
/// `conditions.len() - 1` operators (legacy never reads extra trailing
/// operators). Leading operators are preserved because legacy pairs operators
/// by position, not by token adjacency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BooleanFilter {
    #[serde(default)]
    pub conditions: Vec<Condition>,
    #[serde(default)]
    pub operators: Vec<BoolOp>,
}

impl BooleanFilter {
    /// Creates an empty expression.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a single-condition expression with no operators.
    pub fn single(condition: Condition) -> Self {
        Self {
            conditions: vec![condition],
            operators: Vec::new(),
        }
    }

    /// Creates an expression from conditions and operators, truncating
    /// operators beyond the effective left-to-right prefix.
    pub fn from_parts(conditions: Vec<Condition>, mut operators: Vec<BoolOp>) -> Self {
        let effective_len = conditions.len().saturating_sub(1);
        operators.truncate(effective_len);
        Self {
            conditions,
            operators,
        }
    }

    /// Whether the expression has no conditions (legacy leaves rows
    /// unchanged).
    pub fn is_empty(&self) -> bool {
        self.conditions.is_empty()
    }

    /// Returns the operator between condition `index` and `index + 1`, if
    /// present.
    pub fn operator_after(&self, index: usize) -> Option<BoolOp> {
        if index + 1 < self.conditions.len() {
            self.operators.get(index).copied()
        } else {
            None
        }
    }

    /// Number of effective operators consulted by legacy evaluation.
    pub fn effective_operator_count(&self) -> usize {
        self.conditions
            .len()
            .saturating_sub(1)
            .min(self.operators.len())
    }
}

/// Value shape stored by the legacy simple fallback dictionary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SimpleValue {
    /// Raw string kept verbatim by legacy for `agenda_desc`, `title` and
    /// `status`.
    Raw(String),
    /// Comma-split and per-item trimmed list kept by legacy for `agenda`,
    /// `source`, `wi`, `spec`, `type` and `release`.
    List(Vec<String>),
}

/// One parsed simple-fallback field entry (used for diagnostics and tests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleFilterEntry {
    pub field: Field,
    pub value: SimpleValue,
}

/// Field dictionary produced by legacy `apply_filters_simple_fallback`.
///
/// The simple parser uses `shlex.split(raw)` (without the boolean operator
/// spacing) and keeps the **last** `field=value` token for each known key.
/// Unknown keys and tokens without `=` are ignored.
///
/// Only `agenda`, `agenda_desc`, `source` and `title` are evaluated by
/// `apply_filters_with_or_logic`. `spec`, `type`, `status`, `release` and `wi`
/// are parsed here and silently ignored by the OR path; they remain available
/// for diagnostics and for the older `apply_filters` AND fallback chain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agenda: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agenda_desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wi: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<Vec<String>>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub doc_type: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Vec<String>>,
}

impl SimpleFilters {
    /// Whether no known filter key was parsed.
    pub fn is_empty(&self) -> bool {
        self.agenda.is_none()
            && self.agenda_desc.is_none()
            && self.source.is_none()
            && self.title.is_none()
            && self.status.is_none()
            && self.wi.is_none()
            && self.spec.is_none()
            && self.doc_type.is_none()
            && self.release.is_none()
    }

    /// All parsed entries in a stable order matching legacy `apply_filters`.
    pub fn entries(&self) -> Vec<SimpleFilterEntry> {
        let mut entries = Vec::new();
        if let Some(values) = &self.agenda {
            entries.push(SimpleFilterEntry {
                field: Field::Agenda,
                value: SimpleValue::List(values.clone()),
            });
        }
        if let Some(value) = &self.agenda_desc {
            entries.push(SimpleFilterEntry {
                field: Field::AgendaDesc,
                value: SimpleValue::Raw(value.clone()),
            });
        }
        if let Some(values) = &self.source {
            entries.push(SimpleFilterEntry {
                field: Field::Source,
                value: SimpleValue::List(values.clone()),
            });
        }
        if let Some(value) = &self.title {
            entries.push(SimpleFilterEntry {
                field: Field::Title,
                value: SimpleValue::Raw(value.clone()),
            });
        }
        if let Some(values) = &self.wi {
            entries.push(SimpleFilterEntry {
                field: Field::Wi,
                value: SimpleValue::List(values.clone()),
            });
        }
        if let Some(values) = &self.spec {
            entries.push(SimpleFilterEntry {
                field: Field::Spec,
                value: SimpleValue::List(values.clone()),
            });
        }
        if let Some(values) = &self.doc_type {
            entries.push(SimpleFilterEntry {
                field: Field::Type,
                value: SimpleValue::List(values.clone()),
            });
        }
        if let Some(value) = &self.status {
            entries.push(SimpleFilterEntry {
                field: Field::Status,
                value: SimpleValue::Raw(value.clone()),
            });
        }
        if let Some(values) = &self.release {
            entries.push(SimpleFilterEntry {
                field: Field::Release,
                value: SimpleValue::List(values.clone()),
            });
        }
        entries
    }

    /// Entries actually evaluated by the legacy OR path.
    pub fn retained_entries(&self) -> Vec<SimpleFilterEntry> {
        self.entries()
            .into_iter()
            .filter(|entry| entry.field.is_retained_by_simple_or())
            .collect()
    }

    /// Entries parsed but silently ignored by the legacy OR path.
    pub fn ignored_entries(&self) -> Vec<SimpleFilterEntry> {
        self.entries()
            .into_iter()
            .filter(|entry| !entry.field.is_retained_by_simple_or())
            .collect()
    }
}

/// Parsed state and fallback chain for the legacy simple path
/// (`apply_filters_simple_fallback`).
///
/// Normal flow (`tokenization_failed == false`):
/// 1. Evaluate OR logic over the retained entries (`agenda`, `agenda_desc`,
///    `source`, `title`). If there are no conditions, rows are unchanged.
/// 2. If any evaluation step raises an exception, legacy catches it and calls
///    older `apply_filters` with the same [`SimpleFilters`] dictionary, which
///    applies AND semantics over all parsed keys (including the ignored ones).
///
/// Tokenization failure (`tokenization_failed == true`):
/// * Legacy `shlex.split` raised before any token was processed. The except
///   clause therefore calls `apply_filters({})`, leaving rows unchanged.
///   `filters` is empty and `tokenization_error` records the diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleFilterPlan {
    pub filters: SimpleFilters,
    #[serde(default)]
    pub tokenization_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenization_error: Option<String>,
}

impl SimpleFilterPlan {
    /// Whether legacy starts by evaluating the OR path (false means it jumps
    /// straight to the AND fallback with empty filters).
    pub fn starts_with_or(&self) -> bool {
        !self.tokenization_failed
    }

    /// The filter dictionary passed to the older `apply_filters` AND fallback
    /// if OR evaluation raises.
    pub fn and_fallback_filters(&self) -> &SimpleFilters {
        &self.filters
    }
}

/// Parsed state and fallback chain for the legacy boolean path
/// (`apply_boolean_filters`).
///
/// `expression` is `None` when legacy `parse_boolean_filter` raised (for
/// example an invalid token without `=`). In that case legacy immediately
/// runs `apply_filters_simple_fallback(raw)`, represented by
/// [`BooleanFilterPlan::simple_fallback`]. The same fallback is used if
/// evaluating `expression` raises later (for example an unknown workbook
/// column or an empty non-agenda value list).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BooleanFilterPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<BooleanFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    pub simple_fallback: SimpleFilterPlan,
}

/// Complete legacy filter plan selected for a raw filter string.
///
/// Path selection mirrors the API/CLI/GUI: if the raw string is
/// whitespace-only (or empty) the legacy API applied no filter
/// ([`FilterPlan::Identity`]); otherwise the boolean path is selected iff the
/// raw string contains any of `&`, `|`, `~` **anywhere**, even inside quotes.
/// Otherwise the simple fallback path is selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterPlan {
    /// Empty/whitespace filter: rows are unchanged.
    Identity,
    /// Raw text contained none of `&`, `|`, `~`.
    Simple(SimpleFilterPlan),
    /// Raw text contained `&`, `|`, or `~` (even inside quotes).
    Boolean(BooleanFilterPlan),
}

/// Alternate name for [`FilterPlan`] emphasizing legacy parity.
pub type LegacyFilterPlan = FilterPlan;

impl FilterPlan {
    /// Whether this plan represents an empty/unfiltered request.
    pub fn is_identity(&self) -> bool {
        matches!(self, Self::Identity)
    }

    /// Whether the legacy boolean path was selected.
    pub fn uses_boolean_path(&self) -> bool {
        matches!(self, Self::Boolean(_))
    }

    /// Returns the parsed boolean expression when the boolean path was
    /// selected and parsed successfully.
    pub fn boolean_expression(&self) -> Option<&BooleanFilter> {
        match self {
            Self::Boolean(plan) => plan.expression.as_ref(),
            Self::Identity | Self::Simple(_) => None,
        }
    }

    /// Returns the parsed boolean expression, including an empty expression
    /// when the boolean path was selected but has no conditions.
    pub fn boolean_filter(&self) -> Option<&BooleanFilter> {
        self.boolean_expression()
    }

    /// Returns the simple filter dictionary when the simple path was
    /// selected.
    pub fn simple_filters(&self) -> Option<&SimpleFilters> {
        match self {
            Self::Simple(plan) => Some(&plan.filters),
            Self::Identity | Self::Boolean(_) => None,
        }
    }
}
