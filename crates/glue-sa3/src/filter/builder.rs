//! Structured filter builder and AST-to-legacy-text rendering.
//!
//! The builder composes [`Condition`]s with `&`/`|` operators into a
//! [`BooleanFilter`]. It does **not** introduce operator precedence: the
//! expression is always evaluated left-to-right like the legacy boolean
//! evaluator, so `a | b & c` means `(a | b) & c`.
//!
//! Canonical legacy text rendering:
//!
//! * each keyword value is wrapped in legacy `parse_filter_keywords` double
//!   quotes (`"post quantum"`) and values are joined with commas;
//! * the whole `field=value_repr` token is single-quoted with POSIX shell
//!   single-quote escaping (`'` becomes `'\''`), preserving spaces, commas,
//!   `=`, quotes and backslashes through `shlex.split`;
//! * negation renders as `~ ` before the condition token;
//! * a single unnegated condition gets a trailing ` &` (ignored by legacy
//!   evaluation) so the raw text selects the legacy boolean path; otherwise a
//!   single `spec=...` style condition would be routed to the simple fallback
//!   path where those fields are silently ignored.
//!
//! Legacy `tokenize_filter` inserts spaces around every `&`, `|` and `~`
//! **before** shell tokenization, including inside quotes. Consequently a
//! value containing one of those characters cannot be represented losslessly
//! in legacy boolean text: this renderer still quotes it safely (so it stays
//! one condition token), and the legacy parser sees the spaces it inserted
//! around the operator character (for example `R&D` becomes `R & D`). This is
//! a legacy parser limitation pinned by tests, not a builder escaping bug.

use crate::filter::ast::{BoolOp, BooleanFilter, Condition, Field};
use crate::filter::parse::uses_boolean_path;

/// POSIX shell single-quotes a token so `shlex.split` yields the token
/// verbatim.
///
/// Single quotes are represented with the standard close/escape/reopen
/// sequence `'\''`; characters outside single quotes only appear as that
/// escape. All other characters (including double quotes, spaces, commas,
/// backslashes, newlines) are preserved literally.
pub fn shell_quote(token: &str) -> String {
    let mut quoted = String::with_capacity(token.len() + 2);
    quoted.push('\'');
    for ch in token.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Renders a condition's `field=values` token with legacy-safe quoting.
///
/// Values are canonicalised like [`Condition::new`] (trimmed, empty values
/// dropped), each wrapped in literal double quotes for legacy
/// `parse_filter_keywords`, and the whole token is shell single-quoted.
pub fn render_condition_token(condition: &Condition) -> String {
    let values: Vec<String> = condition
        .values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| format!("\"{value}\""))
        .collect();
    let token = format!("{}={}", condition.field.legacy_key(), values.join(","));
    shell_quote(&token)
}

/// Renders one condition as legacy text (with `~ ` prefix when negated).
///
/// This is a condition fragment, not a complete filter for a lone unnegated
/// condition; use [`render_boolean_filter`] for a full boolean expression that
/// is guaranteed to select the legacy boolean path.
pub fn render_condition(condition: &Condition) -> String {
    let token = render_condition_token(condition);
    if condition.negated {
        format!("~ {token}")
    } else {
        token
    }
}

impl Condition {
    /// Canonical legacy text for this condition fragment.
    pub fn to_legacy_text(&self) -> String {
        render_condition(self)
    }
}

/// Renders a [`BooleanFilter`] as canonical legacy text.
///
/// Adjacent conditions are joined with their effective operator; missing
/// operators default to `&` for malformed hand-built ASTs (parser/builder
/// output always has the exact effective operator count). Extra trailing
/// operators are ignored. If the result is nonempty and contains none of
/// `&`, `|`, `~`, a trailing ` &` is appended so
/// [`parse_legacy_filter`](crate::filter::parse::parse_legacy_filter) selects
/// the boolean path. An empty expression renders as the empty string.
pub fn render_boolean_filter(filter: &BooleanFilter) -> String {
    if filter.conditions.is_empty() {
        return String::new();
    }

    let mut text = String::new();
    for (index, condition) in filter.conditions.iter().enumerate() {
        if index > 0 {
            let operator = filter
                .operators
                .get(index - 1)
                .copied()
                .unwrap_or(BoolOp::And);
            text.push(' ');
            text.push_str(operator.symbol());
            text.push(' ');
        }
        if condition.negated {
            text.push_str("~ ");
        }
        text.push_str(&render_condition_token(condition));
    }

    if !uses_boolean_path(&text) {
        text.push_str(" &");
    }
    text
}

impl BooleanFilter {
    /// Canonical legacy text that parses back to this expression's effective
    /// condition/operator sequence via
    /// [`parse_legacy_filter`](crate::filter::parse::parse_legacy_filter).
    pub fn to_legacy_text(&self) -> String {
        render_boolean_filter(self)
    }
}

/// Small builder for structured boolean filter composition.
///
/// Conditions are appended in call order; [`FilterBuilder::and`] and
/// [`FilterBuilder::or`] add the operator between the previous condition and
/// the new one. The first appended condition never creates a leading
/// operator. The resulting expression is strictly left-to-right (no
/// precedence); see [`BooleanFilter`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterBuilder {
    conditions: Vec<Condition>,
    operators: Vec<BoolOp>,
}

impl FilterBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a condition with `&` before it (or as the first condition).
    pub fn and(mut self, condition: Condition) -> Self {
        self.push(BoolOp::And, condition);
        self
    }

    /// Appends a condition with `|` before it (or as the first condition).
    pub fn or(mut self, condition: Condition) -> Self {
        self.push(BoolOp::Or, condition);
        self
    }

    /// Convenience for [`FilterBuilder::and`] with a fresh
    /// [`Condition::new`].
    pub fn and_field<I, S>(self, field: Field, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.and(Condition::new(field, values))
    }

    /// Convenience for [`FilterBuilder::or`] with a fresh
    /// [`Condition::new`].
    pub fn or_field<I, S>(self, field: Field, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.or(Condition::new(field, values))
    }

    fn push(&mut self, operator: BoolOp, condition: Condition) {
        if !self.conditions.is_empty() {
            self.operators.push(operator);
        }
        self.conditions.push(condition);
    }

    /// Whether no conditions have been added.
    pub fn is_empty(&self) -> bool {
        self.conditions.is_empty()
    }

    /// Number of added conditions.
    pub fn len(&self) -> usize {
        self.conditions.len()
    }

    /// Builds a [`BooleanFilter`] snapshot of the current builder state.
    pub fn build(&self) -> BooleanFilter {
        BooleanFilter {
            conditions: self.conditions.clone(),
            operators: self.operators.clone(),
        }
    }

    /// Consumes the builder into a [`BooleanFilter`].
    pub fn into_boolean_filter(self) -> BooleanFilter {
        BooleanFilter {
            conditions: self.conditions,
            operators: self.operators,
        }
    }

    /// Renders the current expression as canonical legacy text.
    pub fn to_text(&self) -> String {
        render_boolean_filter(&self.build())
    }
}

impl From<FilterBuilder> for BooleanFilter {
    fn from(builder: FilterBuilder) -> Self {
        builder.into_boolean_filter()
    }
}
