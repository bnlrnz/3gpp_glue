//! Policy-driven Mirko filename hint parser (S6-15).
//!
//! This is the Rust port of legacy `mirko/ingest/filename.py`, generalized to
//! the typed [`TdocLexicalPolicy`] / [`SessionPolicy`] family, widths,
//! separators, canonical formatting and bare-number expansion. The parser never
//! raises or panics on malformed input; every filename yields a
//! [`FilenameInfo`] with deterministic confidence, tier and issues.
//!
//! Tiers mirror the legacy layered heuristic:
//!
//! * tier 0 — [`normalize_filename`]: NBSP/Unicode dash normalization and
//!   whitespace collapse, preserving the raw input, basename and extension.
//! * tier 1 — draft-prefixed or canonical primary TDoc match.
//! * tier 2 — attached/trailing working revision and document version parsing.
//! * tier 3 — hint-only filename (source hints without a primary TDoc).
//! * tier 4 — unfiled fallback (still reports malformed-token issues).

use serde::{Deserialize, Serialize};

use crate::policy::{SeparatorSet, SessionPolicy, TdocLexicalPolicy, TextContext};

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

const SHORTCUT_EXTENSIONS: &[&str] = &[".lnk", ".desktop", ".exe", ".sh", ".bat", ".cmd", ".ps1"];

/// Parsed filename hint information.
///
/// Field names mirror the legacy `FilenameInfo` dataclass and the synthetic
/// fixture corpus (`fixtures/mirko/filenames/corpus.json`). The corpus keeps
/// the raw input under `"input"` and expects the other fields under `raw`,
/// `name`, `normalized`, etc.; [`FilenameInfo::raw`] always holds that original
/// input string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilenameInfo {
    pub raw: String,
    pub name: String,
    pub normalized: String,
    pub primary_tdoc: Option<String>,
    pub working_rev: Option<u32>,
    pub document_version: Option<u32>,
    pub source_hints: Vec<String>,
    pub hint_kind: Option<String>,
    pub confidence: f64,
    pub tier: u8,
    pub extension: String,
    pub is_shortcut: bool,
    pub issues: Vec<String>,
}

impl FilenameInfo {
    /// Legacy `unfiled` property: true when no primary TDoc was found.
    pub fn unfiled(&self) -> bool {
        self.primary_tdoc.is_none()
    }
}

/// Tier 0 normalization: NBSP/Unicode dashes become ASCII, whitespace
/// collapses to single spaces and surrounding whitespace is trimmed.
pub fn normalize_filename(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut pending_space = false;
    for ch in name.chars() {
        let mapped = if ch == '\u{a0}' {
            ' '
        } else if is_dash_char(ch) {
            '-'
        } else {
            ch
        };
        if mapped.is_whitespace() {
            if !normalized.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.push(mapped);
        }
    }
    normalized
}

/// Parse a filename against a session policy (uses `policy.tdoc`).
///
/// The filename context separator policy (`filename_hint`) governs accepted
/// family/digit separators. The parser never fails: malformed input returns an
/// unfiled [`FilenameInfo`] with deterministic `confidence`, `tier` and
/// `issues`.
pub fn parse_filename(raw: &str, policy: &SessionPolicy) -> FilenameInfo {
    parse_filename_with_tdoc_policy(raw, &policy.tdoc)
}

/// Parse a filename against a bare typed TDoc lexical policy.
pub fn parse_filename_with_tdoc_policy(raw: &str, policy: &TdocLexicalPolicy) -> FilenameInfo {
    let seps = policy.separators.for_context(TextContext::FilenameHint);
    let name = basename(raw);
    let normalized = normalize_filename(&name);
    let extension = suffix(&name).to_lowercase();
    let mut issues: Vec<String> = Vec::new();

    let primary_match = find_primary(&normalized, policy, seps);
    let (primary, working_rev, document_version, tier, after_draft_prefix) = if let Some(found) =
        primary_match
    {
        let primary = policy.format_canonical(&normalized[found.digits_start..found.digits_end]);
        let (working_rev, document_version, revision_issues) =
            parse_revision(&normalized, found.digits_end);
        issues.extend(revision_issues);
        (
            Some(primary),
            working_rev,
            document_version,
            1u8,
            found.after_draft_prefix,
        )
    } else {
        let malformed = find_malformed(&normalized, policy, seps);
        if let Some(token) = malformed {
            issues.push(format!("malformed_tdoc:{token}"));
        }
        (None, None, None, 4u8, false)
    };

    let (hints, hint_kind) = source_hints(&normalized, primary.as_deref(), policy, seps);
    let tier = if primary.is_none() && !hints.is_empty() {
        3
    } else {
        tier
    };

    let mut confidence_hundredths = match (primary.is_some(), !hints.is_empty()) {
        (true, true) => 80u32,
        (true, false) => 70,
        (false, true) => 40,
        (false, false) => 0,
    };
    if after_draft_prefix {
        confidence_hundredths = (confidence_hundredths + 5).min(100);
    }
    let confidence = f64::from(confidence_hundredths) / 100.0;

    let is_shortcut = SHORTCUT_EXTENSIONS.contains(&extension.as_str());
    FilenameInfo {
        raw: raw.to_owned(),
        name,
        normalized,
        primary_tdoc: primary,
        working_rev,
        document_version,
        source_hints: hints,
        hint_kind,
        confidence,
        tier,
        extension,
        is_shortcut,
        issues,
    }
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

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_ascii_digit_char(ch: char) -> bool {
    ch.is_ascii_digit()
}

/// Python `PurePosixPath(raw.replace("\\", "/")).name` equivalent.
fn basename(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut last = "";
    for component in replaced.split('/') {
        if !component.is_empty() && component != "." {
            last = component;
        }
    }
    last.to_owned()
}

/// Python `PurePosixPath(name).suffix` equivalent for a basename.
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(index) if index > 0 && index + 1 < name.len() => &name[index..],
        _ => "",
    }
}

fn family_matches_at(text: &str, position: usize, policy: &TdocLexicalPolicy) -> bool {
    let family = policy.family.as_bytes();
    let Some(end) = position.checked_add(family.len()) else {
        return false;
    };
    if end > text.len() || !text.is_char_boundary(position) || !text.is_char_boundary(end) {
        return false;
    }
    let candidate = &text.as_bytes()[position..end];
    if policy.case_insensitive {
        candidate.eq_ignore_ascii_case(family)
    } else {
        candidate == family
    }
}

/// Consume the optional single separator after the family according to the
/// filename-hint separator policy. Returns the start of the digit run.
fn digits_start_after_family(
    text: &str,
    after_family: usize,
    seps: &SeparatorSet,
) -> Option<usize> {
    let next = text.get(after_family..)?.chars().next();
    match next {
        Some('-') => seps.dash.then_some(after_family + 1),
        Some('_') => seps.underscore.then_some(after_family + 1),
        Some(ch) if is_space_char(ch) => seps.space.then_some(after_family + ch.len_utf8()),
        _ => seps.none.then_some(after_family),
    }
}

/// Match a family token anchored at `position`.
///
/// When `exact_tail` is true the digit run must be exactly the policy total
/// width (legacy `(?!\d)` boundary). When false, at least the total width of
/// digits is required (used for the legacy hint lookahead
/// `(?=FAMILY<sep>\d{total})`). Returns `(digits_start, digits_end)`.
fn match_family_digits_at(
    text: &str,
    position: usize,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
    check_leading_boundary: bool,
    exact_tail: bool,
) -> Option<(usize, usize)> {
    if position > text.len() || !text.is_char_boundary(position) {
        return None;
    }
    if check_leading_boundary {
        if let Some(previous) = text[..position].chars().next_back() {
            if previous.is_ascii_alphanumeric() {
                return None;
            }
        }
    }
    if !family_matches_at(text, position, policy) {
        return None;
    }
    let after_family = position + policy.family.len();
    let digits_start = digits_start_after_family(text, after_family, seps)?;
    let mut digits_end = digits_start;
    while digits_end < text.len() && text.as_bytes()[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    let run = digits_end - digits_start;
    let total = policy.total_digits();
    if exact_tail {
        if run != total {
            return None;
        }
    } else if run < total {
        return None;
    }
    Some((digits_start, digits_end))
}

struct PrimaryMatch {
    digits_start: usize,
    digits_end: usize,
    after_draft_prefix: bool,
}

fn find_primary(
    normalized: &str,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Option<PrimaryMatch> {
    if let Some(found) = find_draft_primary(normalized, policy, seps) {
        return Some(PrimaryMatch {
            digits_start: found.0,
            digits_end: found.1,
            after_draft_prefix: true,
        });
    }
    if let Some(found) = find_canonical_primary(normalized, policy, seps) {
        let (match_start, digits_start, digits_end) = found;
        let hints = find_hints(normalized, policy, seps);
        if let Some(first) = hints.first() {
            if first.start < match_start {
                return None;
            }
        }
        return Some(PrimaryMatch {
            digits_start,
            digits_end,
            after_draft_prefix: false,
        });
    }
    None
}

fn match_draft_keyword(text: &str, position: usize) -> Option<usize> {
    for keyword in ["drafft", "draft"] {
        let Some(end) = position.checked_add(keyword.len()) else {
            continue;
        };
        if end > text.len() {
            continue;
        }
        if text.as_bytes()[position..end].eq_ignore_ascii_case(keyword.as_bytes()) {
            return Some(end);
        }
    }
    None
}

fn find_draft_primary(
    normalized: &str,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Option<(usize, usize)> {
    let mut position = 0usize;
    while position < normalized.len() {
        if !normalized.is_char_boundary(position) {
            position += 1;
            continue;
        }
        let previous_is_letter = normalized[..position]
            .chars()
            .next_back()
            .map(|ch| ch.is_ascii_alphabetic())
            .unwrap_or(false);
        if !previous_is_letter {
            if let Some(mut cursor) = match_draft_keyword(normalized, position) {
                while cursor < normalized.len()
                    && matches!(normalized.as_bytes()[cursor], b'-' | b'_' | b' ')
                {
                    cursor += 1;
                }
                if let Some(digits) =
                    match_family_digits_at(normalized, cursor, policy, seps, false, true)
                {
                    return Some(digits);
                }
            }
        }
        let ch = normalized[position..].chars().next()?;
        position += ch.len_utf8();
    }
    None
}

fn find_canonical_primary(
    normalized: &str,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Option<(usize, usize, usize)> {
    let mut position = 0usize;
    while position < normalized.len() {
        if !normalized.is_char_boundary(position) {
            position += 1;
            continue;
        }
        let previous_is_alnum = normalized[..position]
            .chars()
            .next_back()
            .map(|ch| ch.is_ascii_alphanumeric())
            .unwrap_or(false);
        if !previous_is_alnum {
            if let Some((digits_start, digits_end)) =
                match_family_digits_at(normalized, position, policy, seps, false, true)
            {
                return Some((position, digits_start, digits_end));
            }
        }
        let ch = normalized[position..].chars().next()?;
        position += ch.len_utf8();
    }
    None
}

fn find_malformed(
    normalized: &str,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Option<String> {
    let mut position = 0usize;
    while position < normalized.len() {
        if !normalized.is_char_boundary(position) {
            position += 1;
            continue;
        }
        let previous_is_alnum = normalized[..position]
            .chars()
            .next_back()
            .map(|ch| ch.is_ascii_alphanumeric())
            .unwrap_or(false);
        if !previous_is_alnum && family_matches_at(normalized, position, policy) {
            let after_family = position + policy.family.len();
            let group_start = match normalized[after_family..].chars().next() {
                Some('-') if seps.dash => after_family + 1,
                Some('_') if seps.underscore => after_family + 1,
                Some(ch) if is_space_char(ch) && seps.space => after_family + ch.len_utf8(),
                _ => after_family,
            };
            let mut group_end = group_start;
            while group_end < normalized.len()
                && normalized.as_bytes()[group_end].is_ascii_alphanumeric()
            {
                group_end += 1;
            }
            let count = group_end - group_start;
            if count >= 2 {
                let take = count.min(12);
                return Some(normalized[position..group_start + take].to_owned());
            }
        }
        let ch = normalized[position..].chars().next()?;
        position += ch.len_utf8();
    }
    None
}

fn parse_revision(normalized: &str, digits_end: usize) -> (Option<u32>, Option<u32>, Vec<String>) {
    let mut issues: Vec<String> = Vec::new();
    let tail = &normalized[digits_end..];
    let mut working_rev: Option<u32> = None;
    let mut document_version: Option<u32> = None;

    let attached = match_attached_revision(tail);
    if let Some((marker, number)) = attached {
        if marker == 'r' {
            working_rev = Some(number);
        } else {
            document_version = Some(number);
        }
    }

    let extension = suffix(normalized);
    let text_without_extension = if extension.is_empty() {
        normalized
    } else {
        &normalized[..normalized.len() - extension.len()]
    };

    if working_rev.is_none() {
        if let Some(number) = match_trailing_revision(text_without_extension) {
            working_rev = Some(number);
        }
    } else if attached.is_some() {
        if let Some(number) = match_trailing_revision(text_without_extension) {
            if Some(number) != working_rev {
                issues.push("revision_conflict".to_owned());
            }
        }
    }
    (working_rev, document_version, issues)
}

/// Legacy `_ATTACHED_REV_RE`: `[ \t]*[-_]?[ \t]*([rv])(\d{1,3})(?!\d)` anchored
/// at the start of the tail after the primary TDoc.
fn match_attached_revision(tail: &str) -> Option<(char, u32)> {
    let bytes = tail.as_bytes();
    let mut position = 0usize;
    while position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
        position += 1;
    }
    if position < bytes.len() && matches!(bytes[position], b'-' | b'_') {
        position += 1;
    }
    while position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
        position += 1;
    }
    if position >= bytes.len() {
        return None;
    }
    let marker = (bytes[position] as char).to_ascii_lowercase();
    if marker != 'r' && marker != 'v' {
        return None;
    }
    position += 1;
    let digits_start = position;
    while position < bytes.len() && bytes[position].is_ascii_digit() {
        position += 1;
    }
    let count = position - digits_start;
    if !(1..=3).contains(&count) {
        return None;
    }
    let number = tail[digits_start..position].parse::<u32>().ok()?;
    Some((marker, number))
}

/// Legacy `_TRAILING_REV_RE`: `(?:^|[\s_\-])r(\d{1,3})[.\s]*$`.
fn match_trailing_revision(text_without_extension: &str) -> Option<u32> {
    let bytes = text_without_extension.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'.' | b' ' | b'\t' | b'\n' | b'\r') {
        end -= 1;
    }
    let mut digits_start = end;
    while digits_start > 0 && bytes[digits_start - 1].is_ascii_digit() {
        digits_start -= 1;
    }
    let count = end - digits_start;
    if !(1..=3).contains(&count) {
        return None;
    }
    if digits_start == 0 {
        return None;
    }
    let marker_position = digits_start - 1;
    if !matches!(bytes[marker_position], b'r' | b'R') {
        return None;
    }
    if marker_position > 0 {
        let previous = text_without_extension[..marker_position]
            .chars()
            .next_back()?;
        if !is_space_char(previous) && previous != '_' && previous != '-' {
            return None;
        }
    }
    text_without_extension[digits_start..end]
        .parse::<u32>()
        .ok()
}

struct HintMatch {
    start: usize,
    end: usize,
    kind: &'static str,
}

fn hint_kind_for_phrase(phrase: &str) -> &'static str {
    match phrase {
        "was" => "was",
        "revision of" | "revision_of" | "revision-of" => "revision_of",
        "merged" => "merged",
        "merging" => "merging",
        "mergering" => "mergering",
        "merger" => "merger",
        "merger of" | "merger_of" | "merger-of" => "merger_of",
        "merge of" | "merge_of" | "merge-of" => "merge_of",
        _ => "was",
    }
}

fn find_hints(normalized: &str, policy: &TdocLexicalPolicy, seps: &SeparatorSet) -> Vec<HintMatch> {
    let mut hints = Vec::new();
    let mut position = 0usize;
    while position < normalized.len() {
        if !normalized.is_char_boundary(position) {
            position += 1;
            continue;
        }
        if let Some((phrase, end)) = match_hint_at(normalized, position, policy, seps) {
            hints.push(HintMatch {
                start: position,
                end,
                kind: hint_kind_for_phrase(phrase),
            });
            position = end;
        } else {
            let Some(ch) = normalized[position..].chars().next() else {
                break;
            };
            position += ch.len_utf8();
        }
    }
    hints
}

fn match_hint_at<'a>(
    normalized: &'a str,
    position: usize,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Option<(&'a str, usize)> {
    let previous_is_letter = normalized[..position]
        .chars()
        .next_back()
        .map(|ch| ch.is_ascii_alphabetic())
        .unwrap_or(false);
    if previous_is_letter {
        return None;
    }
    for phrase in HINT_PHRASES {
        let Some(end) = position.checked_add(phrase.len()) else {
            continue;
        };
        if end > normalized.len() {
            continue;
        }
        if !normalized.as_bytes()[position..end].eq_ignore_ascii_case(phrase.as_bytes()) {
            continue;
        }
        let next_is_letter = normalized[end..]
            .chars()
            .next()
            .map(|ch| ch.is_ascii_alphabetic())
            .unwrap_or(false);
        let lookahead_ok = !next_is_letter
            || match_family_digits_at(normalized, end, policy, seps, false, false).is_some();
        if lookahead_ok {
            return Some((phrase, end));
        }
    }
    None
}

fn skip_hint_separators(text: &str, mut position: usize) -> usize {
    loop {
        let mut advanced = false;
        while position < text.len() {
            let Some(ch) = text[position..].chars().next() else {
                break;
            };
            if is_space_char(ch) || matches!(ch, ',' | '_' | '+' | '-' | '&') {
                position += ch.len_utf8();
                advanced = true;
            } else {
                break;
            }
        }
        if position < text.len()
            && text.as_bytes()[position..].len() >= 3
            && text.as_bytes()[position..position + 3].eq_ignore_ascii_case(b"and")
        {
            let previous_ok = text[..position]
                .chars()
                .next_back()
                .map(|ch| !is_word_char(ch))
                .unwrap_or(true);
            let next_ok = text[position + 3..]
                .chars()
                .next()
                .map(|ch| !is_word_char(ch))
                .unwrap_or(true);
            if previous_ok && next_ok {
                position += 3;
                continue;
            }
        }
        if !advanced {
            break;
        }
    }
    position
}

fn match_bare_digits_at(text: &str, position: usize, width: usize) -> Option<(usize, usize)> {
    if position > text.len() || !text.is_char_boundary(position) {
        return None;
    }
    if let Some(previous) = text[..position].chars().next_back() {
        if is_ascii_digit_char(previous) {
            return None;
        }
    }
    let mut end = position;
    while end < text.len() && text.as_bytes()[end].is_ascii_digit() {
        end += 1;
    }
    if end - position != width {
        return None;
    }
    Some((position, end))
}

fn collect_hint_tokens(
    normalized: &str,
    start: usize,
    primary: Option<&str>,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut position = start;
    let total = policy.total_digits();
    let serial = usize::from(policy.serial_digits);
    while position < normalized.len() {
        let skipped = skip_hint_separators(normalized, position);
        if skipped != position {
            position = skipped;
        }
        if position >= normalized.len() {
            break;
        }

        if let Some((digits_start, digits_end)) =
            match_family_digits_at(normalized, position, policy, seps, false, true)
        {
            let token = policy.format_canonical(&normalized[digits_start..digits_end]);
            if token != primary.unwrap_or_default() && !tokens.contains(&token) {
                tokens.push(token);
            }
            position = digits_end;
            continue;
        }

        if let Some((digits_start, digits_end)) = match_bare_digits_at(normalized, position, total)
        {
            let token = policy.format_canonical(&normalized[digits_start..digits_end]);
            if token != primary.unwrap_or_default() && !tokens.contains(&token) {
                tokens.push(token);
            }
            position = digits_end;
            continue;
        }

        if let Some((digits_start, digits_end)) = match_bare_digits_at(normalized, position, serial)
        {
            let digits = &normalized[digits_start..digits_end];
            let token = format!("{}{}", policy.series_prefix, digits);
            if token != primary.unwrap_or_default() && !tokens.contains(&token) {
                tokens.push(token);
            }
            position = digits_end;
            continue;
        }
        break;
    }
    tokens
}

fn source_hints(
    normalized: &str,
    primary: Option<&str>,
    policy: &TdocLexicalPolicy,
    seps: &SeparatorSet,
) -> (Vec<String>, Option<String>) {
    let mut hints: Vec<String> = Vec::new();
    let mut first_kind: Option<String> = None;
    for hint in find_hints(normalized, policy, seps) {
        if first_kind.is_none() {
            first_kind = Some(hint.kind.to_owned());
        }
        for token in collect_hint_tokens(normalized, hint.end, primary, policy, seps) {
            if !hints.contains(&token) {
                hints.push(token);
            }
        }
    }
    (hints, first_kind)
}
