//! Legacy SA3 filter text parser.
//!
//! This module ports the parsing half of the legacy
//! `sa3_document_manager.py` filter pipeline without evaluating any rows:
//!
//! * [`parse_filter_keywords`] — quote-aware comma splitting with the legacy
//!   state machine.
//! * [`tokenize_filter`] — naive operator spacing followed by a bounded
//!   POSIX-shell-like splitter (`shlex.split` semantics) and legacy
//!   whitespace-split fallback.
//! * [`parse_boolean_filter`] / [`parse_condition`] — legacy boolean
//!   condition parsing.
//! * [`parse_simple_filters`] — legacy simple fallback dictionary parsing.
//! * [`parse_legacy_filter`] — totals path selection plus the complete
//!   fallback chain as a [`FilterPlan`].

use thiserror::Error;

use crate::filter::ast::{
    BoolOp, BooleanFilter, BooleanFilterPlan, Condition, Field, FilterPlan, SimpleFilterPlan,
    SimpleFilters,
};

/// Strict parsing errors matching legacy `ValueError` conditions.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FilterParseError {
    /// Python `shlex.split` raises `ValueError("No closing quotation")`.
    #[error("No closing quotation")]
    NoClosingQuote,
    /// Python `shlex.split` raises `ValueError("No escaped character")`.
    #[error("No escaped character")]
    NoEscapedCharacter,
    /// Legacy `parse_condition` raises for a token without `=`.
    #[error("Invalid condition format: {0}")]
    InvalidCondition(String),
}

fn is_shlex_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

/// Bounded POSIX-mode `shlex.split(s)` compatible tokenizer.
///
/// Legacy calls `shlex.split(text)` with default POSIX semantics and
/// `comments=False`. The rules implemented here match that behavior:
///
/// * ASCII space, tab, CR and LF separate tokens;
/// * single quotes preserve everything literally through the closing quote;
/// * double quotes preserve everything except `\"` and `\\`, which yield the
///   quote/backslash character (other backslash sequences inside double
///   quotes keep the backslash, matching Python `shlex`);
/// * outside quotes a backslash escapes the next character verbatim;
/// * an unclosed quote raises [`FilterParseError::NoClosingQuote`] and a
///   trailing backslash raises [`FilterParseError::NoEscapedCharacter`];
/// * an empty quoted token (`""` or `''`) is emitted as `""`, as in Python.
///
/// Empty tokens are included here; callers that want legacy
/// `tokenize_filter` behavior filter them out.
pub fn shlex_split(input: &str) -> Result<Vec<String>, FilterParseError> {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        DoubleQuote,
    }

    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut state = State::Normal;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match state {
            State::Normal => {
                if is_shlex_whitespace(ch) {
                    if !token.is_empty() || quoted {
                        tokens.push(std::mem::take(&mut token));
                        quoted = false;
                    }
                } else if ch == '\\' {
                    match chars.next() {
                        Some(escaped) => token.push(escaped),
                        None => return Err(FilterParseError::NoEscapedCharacter),
                    }
                } else if ch == '\'' {
                    quoted = true;
                    state = State::SingleQuote;
                } else if ch == '"' {
                    quoted = true;
                    state = State::DoubleQuote;
                } else {
                    token.push(ch);
                }
            }
            State::SingleQuote => {
                if ch == '\'' {
                    state = State::Normal;
                } else {
                    token.push(ch);
                }
            }
            State::DoubleQuote => {
                if ch == '"' {
                    state = State::Normal;
                } else if ch == '\\' {
                    match chars.next() {
                        Some(escaped) if escaped == '"' || escaped == '\\' => token.push(escaped),
                        Some(escaped) => {
                            token.push('\\');
                            token.push(escaped);
                        }
                        None => return Err(FilterParseError::NoEscapedCharacter),
                    }
                } else {
                    token.push(ch);
                }
            }
        }
    }

    if state != State::Normal {
        return Err(FilterParseError::NoClosingQuote);
    }
    if !token.is_empty() || quoted {
        tokens.push(token);
    }
    Ok(tokens)
}

/// Inserts spaces around every `&`, `|` and `~` character, like legacy
/// `re.sub(r'([&|~])', r' \1 ', filter_str)`.
///
/// This is deliberately naive: characters inside quotes are also surrounded
/// by spaces, which is why `title="R&D"` tokenizes to the single token
/// `title=R & D` in the legacy pipeline.
fn space_operators(input: &str) -> String {
    let mut output = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        if matches!(ch, '&' | '|' | '~') {
            output.push(' ');
            output.push(ch);
            output.push(' ');
        } else {
            output.push(ch);
        }
    }
    output
}

/// Legacy `tokenize_filter`: space around operators, then `shlex.split`, then
/// trim/filter empty tokens.
///
/// On a `shlex` error (unclosed quote or trailing backslash) legacy falls
/// back to `spaced.split()` on the already-spaced string, so quotes and
/// backslashes remain literal and operator tokens stay separated. The exact
/// fallback tokens are preserved here; the only documented difference from
/// Python is that Rust's `split_whitespace` uses Unicode whitespace (Python's
/// `str.split()` also splits on Unicode whitespace), while the shlex path
/// uses Python's exact four ASCII whitespace characters.
pub fn tokenize_filter(filter_str: &str) -> Vec<String> {
    let spaced = space_operators(filter_str);
    let tokens = match shlex_split(&spaced) {
        Ok(tokens) => tokens,
        Err(_) => spaced.split_whitespace().map(str::to_owned).collect(),
    };
    tokens
        .into_iter()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
        .collect()
}

/// Legacy `parse_filter_keywords`: quote-aware comma split.
///
/// Commas split parts naively first; a part starting and ending with `"` is
/// unwrapped; a part starting with `"` opens a quoted keyword spanning commas;
/// parts inside the quoted keyword are re-joined with commas after trimming;
/// an unclosed quote is still emitted. Empty keywords are dropped.
///
/// Legacy wrapped this in `try/except` with a simple comma-split fallback.
/// That fallback cannot be reached for a Rust `&str` because none of the
/// string operations can raise; the legacy simple split behavior
/// (`split(',')` then trim/filter) is the degenerate path covered by the
/// table tests.
pub fn parse_filter_keywords(filter_value: &str) -> Vec<String> {
    let mut keywords: Vec<String> = Vec::new();
    let mut current_quoted = String::new();
    let mut in_quote = false;

    for raw_part in filter_value.split(',') {
        let part = raw_part.trim();
        if !in_quote && part.starts_with('"') && part.ends_with('"') && part.len() > 1 {
            keywords.push(part[1..part.len() - 1].to_owned());
        } else if !in_quote && part.starts_with('"') {
            in_quote = true;
            current_quoted = part[1..].to_owned();
        } else if in_quote && part.ends_with('"') {
            current_quoted.push(',');
            current_quoted.push_str(&part[..part.len() - 1]);
            keywords.push(std::mem::take(&mut current_quoted));
            in_quote = false;
        } else if in_quote {
            current_quoted.push(',');
            current_quoted.push_str(part);
        } else {
            keywords.push(part.to_owned());
        }
    }

    if in_quote {
        keywords.push(current_quoted);
    }

    keywords
        .into_iter()
        .map(|keyword| keyword.trim().to_owned())
        .filter(|keyword| !keyword.is_empty())
        .collect()
}

/// Legacy `parse_condition`: split on the first `=`, trim field and value,
/// and split values with [`parse_filter_keywords`].
///
/// The field is mapped with [`Field::from_legacy_key`]; unknown and empty
/// fields are preserved as [`Field::Unknown`] (legacy did not validate the
/// column until evaluation).
pub fn parse_condition(
    condition_str: &str,
    is_negated: bool,
) -> Result<Condition, FilterParseError> {
    match condition_str.split_once('=') {
        Some((field_str, value_str)) => Ok(Condition {
            field: Field::from_legacy_key(field_str.trim()),
            values: parse_filter_keywords(value_str.trim()),
            negated: is_negated,
        }),
        None => Err(FilterParseError::InvalidCondition(condition_str.to_owned())),
    }
}

/// Parses a legacy boolean filter expression.
///
/// Behavior matches `parse_boolean_filter`:
///
/// * `~` sets a pending negation flag for the condition being assembled. It
///   is not a boolean operator and does not toggle; repeated `~` keeps the
///   flag set. A `~` after a condition but before `&`/`|` still negates that
///   condition because the condition is flushed by the following operator.
/// * `&` and `|` flush any pending condition (with the pending negation) and
///   record an operator. An operator with no pending condition does not clear
///   the pending negation flag (`title=a & ~ & source=b` negates `source`).
/// * Non-operator tokens are concatenated **without a separator** into the
///   current condition, matching legacy `''.join(current_condition)` (so
///   `title = foo` becomes `title=foo`, while `title=foo bar` becomes
///   `title=foobar`).
/// * A token without `=` raises [`FilterParseError::InvalidCondition`], which
///   in the legacy pipeline triggers the simple fallback.
///
/// The returned [`BooleanFilter::operators`] is canonicalised to the legacy
/// effective prefix (`conditions.len() - 1`): legacy never reads trailing
/// operators, so `title=a &` parses to one condition and no operators.
/// Leading operators are kept because legacy pairs operators positionally
/// (`| title=a & source=b` uses `|` between `title` and `source`).
pub fn parse_boolean_filter(filter_str: &str) -> Result<BooleanFilter, FilterParseError> {
    let tokens = tokenize_filter(filter_str);
    let mut conditions = Vec::new();
    let mut raw_operators = Vec::new();
    let mut current_condition: Vec<String> = Vec::new();
    let mut current_negated = false;

    for token in tokens {
        match token.as_str() {
            "~" => current_negated = true,
            "&" | "|" => {
                if !current_condition.is_empty() {
                    let joined = current_condition.concat();
                    conditions.push(parse_condition(&joined, current_negated)?);
                    current_condition.clear();
                    current_negated = false;
                }
                raw_operators.push(if token == "&" {
                    BoolOp::And
                } else {
                    BoolOp::Or
                });
            }
            _ => current_condition.push(token),
        }
    }

    if !current_condition.is_empty() {
        let joined = current_condition.concat();
        conditions.push(parse_condition(&joined, current_negated)?);
    }

    Ok(BooleanFilter::from_parts(conditions, raw_operators))
}

fn simple_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|item| item.trim().to_owned())
        .collect()
}

/// Legacy simple fallback dictionary parsing (`apply_filters_simple_fallback`
/// loop body).
///
/// Uses plain [`shlex_split`] on the raw text (no operator spacing). For each
/// token containing `=` the text is split on the first `=` and stored by
/// exact key:
///
/// * `agenda`, `source`, `wi`, `spec`, `type`, `release`: simple comma split
///   with each item trimmed (no quote handling; empty items are kept);
/// * `agenda_desc`, `title`, `status`: raw string value;
/// * unknown keys and tokens without `=`: silently ignored.
///
/// Repeating a key overwrites the previous value (legacy dict assignment).
/// A tokenization error is returned so [`parse_legacy_filter`] can model the
/// legacy `except` branch (`apply_filters({})`).
pub fn parse_simple_filters(filter_str: &str) -> Result<SimpleFilters, FilterParseError> {
    let tokens = shlex_split(filter_str)?;
    let mut filters = SimpleFilters::default();

    for param in tokens {
        if let Some((key, value)) = param.split_once('=') {
            match key {
                "agenda" => filters.agenda = Some(simple_list(value)),
                "agenda_desc" => filters.agenda_desc = Some(value.to_owned()),
                "source" => filters.source = Some(simple_list(value)),
                "title" => filters.title = Some(value.to_owned()),
                "status" => filters.status = Some(value.to_owned()),
                "wi" => filters.wi = Some(simple_list(value)),
                "spec" => filters.spec = Some(simple_list(value)),
                "type" => filters.doc_type = Some(simple_list(value)),
                "release" => filters.release = Some(simple_list(value)),
                _ => {}
            }
        }
    }

    Ok(filters)
}

/// Whether the legacy API/CLI/GUI selected the boolean path.
///
/// Legacy checked for any of `&`, `|`, `~` as a raw substring, including
/// inside quotes: `title="R&D"` selects the boolean path even though no
/// operator token is present after tokenization.
pub fn uses_boolean_path(filter_str: &str) -> bool {
    filter_str.chars().any(|ch| matches!(ch, '&' | '|' | '~'))
}

fn simple_plan(filter_str: &str) -> SimpleFilterPlan {
    match parse_simple_filters(filter_str) {
        Ok(filters) => SimpleFilterPlan {
            filters,
            tokenization_failed: false,
            tokenization_error: None,
        },
        Err(error) => SimpleFilterPlan {
            filters: SimpleFilters::default(),
            tokenization_failed: true,
            tokenization_error: Some(error.to_string()),
        },
    }
}

/// Parses a raw legacy filter string into the complete legacy execution plan.
///
/// * Empty or whitespace-only input yields [`FilterPlan::Identity`].
/// * Input containing any `&`, `|`, or `~` character anywhere selects the
///   boolean path. Its strict expression is parsed when possible; the simple
///   fallback plan is always attached because legacy falls back to it on both
///   parse errors (recorded in `parse_error`, `expression == None`) and any
///   evaluation error.
/// * Input without those characters selects the simple path; a tokenization
///   error is recorded on the plan (`tokenization_failed == true`, empty
///   filters), matching the legacy except branch that calls
///   `apply_filters({})`.
pub fn parse_legacy_filter(filter_str: &str) -> FilterPlan {
    if filter_str.trim().is_empty() {
        return FilterPlan::Identity;
    }

    if uses_boolean_path(filter_str) {
        let simple_fallback = simple_plan(filter_str);
        let (expression, parse_error) = match parse_boolean_filter(filter_str) {
            Ok(expression) => (Some(expression), None),
            Err(error) => (None, Some(error.to_string())),
        };
        FilterPlan::Boolean(BooleanFilterPlan {
            expression,
            parse_error,
            simple_fallback,
        })
    } else {
        FilterPlan::Simple(simple_plan(filter_str))
    }
}
