//! Mirko mail subject parsing and thread-key normalization (S6-17).
//!
//! Rust port of legacy `mirko/ingest/mail_subject.py`, driven by the generic
//! four-part [`SessionPolicy`] (S6-01) and the filename-hint parser (S6-15).
//!
//! Parsing is pure and deterministic: it never performs IO, never panics on
//! malformed/unicode/empty input, and preserves legacy compatibility rules:
//!
//! * All meeting tags in the subject are detected with
//!   [`crate::policy::find_meeting_tags`] and indexed on [`SubjectInfo`]. The
//!   first detected tag is retained as `meeting_id` for legacy first-tag
//!   compatibility; [`SubjectInfo::matches_policy`] delegates to
//!   [`IdentityPolicy::accepts_detected`] so both `FirstDetected` and the future
//!   `AnyDetected` mode work without changing the parser.
//! * Bracket contents matching `\d+(?:\.\d+)*` become agenda items, excluding
//!   any bracket containing `KI#` (legacy agenda cells).
//! * TDoc tokens are full forms found anywhere in the mail subject using the
//!   policy's [`TextContext::Mail`] rules (canonical family, widths,
//!   separators, case and prior-year acceptance). Bare numeric forms are never
//!   accepted in mail text.
//! * Working revision and document version come from
//!   [`crate::ingest::filename::parse_filename`] applied to the whitespace
//!   normalized subject, with the legacy bracket fallback `] -? rN` when no
//!   filename-derived working revision exists. Source hints and hint kind are
//!   the policy-driven filename-hint results.
//! * [`normalize_subject`] matches the legacy thread key: leading localized
//!   reply prefixes are stripped, whitespace is collapsed, and the text is
//!   case-folded. Meeting tags and brackets are retained (legacy behavior).

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::ingest::filename::parse_filename;
use crate::policy::{find_meeting_tags, IdentityPolicy, SessionPolicy, TextContext};

static REPLY_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:(?:re|fwd|fw|aw|sv|antwort)\s*(?:\[\d+\])?\s*:\s*)+")
        .expect("static reply-prefix regex is valid")
});

static BRACKET_REV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\]\s*-?\s*r(\d{1,3})").expect("static bracket revision regex is valid")
});

/// One meeting tag detected in a mail subject.
///
/// `ordinal` is the zero-based detection order, `first` is `ordinal == 0`, and
/// `start`/`end` are UTF-8 byte offsets into [`SubjectInfo::raw`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectMeetingTag {
    /// Original spelling in the raw subject.
    pub raw: String,
    /// Canonical uppercase meeting tag such as `SA3#900`.
    pub canonical: String,
    /// Zero-based detection order (the legacy compatibility tag is ordinal 0).
    pub ordinal: usize,
    /// UTF-8 byte offset of the start of the tag in [`SubjectInfo::raw`].
    pub start: usize,
    /// UTF-8 byte offset of the end of the tag in [`SubjectInfo::raw`].
    pub end: usize,
    /// True only for the first detected tag (legacy first-tag compatibility).
    pub first: bool,
}

/// Legacy-shaped inference metadata embedded in a [`SubjectInfo`].
///
/// Field names match the JSON object legacy Mirko stored in the `email`
/// table's `inference` column for subject parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectInference {
    pub meeting_id: Option<String>,
    pub agenda_items: Vec<String>,
    pub tdocs: Vec<String>,
    pub working_rev: Option<u32>,
    pub source_hints: Vec<String>,
    pub hint_kind: Option<String>,
}

/// Parsed mail subject information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectInfo {
    /// Original subject string, unchanged.
    pub raw: String,
    /// Legacy thread key from [`normalize_subject`] (reply prefixes stripped,
    /// whitespace collapsed, case-folded; tags/brackets retained).
    pub normalized_subject: String,
    /// First detected meeting tag in canonical form (legacy `meeting_id`),
    /// used for initial first-tag compatibility matching.
    pub meeting_id: Option<String>,
    /// Every detected meeting tag in subject order (all indexed, not only the
    /// compatibility tag).
    pub meeting_tags: Vec<SubjectMeetingTag>,
    /// Unique bracket agenda items in first-occurrence order.
    pub agenda_items: Vec<String>,
    /// Unique canonical full TDoc tokens in first-occurrence order.
    pub tdocs: Vec<String>,
    /// Working revision (`-rN`, `_rN`, trailing `rN`, or bracket `] -rN`).
    pub working_rev: Option<u32>,
    /// Document version (`-vN`) reported by the filename-hint parser, if any.
    pub document_version: Option<u32>,
    /// Policy-driven filename hint source TDocs.
    pub source_hints: Vec<String>,
    /// First filename hint phrase kind, if any.
    pub hint_kind: Option<String>,
    /// Legacy-compatible inference metadata.
    pub inference: SubjectInference,
}

impl SubjectInfo {
    /// First bracket agenda item, mirroring legacy `SubjectInfo.agenda_item`.
    pub fn agenda_item(&self) -> Option<&str> {
        self.agenda_items.first().map(String::as_str)
    }

    /// Canonical first detected meeting tag, if the subject is tagged.
    pub fn first_meeting_tag(&self) -> Option<&str> {
        self.meeting_id.as_deref()
    }

    /// Canonical spellings of every detected meeting tag in order.
    pub fn detected_tag_canonicals(&self) -> Vec<String> {
        self.meeting_tags
            .iter()
            .map(|tag| tag.canonical.clone())
            .collect()
    }

    /// Whether the detected subject tags match `identity` under its configured
    /// [`crate::policy::TagMatchMode`].
    ///
    /// With the compatibility default (`FirstDetected`) only the first
    /// detected tag is considered even though every tag is indexed. Untagged
    /// and foreign subjects return `false`.
    pub fn matches_policy(&self, identity: &IdentityPolicy) -> bool {
        identity.accepts_detected(&self.detected_tag_canonicals())
    }

    /// Convenience wrapper around [`Self::matches_policy`] for a session policy.
    pub fn accepted_by(&self, policy: &SessionPolicy) -> bool {
        self.matches_policy(&policy.identity)
    }
}

/// Produce the legacy thread-fallback key for a subject.
///
/// Strips leading localized reply prefixes (`Re:`, `Fwd:`, `Fw:`, `Aw:`,
/// `Sv:`, `Antwort:`, including `Re[2]:` and repeated prefixes), collapses
/// whitespace to single ASCII spaces, trims, and case-folds. Meeting tags and
/// bracketed text are kept, matching legacy `normalize_subject`.
pub fn normalize_subject(subject: &str) -> String {
    let stripped = REPLY_PREFIX_RE.replace(subject, "");
    case_fold(&collapse_whitespace(&stripped))
}

/// Parse a decoded mail subject against a session policy.
///
/// `raw_subject` is the already-decoded Subject header text (MIME/RFC 2047
/// decoding is a transport concern handled by S6-18). Parsing never fails.
pub fn parse_subject(raw_subject: &str, policy: &SessionPolicy) -> SubjectInfo {
    let raw = raw_subject.to_owned();
    let normalized_subject = normalize_subject(&raw);
    let parse_text = collapse_whitespace(&raw);

    let meeting_tags = detect_meeting_tags(&raw);
    let meeting_id = meeting_tags.first().map(|tag| tag.canonical.clone());

    let mut agenda_items: Vec<String> = Vec::new();
    for content in scan_brackets(&parse_text) {
        if let Some(item) = agenda_from_bracket(content) {
            if !agenda_items.contains(&item) {
                agenda_items.push(item);
            }
        }
    }

    let mut tdocs: Vec<String> = Vec::new();
    for found in policy
        .tdoc
        .matches_for_context(&parse_text, TextContext::Mail)
    {
        if !tdocs.contains(&found.canonical) {
            tdocs.push(found.canonical);
        }
    }

    let heuristic = parse_filename(&parse_text, policy);
    let bracket_rev = bracket_revision(&parse_text);
    let working_rev = heuristic.working_rev.or(bracket_rev);
    let document_version = heuristic.document_version;
    let source_hints = heuristic.source_hints;
    let hint_kind = heuristic.hint_kind;

    let inference = SubjectInference {
        meeting_id: meeting_id.clone(),
        agenda_items: agenda_items.clone(),
        tdocs: tdocs.clone(),
        working_rev,
        source_hints: source_hints.clone(),
        hint_kind: hint_kind.clone(),
    };

    SubjectInfo {
        raw,
        normalized_subject,
        meeting_id,
        meeting_tags,
        agenda_items,
        tdocs,
        working_rev,
        document_version,
        source_hints,
        hint_kind,
        inference,
    }
}

/// Collapse all Unicode whitespace (including NBSP) to single ASCII spaces
/// and trim. Mirrors legacy `_WHITESPACE.sub(" ", ...).strip()`.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch == '\u{a0}' || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Deterministic case fold matching Python `str.casefold()` for the common
/// legacy-relevant cases (Unicode lowercase plus sharp-s/final-sigma/micro).
fn case_fold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{00df}' | '\u{1e9e}' => folded.push_str("ss"),
            '\u{03c2}' => folded.push('\u{03c3}'),
            '\u{00b5}' => folded.push('\u{03bc}'),
            _ => folded.extend(ch.to_lowercase()),
        }
    }
    folded
}

fn detect_meeting_tags(raw: &str) -> Vec<SubjectMeetingTag> {
    find_meeting_tags(raw)
        .into_iter()
        .enumerate()
        .map(|(ordinal, found)| SubjectMeetingTag {
            raw: found.raw,
            canonical: found.canonical,
            ordinal,
            start: found.start,
            end: found.end,
            first: ordinal == 0,
        })
        .collect()
}

/// Legacy `_BRACKET_RE`: non-overlapping `\[([^\]]*)\]` contents in order.
fn scan_brackets(text: &str) -> Vec<&str> {
    let mut contents = Vec::new();
    let mut cursor = 0usize;
    while let Some(open_rel) = text[cursor..].find('[') {
        let open = cursor + open_rel;
        let content_start = open + 1;
        let Some(close_rel) = text[content_start..].find(']') else {
            break;
        };
        let close = content_start + close_rel;
        contents.push(&text[content_start..close]);
        cursor = close + 1;
    }
    contents
}

fn agenda_from_bracket(content: &str) -> Option<String> {
    let text = content.trim();
    if text.is_empty() || text.to_uppercase().contains("KI#") {
        return None;
    }
    for part in text.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    Some(text.to_owned())
}

/// Legacy `_BRACKET_REV_RE`: first `] -? rN` where the number is not followed
/// by another decimal digit.
fn bracket_revision(text: &str) -> Option<u32> {
    for captures in BRACKET_REV_RE.captures_iter(text) {
        let whole = captures.get(0)?;
        if text[whole.end()..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
        {
            continue;
        }
        return captures.get(1)?.as_str().parse::<u32>().ok();
    }
    None
}
