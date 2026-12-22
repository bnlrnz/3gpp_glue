//! SA3 meeting selectors, ported from `stats.py::_resolve` and `_select`.
//!
//! Resolution order for a token (stripped, lowercased):
//!
//! 1. exact case-insensitive equality with label, file basename or file stem;
//! 2. fullmatch `(?:sa3)?#?(\d+)` against the meeting number;
//! 3. case-insensitive substring of the label or file basename.
//!
//! When several entries match, a unique non-ad-hoc entry is preferred (so
//! `109` selects the main meeting even when an ad-hoc `#109` workbook is also
//! registered); otherwise an ambiguity error lists the matching labels.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use thiserror::Error;

use crate::sa3::meetings::MeetingEntry;

static NUMBER_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:sa3)?#?(\d+)$").expect("valid meeting selector number regex")
});

/// Typed selector errors matching the legacy CLI failures.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SelectorError {
    /// No meeting matched the token.
    #[error("unknown meeting: '{token}'")]
    UnknownMeeting { token: String },
    /// Multiple meetings matched and no unique non-ad-hoc entry resolved it.
    #[error("'{token}' matches multiple meetings: {}", .labels.join(", "))]
    Ambiguous { token: String, labels: Vec<String> },
    /// `--last` was combined with `--from`/`--to`.
    #[error("--last cannot be combined with --from/--to")]
    LastWithRange,
    /// `--last` must be at least 1.
    #[error("--last must be at least 1")]
    InvalidLast,
    /// `--step` must be at least 1.
    #[error("--step must be at least 1")]
    InvalidStep,
    /// Resolved `--from` comes after resolved `--to`.
    #[error("--from must not come after --to")]
    FromAfterTo,
}

fn basename(file: &Path) -> String {
    file.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned()
}

fn stem(file: &Path) -> String {
    file.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("")
        .to_owned()
}

fn resolve_index(entries: &[MeetingEntry], token: &str) -> Result<usize, SelectorError> {
    let token = token.trim();
    let lowered = token.to_lowercase();

    let mut matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, meeting)| {
            meeting.label.to_lowercase() == lowered
                || basename(&meeting.file).to_lowercase() == lowered
                || stem(&meeting.file).to_lowercase() == lowered
        })
        .map(|(index, _)| index)
        .collect();

    if matches.is_empty() {
        if let Some(captures) = NUMBER_TOKEN_RE.captures(&lowered) {
            if let Ok(number) = captures[1].parse::<u32>() {
                matches = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, meeting)| meeting.number == Some(number))
                    .map(|(index, _)| index)
                    .collect();
            }
        }
    }

    if matches.is_empty() {
        matches = entries
            .iter()
            .enumerate()
            .filter(|(_, meeting)| {
                meeting.label.to_lowercase().contains(&lowered)
                    || basename(&meeting.file).to_lowercase().contains(&lowered)
            })
            .map(|(index, _)| index)
            .collect();
    }

    if matches.is_empty() {
        return Err(SelectorError::UnknownMeeting {
            token: token.to_owned(),
        });
    }

    if matches.len() > 1 {
        let main: Vec<usize> = matches
            .iter()
            .copied()
            .filter(|&index| !entries[index].adhoc)
            .collect();
        if main.len() == 1 {
            return Ok(main[0]);
        }
        let labels = matches
            .iter()
            .map(|&index| entries[index].label.clone())
            .collect();
        return Err(SelectorError::Ambiguous {
            token: token.to_owned(),
            labels,
        });
    }
    Ok(matches[0])
}

/// Resolve a meeting token to its index in `entries`.
pub fn resolve_meeting(entries: &[MeetingEntry], token: &str) -> Result<usize, SelectorError> {
    resolve_index(entries, token)
}

/// Resolve a meeting token to the entry itself.
pub fn resolve_meeting_entry<'a>(
    entries: &'a [MeetingEntry],
    token: &str,
) -> Result<&'a MeetingEntry, SelectorError> {
    resolve_index(entries, token).map(|index| &entries[index])
}

/// Selection options mirroring the legacy `--from`, `--to`, `--last` and
/// `--step` CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingSelection {
    pub from: Option<String>,
    pub to: Option<String>,
    pub last: Option<usize>,
    pub step: usize,
}

impl Default for MeetingSelection {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            last: None,
            step: 1,
        }
    }
}

impl MeetingSelection {
    /// Default selection: all meetings with step 1.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_from(mut self, token: impl Into<String>) -> Self {
        self.from = Some(token.into());
        self
    }

    pub fn with_to(mut self, token: impl Into<String>) -> Self {
        self.to = Some(token.into());
        self
    }

    pub fn with_last(mut self, last: usize) -> Self {
        self.last = Some(last);
        self
    }

    pub fn with_step(mut self, step: usize) -> Self {
        self.step = step;
        self
    }
}

/// Select meeting indices with legacy `_select` semantics.
pub fn select_indices(
    entries: &[MeetingEntry],
    selection: &MeetingSelection,
) -> Result<Vec<usize>, SelectorError> {
    if selection.step < 1 {
        return Err(SelectorError::InvalidStep);
    }
    let selected: Vec<usize> = if let Some(last) = selection.last {
        if selection.from.is_some() || selection.to.is_some() {
            return Err(SelectorError::LastWithRange);
        }
        if last < 1 {
            return Err(SelectorError::InvalidLast);
        }
        let start = entries.len().saturating_sub(last);
        (start..entries.len()).collect()
    } else {
        let start = match &selection.from {
            Some(token) => resolve_index(entries, token)?,
            None => 0,
        };
        let end = match &selection.to {
            Some(token) => resolve_index(entries, token)?,
            None => entries
                .len()
                .checked_sub(1)
                .ok_or(SelectorError::FromAfterTo)?,
        };
        if start > end {
            return Err(SelectorError::FromAfterTo);
        }
        (start..=end).collect()
    };
    Ok(selected.into_iter().step_by(selection.step).collect())
}

/// Select meeting entries with legacy `_select` semantics. `--from`/`--to`
/// are inclusive and default to the first/last meeting; `--step` slices the
/// selected range with `[::step]`.
pub fn select_range<'a>(
    entries: &'a [MeetingEntry],
    selection: &MeetingSelection,
) -> Result<Vec<&'a MeetingEntry>, SelectorError> {
    Ok(select_indices(entries, selection)?
        .into_iter()
        .map(|index| &entries[index])
        .collect())
}
