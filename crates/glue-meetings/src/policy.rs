//! Four-part Mirko session policy model and templates (S6-01).
//!
//! A Mirko session compiles four separate, serializable policies:
//!
//! 1. [`IdentityPolicy`] — meeting id/title, accepted meeting tags and the
//!    first-tag matching compatibility rule.
//! 2. [`TdocLexicalPolicy`] — typed TDoc family/year/serial widths, accepted
//!    separators and context-restricted bare-number expansion.
//! 3. [`AgendaDialect`] — column keys/aliases, decision/type/for vocabularies,
//!    lineage columns, LS title-match thresholds and Excel sheet rules.
//! 4. [`RemoteLayout`] — source base path and per-session agenda/draft/excel
//!    relative paths.
//!
//! # Templates and explicit spelling
//!
//! [`PolicyTemplate`] has stable serialized spellings `"sa3"`, `"sa2"` and
//! `"sa1"` (readable aliases `"SA3"`, `"SA2"` and `"SA1"` are also accepted).
//! The [`PolicyTemplate`] and [`SessionPolicy`] constructors:
//!
//! * [`SessionPolicy::sa3`] — certified legacy SA3 policy: family `S3`,
//!   2-digit year + 4-digit serial (6 digits), legacy SA3 agenda dialect.
//! * [`SessionPolicy::sa2`] — lexical fixture only: family `S2`, 2-digit year +
//!   5-digit serial (7 digits). Its agenda dialect is a generic, uncertified
//!   dialect until real SA2 fixtures exist.
//! * [`SessionPolicy::sa1`] — named template, not certified. **Documented
//!   assumption:** SA1 uses a 2-digit year + 4-digit serial (6 digits), the same
//!   legacy six-digit total width as SA3; an explicit override/custom policy is
//!   required if a real SA1 fixture proves a different width.
//!
//! Template constructors carry a placeholder identity (`SA3#0`/`SA2#0`/`SA1#0`)
//! so the policy is valid for lexical tests; session creation uses
//! [`SessionPolicy::from_legacy_config`] or [`SessionPolicy::with_identity`].
//!
//! # Legacy v1 synthesis
//!
//! [`SessionPolicy::from_legacy_config`] builds a policy from the v1 fields
//! (`meeting.id`, `meeting.title`, optional `meeting_tags`,
//! `meeting.tdoc_series_prefix`). Missing/empty accepted tags become
//! `[meeting.id]`. The template is chosen by the prefix family (`S3` -> SA3,
//! `S2` -> SA2, `S1` -> SA1). Unknown families use the documented legacy
//! fallback: a 2-digit year + 4-digit serial (six digits total), a generic
//! uncertified agenda dialect and the same remote/path defaults. An explicit
//! [`PolicyOverride`] can select a template or override individual policy parts
//! for SA2/SA1 sessions without rewriting the v1 file.
//!
//! # TDoc matching and contexts
//!
//! Full TDoc forms use an explicit scanner (no permissive regex): configured
//! family, optional accepted separator, exact digit width (year + serial) and
//! legacy boundaries (the character before the family must not be ASCII
//! alphanumeric; a longer digit run does not match). Full forms are accepted in
//! [`TextContext::Agenda`], [`TextContext::Workbook`], [`TextContext::Mail`],
//! [`TextContext::FilenameHint`] and [`TextContext::ManualLink`], for any year.
//!
//! Bare numeric forms are accepted only in [`TextContext::FilenameHint`] and
//! [`TextContext::ManualLink`]. They follow the legacy filename-hint semantics:
//! a bare total-width run (`year + serial` digits, e.g. `263713` for SA3)
//! expands with the canonical family (`S3-263713`), and a bare serial-width run
//! (e.g. `3846`) expands with the session `tdoc_series_prefix` (`S3-263846`).
//! In `FilenameHint` bare tokens are only collected after legacy hint phrases
//! (`was`, `revision of`, `merger of`, `merging`, `merged`, ...) and their
//! connector runs, matching `mirko/ingest/filename.py`. In `ManualLink` bare
//! tokens are accepted directly. Agenda/workbook/mail generic text never
//! produces bare matches.
//!
//! [`TdocMatch::start`] and [`TdocMatch::end`] are UTF-8 **byte offsets** into
//! the original input text. Full matches and bare matches are deterministic and
//! non-overlapping, sorted by start offset.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Typed policy validation errors. No policy operation panics on bad input.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PolicyError {
    #[error("invalid meeting id: {0}")]
    InvalidMeetingId(String),

    #[error("invalid display title: {0}")]
    InvalidDisplayTitle(String),

    #[error("invalid meeting tag {tag:?}: {reason}")]
    InvalidTag { tag: String, reason: String },

    #[error("identity policy must accept at least one meeting tag")]
    NoAcceptedTags,

    #[error("invalid TDoc family {0:?}")]
    InvalidFamily(String),

    #[error("invalid TDoc series prefix {0:?}: expected '<family>-<2..4 digits>'")]
    InvalidSeriesPrefix(String),

    #[error("tdoc series prefix {prefix:?} does not match family {family:?}")]
    PrefixFamilyMismatch { prefix: String, family: String },

    #[error("invalid TDoc year width {0}; expected 1..=4")]
    InvalidYearDigits(u8),

    #[error("invalid TDoc serial width {0}; expected 1..=9")]
    InvalidSerialDigits(u8),

    #[error("invalid TDoc separator policy for {context}: at least one separator must be enabled")]
    InvalidSeparators { context: &'static str },

    #[error("invalid TDoc token {raw:?}: {reason}")]
    InvalidTdocFormat { raw: String, reason: String },

    #[error("TDoc {raw:?} belongs to group {found}, expected {expected}")]
    CrossGroupTdoc {
        raw: String,
        expected: String,
        found: String,
    },

    #[error("TDoc {raw:?} has {found} digits, expected {expected} ({family})")]
    WrongTdocWidth {
        raw: String,
        expected: usize,
        found: usize,
        family: String,
    },

    #[error("invalid agenda dialect: {0}")]
    InvalidAgendaDialect(String),

    #[error("invalid remote base path {0:?}")]
    InvalidRemoteBasePath(String),

    #[error("invalid remote relative path {field}: {value:?} ({reason})")]
    InvalidRemotePath {
        field: &'static str,
        value: String,
        reason: String,
    },

    #[error("policy template {template} does not match TDoc family {prefix_family:?}")]
    TemplateFamilyMismatch {
        template: PolicyTemplate,
        prefix_family: String,
    },

    #[error("invalid policy override: {0}")]
    InvalidOverride(String),
}

// ---------------------------------------------------------------------------
// Contexts and separators
// ---------------------------------------------------------------------------

/// Where text is being interpreted. Serde spelling is stable snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextContext {
    /// Agenda HTML table cells (full forms only).
    Agenda,
    /// Allocation workbook cells (full forms only).
    Workbook,
    /// Mail subject/body text (full forms only).
    Mail,
    /// Legacy filename hint parsing (full forms + hint-phrase bare forms).
    FilenameHint,
    /// User-supplied manual link text (full forms + bare forms).
    ManualLink,
}

impl TextContext {
    /// Stable snake_case identifier used in serialized policy and errors.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agenda => "agenda",
            Self::Workbook => "workbook",
            Self::Mail => "mail",
            Self::FilenameHint => "filename_hint",
            Self::ManualLink => "manual_link",
        }
    }

    /// All contexts in deterministic order.
    pub const ALL: [Self; 5] = [
        Self::Agenda,
        Self::Workbook,
        Self::Mail,
        Self::FilenameHint,
        Self::ManualLink,
    ];
}

/// Which separators are accepted between the family and digit run.
///
/// `none` permits the legacy glued form such as `S3260001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeparatorSet {
    /// ASCII `-` and the legacy Unicode dash forms.
    pub dash: bool,
    /// ASCII `_`.
    pub underscore: bool,
    /// One or more whitespace characters (including NBSP).
    pub space: bool,
    /// No separator at all (`S3` directly followed by digits).
    pub none: bool,
}

impl SeparatorSet {
    /// Legacy Mirko acceptance: `-`, `_`, space, and no separator.
    pub const fn legacy_default() -> Self {
        Self {
            dash: true,
            underscore: true,
            space: true,
            none: true,
        }
    }

    /// Alias for [`Self::legacy_default`].
    pub const fn all() -> Self {
        Self::legacy_default()
    }

    /// Whether at least one separator mode is enabled.
    pub const fn any(self) -> bool {
        self.dash || self.underscore || self.space || self.none
    }

    fn union(self, other: Self) -> Self {
        Self {
            dash: self.dash || other.dash,
            underscore: self.underscore || other.underscore,
            space: self.space || other.space,
            none: self.none || other.none,
        }
    }
}

/// Accepted separators for each text context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSeparators {
    pub agenda: SeparatorSet,
    pub workbook: SeparatorSet,
    pub mail: SeparatorSet,
    pub filename_hint: SeparatorSet,
    pub manual_link: SeparatorSet,
}

impl ContextSeparators {
    /// Every context accepts the full legacy separator set.
    pub const fn legacy_default() -> Self {
        Self {
            agenda: SeparatorSet::legacy_default(),
            workbook: SeparatorSet::legacy_default(),
            mail: SeparatorSet::legacy_default(),
            filename_hint: SeparatorSet::legacy_default(),
            manual_link: SeparatorSet::legacy_default(),
        }
    }

    /// Separator policy for a specific context.
    pub const fn for_context(&self, context: TextContext) -> &SeparatorSet {
        match context {
            TextContext::Agenda => &self.agenda,
            TextContext::Workbook => &self.workbook,
            TextContext::Mail => &self.mail,
            TextContext::FilenameHint => &self.filename_hint,
            TextContext::ManualLink => &self.manual_link,
        }
    }

    fn union(&self) -> SeparatorSet {
        self.agenda
            .union(self.workbook)
            .union(self.mail)
            .union(self.filename_hint)
            .union(self.manual_link)
    }
}

// ---------------------------------------------------------------------------
// TDoc policy, keys and matches
// ---------------------------------------------------------------------------

/// One TDoc match found in text.
///
/// `start`/`end` are UTF-8 byte offsets into the original input string.
/// `raw` preserves the original spelling/separators/case; `canonical` is the
/// policy's canonical form such as `S3-260001`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdocMatch {
    pub raw: String,
    pub canonical: String,
    pub start: usize,
    pub end: usize,
}

/// Parsed full TDoc key with policy-derived components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdocKey {
    /// Original token spelling (outer whitespace trimmed) passed to
    /// [`TdocLexicalPolicy::parse_full`].
    pub raw: String,
    /// Canonical full form such as `S3-260001`.
    pub canonical: String,
    /// Policy family/group such as `S3`.
    pub family: String,
    /// Year digits (2 for the standard templates), e.g. `26`.
    pub year: String,
    /// Serial digits (4 for SA3, 5 for SA2), e.g. `0001`.
    pub serial: String,
}

/// Typed TDoc lexical policy.
///
/// Full-form patterns are compiled by an explicit scanner, not a loose regex.
/// `year_digits + serial_digits` is the exact total digit width (SA3: 2+4=6,
/// SA2: 2+5=7). Full forms are never restricted to the current year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdocLexicalPolicy {
    /// Canonical uppercase family, e.g. `S3`.
    pub family: String,
    /// Session expansion prefix in canonical form, e.g. `S3-26`.
    pub series_prefix: String,
    /// Number of year digits (2 in all standard templates).
    pub year_digits: u8,
    /// Number of serial digits (SA3: 4, SA2: 5, SA1 assumption: 4).
    pub serial_digits: u8,
    /// Match family case-insensitively (legacy default: true).
    pub case_insensitive: bool,
    /// Accepted separators per context.
    pub separators: ContextSeparators,
}

impl TdocLexicalPolicy {
    /// Build and validate a policy with the legacy separator defaults and
    /// case-insensitive matching. Family/prefix letters are normalized to
    /// uppercase.
    pub fn new(
        family: &str,
        series_prefix: &str,
        year_digits: u8,
        serial_digits: u8,
    ) -> Result<Self, PolicyError> {
        let normalized_family = family.to_ascii_uppercase();
        let (prefix_family, prefix_digits) = decode_series_prefix(series_prefix)?;
        let normalized_prefix = format!("{}-{}", prefix_family.to_ascii_uppercase(), prefix_digits);
        let policy = Self {
            family: normalized_family,
            series_prefix: normalized_prefix,
            year_digits,
            serial_digits,
            case_insensitive: true,
            separators: ContextSeparators::legacy_default(),
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Total number of digits in a full TDoc tail.
    pub fn total_digits(&self) -> usize {
        usize::from(self.year_digits) + usize::from(self.serial_digits)
    }

    /// Canonical full formatting for a complete digit tail (year + serial).
    pub fn format_canonical(&self, digits: &str) -> String {
        format!("{}-{}", self.family, digits)
    }

    /// Validate family, widths, series prefix and separator sets.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.family.is_empty()
            || self.family.len() > 16
            || !self.family.chars().all(|c| c.is_ascii_alphanumeric())
            || !self.family.chars().any(|c| c.is_ascii_alphabetic())
            || self.family != self.family.to_ascii_uppercase()
        {
            return Err(PolicyError::InvalidFamily(self.family.clone()));
        }
        if !(1..=4).contains(&self.year_digits) {
            return Err(PolicyError::InvalidYearDigits(self.year_digits));
        }
        if !(1..=9).contains(&self.serial_digits) {
            return Err(PolicyError::InvalidSerialDigits(self.serial_digits));
        }
        let (prefix_family, _) = decode_series_prefix(&self.series_prefix)?;
        if prefix_family != self.family {
            return Err(PolicyError::PrefixFamilyMismatch {
                prefix: self.series_prefix.clone(),
                family: self.family.clone(),
            });
        }
        for context in TextContext::ALL {
            if !self.separators.for_context(context).any() {
                return Err(PolicyError::InvalidSeparators {
                    context: context.as_str(),
                });
            }
        }
        Ok(())
    }

    /// Find all non-overlapping full TDoc forms in `text`.
    ///
    /// Uses the union of separators accepted by any context; use
    /// [`Self::matches_for_context`] to enforce a specific context's separator
    /// policy and the bare-number restrictions.
    pub fn find_full_matches(&self, text: &str) -> Vec<TdocMatch> {
        let separators = self.separators.union();
        scan_full_matches(text, self, &separators)
    }

    /// Find TDoc matches in `text` for one text context.
    ///
    /// Full forms are allowed in every context. Bare numeric forms are only
    /// returned for [`TextContext::FilenameHint`] (after legacy hint phrases)
    /// and [`TextContext::ManualLink`] (directly). Results are deterministic,
    /// non-overlapping and sorted by start byte offset.
    pub fn matches_for_context(&self, text: &str, context: TextContext) -> Vec<TdocMatch> {
        let separators = self.separators.for_context(context);
        let full = scan_full_matches(text, self, separators);
        match context {
            TextContext::Agenda | TextContext::Workbook | TextContext::Mail => full,
            TextContext::FilenameHint => self.filename_hint_matches(text, separators, full),
            TextContext::ManualLink => self.manual_link_matches(text, separators, full),
        }
    }

    /// Parse one standalone full TDoc token. Surrounding whitespace is ignored;
    /// any extra text, wrong width or cross-group token is a typed error.
    pub fn parse_full(&self, raw: &str) -> Result<TdocKey, PolicyError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PolicyError::InvalidTdocFormat {
                raw: raw.to_owned(),
                reason: "empty TDoc token".to_owned(),
            });
        }
        let matches = self.find_full_matches(trimmed);
        if matches.len() == 1 && matches[0].start == 0 && matches[0].end == trimmed.len() {
            let digits = &trimmed[trimmed.len() - self.total_digits()..];
            let year = &digits[..usize::from(self.year_digits)];
            let serial = &digits[usize::from(self.year_digits)..];
            return Ok(TdocKey {
                raw: trimmed.to_owned(),
                canonical: matches[0].canonical.clone(),
                family: self.family.clone(),
                year: year.to_owned(),
                serial: serial.to_owned(),
            });
        }
        Err(self.classify_parse_error(trimmed))
    }

    /// Canonicalize one standalone full TDoc token, or `None` if invalid.
    pub fn canonicalize(&self, raw: &str) -> Option<String> {
        self.parse_full(raw).ok().map(|key| key.canonical)
    }

    fn family_matches(&self, candidate: &str) -> bool {
        if self.case_insensitive {
            candidate.eq_ignore_ascii_case(&self.family)
        } else {
            candidate == self.family
        }
    }

    fn classify_parse_error(&self, raw: &str) -> PolicyError {
        let total = self.total_digits();
        let family_len = self.family.len();
        if raw.len() >= family_len && raw.is_char_boundary(family_len) {
            let head = &raw[..family_len];
            if self.family_matches(head) {
                let rest = &raw[family_len..];
                let (after_sep, had_sep) = if let Some((index, ch)) = rest.char_indices().next() {
                    if is_separator_char(ch) {
                        let after = index + ch.len_utf8();
                        let after = if is_space_char(ch) {
                            rest[after..]
                                .char_indices()
                                .find(|(_, next)| !is_space_char(*next))
                                .map(|(offset, _)| after + offset)
                                .unwrap_or(rest.len())
                        } else {
                            after
                        };
                        (&rest[after..], true)
                    } else {
                        (rest, false)
                    }
                } else {
                    (rest, false)
                };
                let digit_count = after_sep
                    .bytes()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count();
                if digit_count > 0 {
                    if digit_count != total {
                        return PolicyError::WrongTdocWidth {
                            raw: raw.to_owned(),
                            expected: total,
                            found: digit_count,
                            family: self.family.clone(),
                        };
                    }
                    return PolicyError::InvalidTdocFormat {
                        raw: raw.to_owned(),
                        reason: if had_sep {
                            "unexpected trailing characters or disallowed separator".to_owned()
                        } else {
                            "unexpected trailing characters".to_owned()
                        },
                    };
                }
                return PolicyError::InvalidTdocFormat {
                    raw: raw.to_owned(),
                    reason: format!(
                        "expected {family} followed by an accepted separator and {total} digits",
                        family = self.family
                    ),
                };
            }
        }

        // Detect another group token such as `S2-260001` or `R3-263011`.
        let lead_len = raw
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric())
            .count();
        if lead_len > 0 && lead_len < raw.len() {
            let candidate = &raw[..lead_len];
            let after_lead = &raw[lead_len..];
            if let Some(ch) = after_lead.chars().next() {
                if is_separator_char(ch) {
                    let after_sep = after_lead.trim_start_matches(is_separator_char);
                    let digit_count = after_sep
                        .bytes()
                        .take_while(|byte| byte.is_ascii_digit())
                        .count();
                    if digit_count > 0 && candidate.bytes().any(|byte| byte.is_ascii_alphabetic()) {
                        if candidate.eq_ignore_ascii_case(&self.family) {
                            return PolicyError::InvalidTdocFormat {
                                raw: raw.to_owned(),
                                reason: "family case does not match case-sensitive policy"
                                    .to_owned(),
                            };
                        }
                        return PolicyError::CrossGroupTdoc {
                            raw: raw.to_owned(),
                            expected: self.family.clone(),
                            found: candidate.to_ascii_uppercase(),
                        };
                    }
                }
            }
        }

        PolicyError::InvalidTdocFormat {
            raw: raw.to_owned(),
            reason: format!(
                "expected {family} with {year}+{serial} digits",
                family = self.family,
                year = self.year_digits,
                serial = self.serial_digits
            ),
        }
    }

    fn filename_hint_matches(
        &self,
        text: &str,
        separators: &SeparatorSet,
        full: Vec<TdocMatch>,
    ) -> Vec<TdocMatch> {
        let normalized = NormalizedHintText::new(text);
        let mut extras: Vec<TdocMatch> = Vec::new();
        let mut search_pos = 0usize;

        while let Some((hint_start, hint_end)) =
            find_next_hint(&normalized.text, search_pos, self, separators)
        {
            let _ = hint_start;
            search_pos = hint_end;
            let mut pos = hint_end;
            loop {
                pos = skip_hint_separators(&normalized.text, pos);
                if pos >= normalized.text.len() {
                    break;
                }

                if let Some(token) = match_full_at(&normalized.text, pos, self, separators, false) {
                    if let Some((orig_start, orig_end)) = normalized.orig_range(pos, token.end) {
                        let canonical = self.format_canonical(token.digits);
                        extras.push(TdocMatch {
                            raw: text[orig_start..orig_end].to_owned(),
                            canonical,
                            start: orig_start,
                            end: orig_end,
                        });
                    }
                    pos = token.end;
                    continue;
                }

                let digit_start = pos;
                let mut end = pos;
                while end < normalized.text.len()
                    && normalized.text.as_bytes()[end].is_ascii_digit()
                {
                    end += 1;
                }
                if end == digit_start {
                    break;
                }
                let digits = &normalized.text[digit_start..end];
                let canonical = if digits.len() == self.total_digits() {
                    Some(self.format_canonical(digits))
                } else if digits.len() == usize::from(self.serial_digits) {
                    Some(format!("{}{}", self.series_prefix, digits))
                } else {
                    None
                };
                let Some(canonical) = canonical else {
                    break;
                };
                if let Some((orig_start, orig_end)) = normalized.orig_range(digit_start, end) {
                    extras.push(TdocMatch {
                        raw: text[orig_start..orig_end].to_owned(),
                        canonical,
                        start: orig_start,
                        end: orig_end,
                    });
                }
                pos = end;
            }
        }

        merge_with_full(full, extras)
    }

    fn manual_link_matches(
        &self,
        text: &str,
        _separators: &SeparatorSet,
        full: Vec<TdocMatch>,
    ) -> Vec<TdocMatch> {
        let mut extras = Vec::new();
        let bytes = text.as_bytes();
        let mut index = 0usize;
        while index < bytes.len() {
            if bytes[index].is_ascii_digit() {
                let start = index;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
                let end = index;
                if !manual_bare_boundary_ok(text, start, end) {
                    continue;
                }
                let digits = &text[start..end];
                let canonical = if digits.len() == self.total_digits() {
                    Some(self.format_canonical(digits))
                } else if digits.len() == usize::from(self.serial_digits) {
                    Some(format!("{}{}", self.series_prefix, digits))
                } else {
                    None
                };
                if let Some(canonical) = canonical {
                    extras.push(TdocMatch {
                        raw: digits.to_owned(),
                        canonical,
                        start,
                        end,
                    });
                }
            } else {
                let ch = text[index..]
                    .chars()
                    .next()
                    .expect("index is a char boundary");
                index += ch.len_utf8();
            }
        }
        merge_with_full(full, extras)
    }
}

#[derive(Debug, Clone, Copy)]
struct FullToken<'a> {
    end: usize,
    digits: &'a str,
}

fn decode_series_prefix(prefix: &str) -> Result<(&str, &str), PolicyError> {
    let Some((family, digits)) = prefix.split_once('-') else {
        return Err(PolicyError::InvalidSeriesPrefix(prefix.to_owned()));
    };
    if family.is_empty()
        || family.len() > 16
        || !family.chars().all(|c| c.is_ascii_alphanumeric())
        || !family.chars().any(|c| c.is_ascii_alphabetic())
        || !(2..=4).contains(&digits.len())
        || !digits.chars().all(|c| c.is_ascii_digit())
    {
        return Err(PolicyError::InvalidSeriesPrefix(prefix.to_owned()));
    }
    Ok((family, digits))
}

fn is_dash_char(ch: char) -> bool {
    matches!(
        ch,
        '-' | '\u{2010}'
            | '\u{2011}'
            | '\u{2012}'
            | '\u{2013}'
            | '\u{2014}'
            | '\u{2015}'
            | '\u{2212}'
    )
}

fn is_space_char(ch: char) -> bool {
    ch == '\u{a0}' || ch.is_whitespace()
}

fn is_separator_char(ch: char) -> bool {
    is_dash_char(ch) || ch == '_' || is_space_char(ch)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Match a full TDoc token anchored at `start`.
///
/// When `check_leading_boundary` is false the caller has already established
/// the legacy boundary (used for legacy hint-token collection).
fn match_full_at<'a>(
    text: &'a str,
    start: usize,
    policy: &TdocLexicalPolicy,
    separators: &SeparatorSet,
    check_leading_boundary: bool,
) -> Option<FullToken<'a>> {
    if start > text.len() || !text.is_char_boundary(start) {
        return None;
    }
    if check_leading_boundary {
        if let Some(prev) = text[..start].chars().next_back() {
            if prev.is_ascii_alphanumeric() {
                return None;
            }
        }
    }
    let family_end = start.checked_add(policy.family.len())?;
    if family_end > text.len() || !text.is_char_boundary(family_end) {
        return None;
    }
    let candidate = &text[start..family_end];
    let family_matches = if policy.case_insensitive {
        candidate.eq_ignore_ascii_case(&policy.family)
    } else {
        candidate == policy.family
    };
    if !family_matches {
        return None;
    }

    let pos = family_end;
    let next = text[pos..].chars().next();
    let digit_start = match next {
        Some(ch) if is_dash_char(ch) => {
            if !separators.dash {
                return None;
            }
            pos + ch.len_utf8()
        }
        Some('_') => {
            if !separators.underscore {
                return None;
            }
            pos + 1
        }
        Some(ch) if is_space_char(ch) => {
            if !separators.space {
                return None;
            }
            let mut end = pos;
            while let Some(sp) = text[end..].chars().next() {
                if is_space_char(sp) {
                    end += sp.len_utf8();
                } else {
                    break;
                }
            }
            end
        }
        _ => {
            if !separators.none {
                return None;
            }
            pos
        }
    };

    let mut end = digit_start;
    while end < text.len() && text.as_bytes()[end].is_ascii_digit() {
        end += 1;
    }
    let run_len = end - digit_start;
    if run_len != policy.total_digits() {
        return None;
    }
    Some(FullToken {
        end,
        digits: &text[digit_start..end],
    })
}

fn scan_full_matches(
    text: &str,
    policy: &TdocLexicalPolicy,
    separators: &SeparatorSet,
) -> Vec<TdocMatch> {
    let mut matches = Vec::new();
    let mut index = 0usize;
    let mut prev: Option<char> = None;
    while index < text.len() {
        let ch = text[index..]
            .chars()
            .next()
            .expect("index is on a char boundary");
        let boundary_ok = !prev.map(|c| c.is_ascii_alphanumeric()).unwrap_or(false);
        if boundary_ok {
            if let Some(token) = match_full_at(text, index, policy, separators, false) {
                let raw = &text[index..token.end];
                matches.push(TdocMatch {
                    raw: raw.to_owned(),
                    canonical: policy.format_canonical(token.digits),
                    start: index,
                    end: token.end,
                });
                prev = text[..token.end].chars().next_back();
                index = token.end;
                continue;
            }
        }
        prev = Some(ch);
        index += ch.len_utf8();
    }
    matches
}

fn overlaps(left: &TdocMatch, right: &TdocMatch) -> bool {
    left.start < right.end && right.start < left.end
}

fn merge_with_full(full: Vec<TdocMatch>, extras: Vec<TdocMatch>) -> Vec<TdocMatch> {
    let mut filtered: Vec<TdocMatch> = extras
        .into_iter()
        .filter(|extra| !full.iter().any(|existing| overlaps(existing, extra)))
        .collect();
    filtered.sort_by(|left, right| {
        (left.start, left.end, &left.canonical).cmp(&(right.start, right.end, &right.canonical))
    });
    let mut merged = full;
    merged.extend(filtered);
    merged.sort_by_key(|left| (left.start, left.end));
    let mut result: Vec<TdocMatch> = Vec::with_capacity(merged.len());
    for item in merged {
        if result.iter().any(|existing| overlaps(existing, &item)) {
            continue;
        }
        result.push(item);
    }
    result
}

// ---------------------------------------------------------------------------
// Legacy filename-hint normalization and phrase scanning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct HintChar {
    norm_start: usize,
    norm_end: usize,
    orig_start: usize,
    orig_end: usize,
}

struct NormalizedHintText {
    text: String,
    origins: Vec<HintChar>,
}

impl NormalizedHintText {
    fn new(raw: &str) -> Self {
        let mut text = String::new();
        let mut origins: Vec<HintChar> = Vec::new();
        let mut index = 0usize;
        while index < raw.len() {
            let ch = raw[index..]
                .chars()
                .next()
                .expect("index is on a char boundary");
            let next = index + ch.len_utf8();
            if is_space_char(ch) {
                let run_start = index;
                let mut run_end = next;
                let mut cursor = next;
                while cursor < raw.len() {
                    let candidate = raw[cursor..]
                        .chars()
                        .next()
                        .expect("cursor is on a char boundary");
                    if !is_space_char(candidate) {
                        break;
                    }
                    cursor += candidate.len_utf8();
                    run_end = cursor;
                }
                if !text.is_empty() {
                    let norm_start = text.len();
                    text.push(' ');
                    origins.push(HintChar {
                        norm_start,
                        norm_end: norm_start + 1,
                        orig_start: run_start,
                        orig_end: run_end,
                    });
                }
                index = cursor;
            } else {
                let mapped = if is_dash_char(ch) { '-' } else { ch };
                let norm_start = text.len();
                text.push(mapped);
                origins.push(HintChar {
                    norm_start,
                    norm_end: text.len(),
                    orig_start: index,
                    orig_end: next,
                });
                index = next;
            }
        }
        if text.ends_with(' ') {
            text.pop();
            origins.pop();
        }
        Self { text, origins }
    }

    fn orig_range(&self, norm_start: usize, norm_end: usize) -> Option<(usize, usize)> {
        let first = self
            .origins
            .iter()
            .find(|entry| entry.norm_start == norm_start)?;
        let last = self
            .origins
            .iter()
            .rev()
            .find(|entry| entry.norm_end == norm_end)?;
        Some((first.orig_start, last.orig_end))
    }
}

const HINT_PHRASES: &[&str] = &[
    "mergering",
    "merger of",
    "merger_of",
    "merger-of",
    "merge of",
    "merge_of",
    "merge-of",
    "merging",
    "merged",
    "merger",
    "revision of",
    "revision_of",
    "revision-of",
    "was",
];

fn is_ascii_letter_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

fn find_next_hint(
    text: &str,
    from: usize,
    policy: &TdocLexicalPolicy,
    separators: &SeparatorSet,
) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < text.len() {
        if index > 0 && !text.is_char_boundary(index) {
            index += 1;
            continue;
        }
        for phrase in HINT_PHRASES {
            let end = index + phrase.len();
            if end > bytes.len() {
                continue;
            }
            if !bytes[index..end].eq_ignore_ascii_case(phrase.as_bytes()) {
                continue;
            }
            let prev_ok = index == 0 || !is_ascii_letter_byte(bytes[index - 1]);
            if !prev_ok {
                continue;
            }
            let next_ok = end == bytes.len()
                || !is_ascii_letter_byte(bytes[end])
                || match_full_at(text, end, policy, separators, false).is_some();
            if next_ok {
                return Some((index, end));
            }
        }
        let ch = text[index..].chars().next()?;
        index += ch.len_utf8();
    }
    None
}

fn skip_hint_separators(text: &str, mut pos: usize) -> usize {
    loop {
        let mut advanced = false;
        while pos < text.len() {
            let ch = text[pos..].chars().next().expect("char boundary");
            if is_space_char(ch) || matches!(ch, ',' | '_' | '+' | '-' | '&') {
                pos += ch.len_utf8();
                advanced = true;
            } else {
                break;
            }
        }
        let remaining = &text[pos..];
        if remaining.len() >= 3 && remaining.as_bytes()[..3].eq_ignore_ascii_case(b"and") {
            let prev_ok = text[..pos]
                .chars()
                .next_back()
                .map(|ch| !is_word_char(ch))
                .unwrap_or(true);
            let next_ok = text[pos + 3..]
                .chars()
                .next()
                .map(|ch| !is_word_char(ch))
                .unwrap_or(true);
            if prev_ok && next_ok {
                pos += 3;
                continue;
            }
        }
        if !advanced {
            break;
        }
    }
    pos
}

fn manual_bare_boundary_ok(text: &str, start: usize, end: usize) -> bool {
    let prev = text[..start].chars().next_back();
    let next = text[end..].chars().next();
    if prev.map(|ch| ch.is_ascii_alphanumeric()).unwrap_or(false)
        || next.map(|ch| ch.is_ascii_alphanumeric()).unwrap_or(false)
    {
        return false;
    }
    if let Some(prev_ch) = prev {
        if is_dash_char(prev_ch) || prev_ch == '_' {
            if let Some(before) = text[..start - prev_ch.len_utf8()].chars().next_back() {
                if before.is_ascii_alphanumeric() {
                    return false;
                }
            }
        }
        if is_space_char(prev_ch) {
            let before = text[..start].trim_end_matches(is_space_char);
            let word_start = before
                .char_indices()
                .rev()
                .find(|(_, ch)| is_space_char(*ch))
                .map(|(index, ch)| index + ch.len_utf8())
                .unwrap_or(0);
            let word = &before[word_start..];
            if word.len() <= 4
                && word.chars().all(|ch| ch.is_ascii_alphanumeric())
                && word.chars().any(|ch| ch.is_ascii_digit())
            {
                return false;
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Identity and meeting tags
// ---------------------------------------------------------------------------

/// Subject tag matching mode. Initial compatibility is [`Self::FirstDetected`];
/// matching any accepted tag is a documented future mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagMatchMode {
    /// Only the first detected subject tag is compared (legacy behavior).
    #[default]
    #[serde(alias = "first-detected", alias = "FirstDetected")]
    FirstDetected,
    /// Any detected subject tag may match (future explicit feature).
    #[serde(alias = "any-detected", alias = "AnyDetected")]
    AnyDetected,
}

/// One meeting tag found in text. Offsets are UTF-8 byte offsets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingTagMatch {
    pub raw: String,
    pub canonical: String,
    pub start: usize,
    pub end: usize,
}

/// Session/mail identity policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityPolicy {
    /// Meeting id, e.g. `SA3#130`.
    pub meeting_id: String,
    /// Human-readable display title.
    pub display_title: String,
    /// Accepted meeting tags in normalized display form.
    pub accepted_tags: Vec<String>,
    /// First-detected compatibility default.
    pub tag_match_mode: TagMatchMode,
}

impl IdentityPolicy {
    /// Build an identity policy. Missing or empty `accepted_tags` becomes
    /// `[meeting_id]`; explicit tags are canonicalized (where possible),
    /// trimmed and deduplicated by legacy comparison key.
    pub fn new(
        meeting_id: &str,
        display_title: &str,
        accepted_tags: Option<&[String]>,
    ) -> Result<Self, PolicyError> {
        if meeting_id.trim().is_empty() || meeting_id.chars().any(char::is_control) {
            return Err(PolicyError::InvalidMeetingId(meeting_id.to_owned()));
        }
        if display_title.trim().is_empty() || display_title.chars().any(char::is_control) {
            return Err(PolicyError::InvalidDisplayTitle(display_title.to_owned()));
        }
        let mut tags = Vec::new();
        let mut seen = BTreeSet::new();
        match accepted_tags {
            None => tags.push(meeting_id.to_owned()),
            Some([]) => tags.push(meeting_id.to_owned()),
            Some(source) => {
                for tag in source {
                    if tag.trim().is_empty() {
                        return Err(PolicyError::InvalidTag {
                            tag: tag.clone(),
                            reason: "must not be empty".to_owned(),
                        });
                    }
                    if tag.chars().any(char::is_control) {
                        return Err(PolicyError::InvalidTag {
                            tag: tag.clone(),
                            reason: "must not contain control characters".to_owned(),
                        });
                    }
                    let canonical = canonical_meeting_tag(tag)
                        .unwrap_or_else(|| tag.split_whitespace().collect::<Vec<_>>().join(" "));
                    let key = normalize_meeting_tag(&canonical);
                    if key.is_empty() {
                        return Err(PolicyError::InvalidTag {
                            tag: tag.clone(),
                            reason: "contains no letters or digits".to_owned(),
                        });
                    }
                    if seen.insert(key) {
                        tags.push(canonical);
                    }
                }
            }
        }
        let policy = Self {
            meeting_id: meeting_id.to_owned(),
            display_title: display_title.to_owned(),
            accepted_tags: tags,
            tag_match_mode: TagMatchMode::FirstDetected,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validate identity fields and accepted tags.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.meeting_id.trim().is_empty() || self.meeting_id.chars().any(char::is_control) {
            return Err(PolicyError::InvalidMeetingId(self.meeting_id.clone()));
        }
        if self.display_title.trim().is_empty() || self.display_title.chars().any(char::is_control)
        {
            return Err(PolicyError::InvalidDisplayTitle(self.display_title.clone()));
        }
        if self.accepted_tags.is_empty() {
            return Err(PolicyError::NoAcceptedTags);
        }
        for tag in &self.accepted_tags {
            if tag.trim().is_empty() || tag.chars().any(char::is_control) {
                return Err(PolicyError::InvalidTag {
                    tag: tag.clone(),
                    reason: "must be non-empty without control characters".to_owned(),
                });
            }
            if normalize_meeting_tag(tag).is_empty() {
                return Err(PolicyError::InvalidTag {
                    tag: tag.clone(),
                    reason: "contains no letters or digits".to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Normalized comparison keys for accepted tags (legacy `meeting_key`).
    pub fn accepted_tag_keys(&self) -> BTreeSet<String> {
        self.accepted_tags
            .iter()
            .map(|tag| normalize_meeting_tag(tag))
            .filter(|key| !key.is_empty())
            .collect()
    }

    /// Whether detected tags match this session under the configured mode.
    ///
    /// In [`TagMatchMode::FirstDetected`] only the first detected tag is
    /// considered; all detected tags may still be indexed by central mail.
    pub fn accepts_detected(&self, detected_tags: &[String]) -> bool {
        let keys = self.accepted_tag_keys();
        if keys.is_empty() {
            return false;
        }
        match self.tag_match_mode {
            TagMatchMode::FirstDetected => detected_tags
                .first()
                .map(|tag| keys.contains(&normalize_meeting_tag(tag)))
                .unwrap_or(false),
            TagMatchMode::AnyDetected => detected_tags
                .iter()
                .any(|tag| keys.contains(&normalize_meeting_tag(tag))),
        }
    }

    /// Return the matching detected tag according to the configured mode.
    pub fn matching_detected<'a>(
        &self,
        detected_tags: impl IntoIterator<Item = &'a str>,
    ) -> Option<&'a str> {
        let keys = self.accepted_tag_keys();
        if keys.is_empty() {
            return None;
        }
        match self.tag_match_mode {
            TagMatchMode::FirstDetected => detected_tags
                .into_iter()
                .next()
                .filter(|tag| keys.contains(&normalize_meeting_tag(tag))),
            TagMatchMode::AnyDetected => detected_tags
                .into_iter()
                .find(|tag| keys.contains(&normalize_meeting_tag(tag))),
        }
    }

    /// Parse subject/body text into detected tags and apply the match mode.
    pub fn matches_text(&self, text: &str) -> bool {
        let tags: Vec<String> = find_meeting_tags(text)
            .into_iter()
            .map(|found| found.canonical)
            .collect();
        self.accepts_detected(&tags)
    }
}

/// Normalize a meeting tag for comparison like legacy
/// `mirko.ingest.mail_ingest.meeting_key`: strip every non-ASCII-alphanumeric
/// character and uppercase (`" sa3 # 130 "` -> `"SA3130"`).
pub fn normalize_meeting_tag(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase())
        .collect()
}

/// Canonicalize a display meeting tag such as `SA3#130`.
///
/// Accepts optional whitespace around `#`, a 2-4 letter group with optional
/// trailing digit, and a non-empty digit number. Returns `None` for malformed
/// tags.
pub fn canonical_meeting_tag(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let letters = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if !(2..=4).contains(&letters) {
        return None;
    }
    let mut pos = letters;
    let group_end = if pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
        pos
    } else {
        pos
    };
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'#' {
        return None;
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let digits_start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == digits_start || pos != trimmed.len() {
        return None;
    }
    let group = trimmed[..group_end].to_ascii_uppercase();
    let digits = &trimmed[digits_start..pos];
    Some(format!("{group}#{digits}"))
}

/// Find every meeting tag in text (legacy subject regex
/// `[A-Z]{2,4}\d?#\d+`, case-insensitive, word-bounded). Offsets are UTF-8
/// byte offsets into `text`.
pub fn find_meeting_tags(text: &str) -> Vec<MeetingTagMatch> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_alphabetic() {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        let prev_ok = text[..index]
            .chars()
            .next_back()
            .map(|ch| !is_word_char(ch))
            .unwrap_or(true);
        if !prev_ok {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        let mut pos = index;
        while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        let letters = pos - index;
        if !(2..=4).contains(&letters) {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        let mut group_end = pos;
        if pos < bytes.len() && bytes[pos].is_ascii_digit() {
            let digit_pos = pos + 1;
            if digit_pos < bytes.len() && bytes[digit_pos] == b'#' {
                pos = digit_pos;
                group_end = pos;
            } else {
                let ch = text[index..].chars().next().expect("char boundary");
                index += ch.len_utf8();
                continue;
            }
        }
        if pos >= bytes.len() || bytes[pos] != b'#' {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        pos += 1;
        let digits_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == digits_start {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        let next_ok = text[pos..]
            .chars()
            .next()
            .map(|ch| !is_word_char(ch))
            .unwrap_or(true);
        if !next_ok {
            let ch = text[index..].chars().next().expect("char boundary");
            index += ch.len_utf8();
            continue;
        }
        let group = text[index..group_end].to_ascii_uppercase();
        let digits = &text[digits_start..pos];
        let canonical = format!("{group}#{digits}");
        found.push(MeetingTagMatch {
            raw: text[index..pos].to_owned(),
            canonical,
            start: index,
            end: pos,
        });
        index = pos;
    }
    found
}

// ---------------------------------------------------------------------------
// Agenda dialect
// ---------------------------------------------------------------------------

/// Simple alias vocabulary (canonical values plus normalized-input aliases).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vocabulary {
    /// Known canonical values.
    pub canonical: Vec<String>,
    /// Casefolded input alias -> canonical value.
    pub aliases: BTreeMap<String, String>,
}

/// Lineage/status columns used by agenda and Excel parsers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageColumns {
    /// Column naming the replacement TDoc.
    pub replaced_by: String,
    /// Column naming the replaced/baseline TDoc.
    pub replaces: String,
    /// Withdrawn flag column.
    pub withdrawn: String,
    /// Decision/outcome column.
    pub decision: String,
}

/// Excel allocation-workbook rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcelDialect {
    /// First worksheet whose casefolded title contains this marker is
    /// preferred; otherwise the active worksheet is used (`"tdoc"` legacy).
    pub sheet_title_marker: String,
    /// Maximum number of leading rows scanned for the header row.
    pub header_search_rows: usize,
    /// Stop reading after this many consecutive blank rows once data was seen.
    pub consecutive_blank_rows: usize,
    /// Hard cap on rows read from a workbook.
    pub max_rows: usize,
}

/// Agenda/workbook dialect: columns, aliases, vocabularies, lineage and LS
/// similarity rules. The SA3 default preserves exact Mirko legacy constants;
/// SA2/SA1 templates use the generic uncertified dialect until fixtures exist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaDialect {
    /// Legacy HTML fixed column order fallback.
    pub fixed_columns: Vec<String>,
    /// Canonical column key -> accepted header aliases (Excel header aliases
    /// and tolerant header lookup).
    pub column_aliases: BTreeMap<String, Vec<String>>,
    /// Decision vocabulary and aliases.
    pub decisions: Vocabulary,
    /// Document-type vocabulary and aliases.
    pub types: Vocabulary,
    /// "For action" vocabulary and aliases.
    pub for_actions: Vocabulary,
    /// Lineage/status column names.
    pub lineage: LineageColumns,
    /// Minimum LS title similarity score (legacy `0.45`).
    pub ls_similarity_threshold: f64,
    /// Required score margin over the runner-up (legacy `0.1`).
    pub ls_similarity_margin: f64,
    /// Excel workbook/sheet rules.
    pub excel: ExcelDialect,
    /// Whether this dialect is certified against real fixtures (SA3 only).
    pub certified: bool,
}

impl AgendaDialect {
    /// Exact legacy Mirko SA3 defaults.
    pub fn sa3_default() -> Self {
        let fixed_columns = FIXED_COLUMNS.iter().map(|key| (*key).to_owned()).collect();
        let column_aliases = BTreeMap::from([
            (
                "agenda",
                vec![
                    "agenda",
                    "agenda_item",
                    "agenda_no",
                    "agenda_number",
                    "agenda_point",
                    "ai",
                ],
            ),
            (
                "topic",
                vec![
                    "topic",
                    "subject",
                    "agenda_topic",
                    "topic_title",
                    "agenda_item_description",
                    "agenda_description",
                    "section",
                ],
            ),
            (
                "tdoc",
                vec![
                    "tdoc",
                    "tdoc_number",
                    "tdoc_no",
                    "tdoc_num",
                    "document",
                    "document_number",
                    "document_no",
                    "doc",
                    "doc_number",
                    "temp_doc",
                    "temporary_document",
                    "temporary_doc_number",
                ],
            ),
            (
                "title",
                vec!["title", "document_title", "doc_title", "name"],
            ),
            (
                "source",
                vec![
                    "source",
                    "from",
                    "originator",
                    "company",
                    "source_company",
                    "submitted_by",
                ],
            ),
            ("type", vec!["type", "document_type", "doc_type"]),
            (
                "for_action",
                vec![
                    "for",
                    "for_action",
                    "action",
                    "for_decision",
                    "for_information",
                    "requested_action",
                    "for_action_information",
                ],
            ),
            (
                "avail",
                vec!["avail", "available", "availability", "avail_"],
            ),
            ("treated", vec!["treated", "handled", "treated_status"]),
            (
                "decision",
                vec![
                    "decision",
                    "outcome",
                    "result",
                    "conclusion",
                    "tdoc_status",
                    "status",
                ],
            ),
            ("wdrn", vec!["wdrn", "withdrawn", "wdrawn"]),
            (
                "replaced_by",
                vec![
                    "replaced_by",
                    "replacedby",
                    "superseded_by",
                    "superseded",
                    "revised_to",
                    "revision_to",
                    "succeeded_by",
                ],
            ),
            (
                "replaces",
                vec![
                    "replaces",
                    "replaces_",
                    "baseline",
                    "replaces_baseline",
                    "is_revision_of",
                    "revision_of",
                    "revised_from",
                ],
            ),
        ])
        .into_iter()
        .map(|(key, aliases)| {
            let mut aliases: Vec<String> = aliases.into_iter().map(str::to_owned).collect();
            aliases.sort();
            (key.to_owned(), aliases)
        })
        .collect();

        Self {
            fixed_columns,
            column_aliases,
            decisions: Vocabulary {
                canonical: vec![
                    "not treated".to_owned(),
                    "email approval".to_owned(),
                    "replied to".to_owned(),
                    "not pursued".to_owned(),
                ],
                aliases: BTreeMap::from([
                    ("not treated".to_owned(), "not treated".to_owned()),
                    ("not-treated".to_owned(), "not treated".to_owned()),
                    ("email approval".to_owned(), "email approval".to_owned()),
                    ("email-approval".to_owned(), "email approval".to_owned()),
                    ("replied to".to_owned(), "replied to".to_owned()),
                    ("replied-to".to_owned(), "replied to".to_owned()),
                    ("not pursued".to_owned(), "not pursued".to_owned()),
                    ("not-pursued".to_owned(), "not pursued".to_owned()),
                ]),
            },
            types: Vocabulary {
                canonical: vec![
                    "CR".to_owned(),
                    "pCR".to_owned(),
                    "draftCR".to_owned(),
                    "LS in".to_owned(),
                    "LS out".to_owned(),
                    "report".to_owned(),
                    "agenda".to_owned(),
                    "other".to_owned(),
                    "discussion".to_owned(),
                    "draft TS".to_owned(),
                    "draft TR".to_owned(),
                    "SID new".to_owned(),
                    "SID revised".to_owned(),
                    "WID new".to_owned(),
                    "WID revised".to_owned(),
                ],
                aliases: BTreeMap::from([
                    ("cr".to_owned(), "CR".to_owned()),
                    ("pcr".to_owned(), "pCR".to_owned()),
                    ("draftcr".to_owned(), "draftCR".to_owned()),
                    ("draft cr".to_owned(), "draftCR".to_owned()),
                    ("ls in".to_owned(), "LS in".to_owned()),
                    ("ls out".to_owned(), "LS out".to_owned()),
                    ("report".to_owned(), "report".to_owned()),
                    ("agenda".to_owned(), "agenda".to_owned()),
                    ("other".to_owned(), "other".to_owned()),
                    ("discussion".to_owned(), "discussion".to_owned()),
                    ("draft ts".to_owned(), "draft TS".to_owned()),
                    ("draft tr".to_owned(), "draft TR".to_owned()),
                    ("sid new".to_owned(), "SID new".to_owned()),
                    ("sid revised".to_owned(), "SID revised".to_owned()),
                    ("wid new".to_owned(), "WID new".to_owned()),
                    ("wid revised".to_owned(), "WID revised".to_owned()),
                ]),
            },
            for_actions: Vocabulary {
                canonical: vec![
                    "Approval".to_owned(),
                    "Agreement".to_owned(),
                    "Discussion".to_owned(),
                    "Endorsement".to_owned(),
                    "Decision".to_owned(),
                    "Information".to_owned(),
                ],
                aliases: BTreeMap::from([
                    ("approval".to_owned(), "Approval".to_owned()),
                    ("agreement".to_owned(), "Agreement".to_owned()),
                    ("discussion".to_owned(), "Discussion".to_owned()),
                    ("endorsement".to_owned(), "Endorsement".to_owned()),
                    ("decision".to_owned(), "Decision".to_owned()),
                    ("information".to_owned(), "Information".to_owned()),
                ]),
            },
            lineage: LineageColumns {
                replaced_by: "replaced_by".to_owned(),
                replaces: "replaces".to_owned(),
                withdrawn: "wdrn".to_owned(),
                decision: "decision".to_owned(),
            },
            ls_similarity_threshold: 0.45,
            ls_similarity_margin: 0.1,
            excel: ExcelDialect {
                sheet_title_marker: "tdoc".to_owned(),
                header_search_rows: 40,
                consecutive_blank_rows: 100,
                max_rows: 50_000,
            },
            certified: true,
        }
    }

    /// Generic, uncertified dialect for SA2/SA1/unknown families. Accepts only
    /// canonical column keys and uses the conservative legacy LS thresholds
    /// until real fixtures certify a dialect.
    pub fn generic() -> Self {
        let dialect = Self::sa3_default();
        let column_aliases = dialect
            .fixed_columns
            .iter()
            .map(|key| (key.clone(), vec![key.clone()]))
            .collect();
        Self {
            fixed_columns: dialect.fixed_columns,
            column_aliases,
            decisions: Vocabulary {
                canonical: Vec::new(),
                aliases: BTreeMap::new(),
            },
            types: Vocabulary {
                canonical: Vec::new(),
                aliases: BTreeMap::new(),
            },
            for_actions: Vocabulary {
                canonical: Vec::new(),
                aliases: BTreeMap::new(),
            },
            lineage: dialect.lineage,
            ls_similarity_threshold: dialect.ls_similarity_threshold,
            ls_similarity_margin: dialect.ls_similarity_margin,
            excel: dialect.excel,
            certified: false,
        }
    }

    /// Validate thresholds, row caps and vocabulary/column shape.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.fixed_columns.is_empty()
            || self.fixed_columns.iter().any(|key| key.trim().is_empty())
        {
            return Err(PolicyError::InvalidAgendaDialect(
                "fixed_columns must be non-empty canonical keys".to_owned(),
            ));
        }
        if !self.ls_similarity_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.ls_similarity_threshold)
        {
            return Err(PolicyError::InvalidAgendaDialect(
                "ls_similarity_threshold must be within 0..=1".to_owned(),
            ));
        }
        if !self.ls_similarity_margin.is_finite()
            || !(0.0..=1.0).contains(&self.ls_similarity_margin)
        {
            return Err(PolicyError::InvalidAgendaDialect(
                "ls_similarity_margin must be within 0..=1".to_owned(),
            ));
        }
        if self.excel.sheet_title_marker.is_empty()
            || self.excel.sheet_title_marker.chars().any(char::is_control)
        {
            return Err(PolicyError::InvalidAgendaDialect(
                "excel.sheet_title_marker must be non-empty and control-free".to_owned(),
            ));
        }
        if self.excel.header_search_rows == 0
            || self.excel.consecutive_blank_rows == 0
            || self.excel.max_rows == 0
        {
            return Err(PolicyError::InvalidAgendaDialect(
                "excel row limits must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }

    /// Normalize a decision cell with legacy aliases; unknown values are
    /// returned lowercase and empty/`-` becomes `None`.
    pub fn normalize_decision(&self, value: &str) -> Option<String> {
        let text = normalize_dialect_text(value);
        if text.is_empty() || text == "-" {
            return None;
        }
        let folded = text.to_lowercase();
        Some(
            self.decisions
                .aliases
                .get(&folded)
                .cloned()
                .unwrap_or(folded),
        )
    }

    /// Normalize a document type with legacy aliases; unknown values preserve
    /// their normalized spelling.
    pub fn normalize_type(&self, value: &str) -> Option<String> {
        let text = normalize_dialect_text(value);
        if text.is_empty() {
            return None;
        }
        let folded = text.to_lowercase();
        Some(self.types.aliases.get(&folded).cloned().unwrap_or(text))
    }

    /// Normalize a "for action" cell with legacy aliases; unknown values
    /// preserve their normalized spelling and empty/`-` becomes `None`.
    pub fn normalize_for(&self, value: &str) -> Option<String> {
        let text = normalize_dialect_text(value);
        if text.is_empty() || text == "-" {
            return None;
        }
        let folded = text.to_lowercase();
        Some(
            self.for_actions
                .aliases
                .get(&folded)
                .cloned()
                .unwrap_or(text),
        )
    }

    /// Legacy tolerant header key: normalize cell text, lowercase, collapse
    /// non-alphanumeric runs to `_`, trim leading/trailing `_`.
    pub fn header_key(value: &str) -> String {
        normalize_header_key(value)
    }

    /// Resolve a header cell to a canonical column key using the alias table;
    /// the legacy HTML `For` -> `for_action` rule is preserved when that column
    /// exists.
    pub fn resolve_column_key(&self, header: &str) -> Option<String> {
        let key = normalize_header_key(header);
        if key.is_empty() {
            return None;
        }
        if self.column_aliases.contains_key(&key) {
            return Some(key);
        }
        for (canonical, aliases) in &self.column_aliases {
            if aliases.iter().any(|alias| alias == &key) {
                return Some(canonical.clone());
            }
        }
        if key == "for"
            && self
                .fixed_columns
                .iter()
                .any(|column| column == "for_action")
        {
            return Some("for_action".to_owned());
        }
        None
    }
}

const FIXED_COLUMNS: &[&str] = &[
    "agenda",
    "topic",
    "tdoc",
    "title",
    "source",
    "type",
    "for_action",
    "avail",
    "treated",
    "decision",
    "wdrn",
    "replaced_by",
    "replaces",
];

fn normalize_dialect_text(value: &str) -> String {
    let mut replaced = String::with_capacity(value.len());
    for ch in value.chars() {
        let mapped = if is_dash_char(ch) { '-' } else { ch };
        replaced.push(mapped);
    }
    let replaced = replaced.replace('\u{a0}', " ");
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_header_key(value: &str) -> String {
    let text = normalize_dialect_text(value).to_lowercase();
    let mut result = String::new();
    let mut pending_separator = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if pending_separator && !result.is_empty() {
                result.push('_');
            }
            pending_separator = false;
            result.push(ch);
        } else if !result.is_empty() {
            pending_separator = true;
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Remote layout
// ---------------------------------------------------------------------------

/// Remote/folder layout. Relative paths stay inside the meeting folder and can
/// be overridden per session by S6-02 configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLayout {
    /// Remote source base path (FTP root-relative, starting with `/`).
    pub base_path: String,
    /// Legacy drafts path (`Inbox/Drafts`).
    pub drafts: String,
    /// Legacy inbox path (`Inbox`).
    pub inbox: String,
    /// Legacy agenda filename glob (`AgendaWithTdocAllocation_*.htm`).
    pub agenda_glob: String,
    /// Legacy workbook filename (`S3-26_meeting_allocation.xlsx` for SA3
    /// defaults; prefix-derived for other templates/synthesized policies).
    pub excel: String,
}

impl RemoteLayout {
    /// Legacy relative path defaults for a family/prefix, with base path
    /// `/Meetings_3GPP_SYNC/<group>` (`S3` -> `SA3`, `S2` -> `SA2`, `S1` ->
    /// `SA1`, other families unchanged).
    pub fn defaults_for_family(family: &str, series_prefix: &str) -> Self {
        let group = default_group_folder(family);
        Self {
            base_path: format!("/Meetings_3GPP_SYNC/{group}"),
            drafts: "Inbox/Drafts".to_owned(),
            inbox: "Inbox".to_owned(),
            agenda_glob: "AgendaWithTdocAllocation_*.htm".to_owned(),
            excel: format!("{series_prefix}_meeting_allocation.xlsx"),
        }
    }

    /// Validate base and relative paths with the legacy containment rules.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.base_path.trim().is_empty()
            || !self.base_path.starts_with('/')
            || self.base_path.chars().any(char::is_control)
            || self.base_path.split('/').any(|part| part == "..")
        {
            return Err(PolicyError::InvalidRemoteBasePath(self.base_path.clone()));
        }
        for (field, value) in [
            ("drafts", &self.drafts),
            ("inbox", &self.inbox),
            ("agenda_glob", &self.agenda_glob),
            ("excel", &self.excel),
        ] {
            validate_relative_path(field, value)?;
        }
        Ok(())
    }
}

fn default_group_folder(family: &str) -> String {
    if let Some(rest) = family.strip_prefix('S') {
        if !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()) {
            return format!("SA{rest}");
        }
    }
    family.to_owned()
}

fn validate_relative_path(field: &'static str, value: &str) -> Result<(), PolicyError> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(PolicyError::InvalidRemotePath {
            field,
            value: value.to_owned(),
            reason: "must be non-empty and control-free".to_owned(),
        });
    }
    let normalized = value.replace('\\', "/");
    if normalized.starts_with('/') || value.starts_with('~') {
        return Err(PolicyError::InvalidRemotePath {
            field,
            value: value.to_owned(),
            reason: "must be relative to the meeting folder".to_owned(),
        });
    }
    if normalized.split('/').any(|part| part == "..") {
        return Err(PolicyError::InvalidRemotePath {
            field,
            value: value.to_owned(),
            reason: "must not contain '..'".to_owned(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Templates, overrides and session policy
// ---------------------------------------------------------------------------

/// Session policy template id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyTemplate {
    #[serde(alias = "SA3", alias = "S3")]
    Sa3,
    #[serde(alias = "SA2", alias = "S2")]
    Sa2,
    #[serde(alias = "SA1", alias = "S1")]
    Sa1,
}

impl PolicyTemplate {
    /// SA3 policy template (certified first).
    pub const fn sa3() -> Self {
        Self::Sa3
    }

    /// SA2 lexical template (agenda dialect uncertified).
    pub const fn sa2() -> Self {
        Self::Sa2
    }

    /// SA1 named template (uncertified; six-digit total width assumption).
    pub const fn sa1() -> Self {
        Self::Sa1
    }

    /// Stable serialized spelling (`sa3`/`sa2`/`sa1`).
    pub const fn id(self) -> &'static str {
        match self {
            Self::Sa3 => "sa3",
            Self::Sa2 => "sa2",
            Self::Sa1 => "sa1",
        }
    }

    /// TDoc family for the template.
    pub const fn family(self) -> &'static str {
        match self {
            Self::Sa3 => "S3",
            Self::Sa2 => "S2",
            Self::Sa1 => "S1",
        }
    }

    /// Year digit width (2 for all templates).
    pub const fn year_digits(self) -> u8 {
        2
    }

    /// Serial digit width. SA1 assumes 4 (six-digit total) until certified.
    pub const fn serial_digits(self) -> u8 {
        match self {
            Self::Sa3 | Self::Sa1 => 4,
            Self::Sa2 => 5,
        }
    }

    /// Whether the agenda/workbook dialect is fixture-certified.
    pub const fn certified(self) -> bool {
        matches!(self, Self::Sa3)
    }

    /// Default TDoc lexical policy for the template (`S3-26`/`S2-26`/`S1-26`
    /// expansion prefixes).
    pub fn tdoc_policy(self) -> TdocLexicalPolicy {
        let family = self.family();
        TdocLexicalPolicy {
            family: family.to_owned(),
            series_prefix: format!("{family}-26"),
            year_digits: self.year_digits(),
            serial_digits: self.serial_digits(),
            case_insensitive: true,
            separators: ContextSeparators::legacy_default(),
        }
    }

    /// Agenda dialect for the template: SA3 legacy defaults, generic otherwise.
    pub fn agenda_dialect(self) -> AgendaDialect {
        match self {
            Self::Sa3 => AgendaDialect::sa3_default(),
            Self::Sa2 | Self::Sa1 => AgendaDialect::generic(),
        }
    }

    /// Remote layout defaults for the template.
    pub fn remote_layout(self) -> RemoteLayout {
        let family = self.family();
        RemoteLayout::defaults_for_family(family, &format!("{family}-26"))
    }

    /// Complete template policy with a placeholder identity (`<TAG>#0`).
    pub fn session_policy(self) -> SessionPolicy {
        let identity_tag = match self {
            Self::Sa3 => "SA3#0",
            Self::Sa2 => "SA2#0",
            Self::Sa1 => "SA1#0",
        };
        SessionPolicy {
            identity: IdentityPolicy {
                meeting_id: identity_tag.to_owned(),
                display_title: format!("{} template", identity_tag),
                accepted_tags: vec![identity_tag.to_owned()],
                tag_match_mode: TagMatchMode::FirstDetected,
            },
            tdoc: self.tdoc_policy(),
            agenda: self.agenda_dialect(),
            remote: self.remote_layout(),
        }
    }
}

impl fmt::Display for PolicyTemplate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.id())
    }
}

/// Explicit optional override for legacy v1 policy synthesis. Any omitted part
/// falls back to the template inferred from `tdoc_series_prefix` (or the
/// unknown-family fallback).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PolicyOverride {
    /// Explicit template selection (`"sa3"`, `"sa2"`, `"sa1"`). Must match the
    /// family of `tdoc_series_prefix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<PolicyTemplate>,
    /// Explicit TDoc lexical policy override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tdoc: Option<TdocLexicalPolicy>,
    /// Explicit agenda/workbook dialect override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agenda: Option<AgendaDialect>,
    /// Explicit remote layout override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteLayout>,
}

impl PolicyOverride {
    /// Create an override selecting a template.
    pub fn with_template(template: PolicyTemplate) -> Self {
        Self {
            template: Some(template),
            ..Self::default()
        }
    }
}

/// Four-part session policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPolicy {
    pub identity: IdentityPolicy,
    pub tdoc: TdocLexicalPolicy,
    pub agenda: AgendaDialect,
    pub remote: RemoteLayout,
}

impl SessionPolicy {
    /// Construct and validate a policy from its four parts.
    pub fn new(
        identity: IdentityPolicy,
        tdoc: TdocLexicalPolicy,
        agenda: AgendaDialect,
        remote: RemoteLayout,
    ) -> Result<Self, PolicyError> {
        let policy = Self {
            identity,
            tdoc,
            agenda,
            remote,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// SA3 template policy (certified first).
    pub fn sa3() -> Self {
        PolicyTemplate::Sa3.session_policy()
    }

    /// SA2 lexical template (agenda dialect generic/uncertified).
    pub fn sa2() -> Self {
        PolicyTemplate::Sa2.session_policy()
    }

    /// SA1 named template (uncertified; six-digit total width assumption).
    pub fn sa1() -> Self {
        PolicyTemplate::Sa1.session_policy()
    }

    /// Build a template policy.
    pub fn from_template(template: PolicyTemplate) -> Self {
        template.session_policy()
    }

    /// Replace the placeholder/template identity with a session identity.
    pub fn with_identity(mut self, identity: IdentityPolicy) -> Self {
        self.identity = identity;
        self
    }

    /// Validate all four policy parts.
    pub fn validate(&self) -> Result<(), PolicyError> {
        self.identity.validate()?;
        self.tdoc.validate()?;
        self.agenda.validate()?;
        self.remote.validate()?;
        Ok(())
    }

    /// Synthesize a typed policy from legacy Mirko v1 configuration fields.
    ///
    /// `accepted_tags` is the optional v1 `meeting_tags` equivalent: missing or
    /// empty becomes `[meeting_id]`. `tdoc_series_prefix` must look like
    /// `<family>-<2..4 digits>` (for example `S3-26`). The template is selected
    /// by family (`S3` -> SA3, `S2` -> SA2, `S1` -> SA1); unknown families use
    /// the documented six-digit total fallback (2 year + 4 serial) and generic
    /// uncertified agenda dialect. The optional [`PolicyOverride`] can select a
    /// template or override individual parts without rewriting the v1 file.
    pub fn from_legacy_config(
        meeting_id: &str,
        display_title: &str,
        accepted_tags: Option<&[String]>,
        tdoc_series_prefix: &str,
        policy_override: Option<&PolicyOverride>,
    ) -> Result<Self, PolicyError> {
        let identity = IdentityPolicy::new(meeting_id, display_title, accepted_tags)?;
        let (prefix_family_raw, prefix_digits) = decode_series_prefix(tdoc_series_prefix)?;
        let family = prefix_family_raw.to_ascii_uppercase();
        let series_prefix = format!("{family}-{prefix_digits}");

        let inferred_template = match family.as_str() {
            "S3" => Some(PolicyTemplate::Sa3),
            "S2" => Some(PolicyTemplate::Sa2),
            "S1" => Some(PolicyTemplate::Sa1),
            _ => None,
        };
        let selected_template = policy_override.and_then(|value| value.template);
        if let Some(template) = selected_template {
            if template.family() != family {
                return Err(PolicyError::TemplateFamilyMismatch {
                    template,
                    prefix_family: family,
                });
            }
        }
        let template = selected_template.or(inferred_template);

        let tdoc = if let Some(tdoc) = policy_override.and_then(|value| value.tdoc.clone()) {
            if tdoc.family != family {
                return Err(PolicyError::PrefixFamilyMismatch {
                    prefix: series_prefix,
                    family: tdoc.family,
                });
            }
            tdoc
        } else {
            let (year_digits, serial_digits) = match template {
                Some(template) => (template.year_digits(), template.serial_digits()),
                None => (2, 4),
            };
            TdocLexicalPolicy {
                family: family.clone(),
                series_prefix: series_prefix.clone(),
                year_digits,
                serial_digits,
                case_insensitive: true,
                separators: ContextSeparators::legacy_default(),
            }
        };

        let agenda = policy_override
            .and_then(|value| value.agenda.clone())
            .unwrap_or_else(|| match template {
                Some(PolicyTemplate::Sa3) => AgendaDialect::sa3_default(),
                Some(PolicyTemplate::Sa2) | Some(PolicyTemplate::Sa1) | None => {
                    AgendaDialect::generic()
                }
            });
        let remote = policy_override
            .and_then(|value| value.remote.clone())
            .unwrap_or_else(|| RemoteLayout::defaults_for_family(&family, &series_prefix));

        let policy = Self {
            identity,
            tdoc,
            agenda,
            remote,
        };
        policy.validate()?;
        Ok(policy)
    }
}
