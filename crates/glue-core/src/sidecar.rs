//! Deterministic sidecar format: `# key: value` header, `# ---`, CSV body.
//!
//! Headers preserve insertion order. Lines use LF (`\n`) endings. The CSV body
//! uses minimal RFC 4180 escaping: fields containing a comma, quote, CR or LF
//! are wrapped in double quotes and internal quotes are doubled. Every body row
//! is terminated by LF; an empty body emits no rows after the separator.
//! Metadata keys are unique and contain no `:`, line breaks or surrounding
//! whitespace; values contain no line breaks.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use thiserror::Error;

use crate::fs::{self, FsError};

/// Separator line between metadata headers and the CSV body.
pub const SEPARATOR: &str = "# ---";

/// Errors from building, parsing or writing a sidecar.
#[derive(Debug, Error)]
pub enum SidecarError {
    #[error("sidecar metadata key must not be empty")]
    EmptyKey,

    #[error(
        "sidecar metadata key {0:?} must not contain `:`, line breaks or surrounding whitespace"
    )]
    InvalidKey(String),

    #[error("sidecar metadata value for key {key:?} must not contain line breaks")]
    InvalidValue { key: String },

    #[error("duplicate sidecar metadata key {0:?}")]
    DuplicateKey(String),

    #[error("missing sidecar separator line `{SEPARATOR}`")]
    MissingSeparator,

    #[error("malformed sidecar header at line {line}: {reason}")]
    MalformedHeader { line: usize, reason: String },

    #[error("malformed sidecar CSV body: {0}")]
    MalformedCsv(String),

    #[error("sidecar body row {index} must contain at least one field")]
    EmptyRow { index: usize },

    #[error(transparent)]
    Fs(#[from] FsError),
}

/// A parsed sidecar: ordered metadata and CSV body rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sidecar {
    metadata: Vec<(String, String)>,
    rows: Vec<Vec<String>>,
}

impl Sidecar {
    /// Creates an empty sidecar.
    pub fn new() -> Self {
        Self::default()
    }

    /// Metadata entries in insertion order.
    pub fn metadata(&self) -> &[(String, String)] {
        &self.metadata
    }

    /// Looks up a metadata value by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    }

    /// Appends a metadata entry, rejecting invalid or duplicate keys/values.
    pub fn push_metadata(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), SidecarError> {
        let key = key.into();
        let value = value.into();
        validate_key(&key)?;
        validate_value(&key, &value)?;
        if self.metadata.iter().any(|(existing, _)| existing == &key) {
            return Err(SidecarError::DuplicateKey(key));
        }
        self.metadata.push((key, value));
        Ok(())
    }

    /// Body rows in order.
    pub fn rows(&self) -> &[Vec<String>] {
        &self.rows
    }

    /// Consumes the sidecar and returns its body rows.
    pub fn into_rows(self) -> Vec<Vec<String>> {
        self.rows
    }

    /// Appends a CSV body row. Rows must have at least one field.
    pub fn push_row<I, S>(&mut self, row: I) -> Result<(), SidecarError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let row: Vec<String> = row.into_iter().map(Into::into).collect();
        if row.is_empty() {
            return Err(SidecarError::EmptyRow {
                index: self.rows.len(),
            });
        }
        self.rows.push(row);
        Ok(())
    }

    /// Parses a sidecar from its textual representation.
    pub fn parse(input: &str) -> Result<Self, SidecarError> {
        let mut metadata = Vec::new();
        let mut position = 0usize;
        let mut line_number = 1usize;
        let body;

        loop {
            if position >= input.len() {
                return Err(SidecarError::MissingSeparator);
            }
            let line_end = input[position..].find('\n').map(|offset| position + offset);
            let (line_with_cr, next_position) = match line_end {
                Some(end) => (&input[position..end], end + 1),
                None => (&input[position..], input.len()),
            };
            let line = line_with_cr.strip_suffix('\r').unwrap_or(line_with_cr);
            if line == SEPARATOR {
                body = &input[next_position..];
                break;
            }
            parse_header_line(line, line_number, &mut metadata)?;
            position = next_position;
            line_number += 1;
        }

        let rows = parse_csv(body)?;
        Ok(Self { metadata, rows })
    }

    /// Atomically writes the rendered sidecar to `path`.
    ///
    /// The parent directory must already exist.
    pub fn write_to(&self, path: impl AsRef<Path>) -> Result<(), SidecarError> {
        fs::atomic_write(path, self.to_string())?;
        Ok(())
    }
}

impl fmt::Display for Sidecar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (key, value) in &self.metadata {
            writeln!(f, "# {key}: {value}")?;
        }
        writeln!(f, "{SEPARATOR}")?;
        for row in &self.rows {
            for (index, field) in row.iter().enumerate() {
                if index > 0 {
                    f.write_str(",")?;
                }
                write_csv_field(f, field)?;
            }
            f.write_str("\n")?;
        }
        Ok(())
    }
}

impl FromStr for Sidecar {
    type Err = SidecarError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

fn validate_key(key: &str) -> Result<(), SidecarError> {
    if key.is_empty() {
        return Err(SidecarError::EmptyKey);
    }
    if key.trim() != key || key.chars().any(|ch| ch == ':' || ch == '\r' || ch == '\n') {
        return Err(SidecarError::InvalidKey(key.to_owned()));
    }
    Ok(())
}

fn validate_value(key: &str, value: &str) -> Result<(), SidecarError> {
    if value.chars().any(|ch| ch == '\r' || ch == '\n') {
        return Err(SidecarError::InvalidValue {
            key: key.to_owned(),
        });
    }
    Ok(())
}

fn parse_header_line(
    line: &str,
    line_number: usize,
    metadata: &mut Vec<(String, String)>,
) -> Result<(), SidecarError> {
    let Some(rest) = line.strip_prefix("# ") else {
        return Err(SidecarError::MalformedHeader {
            line: line_number,
            reason: "header lines must start with `# `".to_owned(),
        });
    };
    let Some((key, value)) = rest.split_once(": ") else {
        return Err(SidecarError::MalformedHeader {
            line: line_number,
            reason: "expected `: ` between key and value".to_owned(),
        });
    };
    validate_key(key).map_err(|error| SidecarError::MalformedHeader {
        line: line_number,
        reason: error.to_string(),
    })?;
    validate_value(key, value).map_err(|error| SidecarError::MalformedHeader {
        line: line_number,
        reason: error.to_string(),
    })?;
    if metadata.iter().any(|(existing, _)| existing == key) {
        return Err(SidecarError::DuplicateKey(key.to_owned()));
    }
    metadata.push((key.to_owned(), value.to_owned()));
    Ok(())
}

fn write_csv_field(f: &mut fmt::Formatter<'_>, field: &str) -> fmt::Result {
    let needs_quoting = field
        .chars()
        .any(|ch| matches!(ch, ',' | '"' | '\r' | '\n'));
    if !needs_quoting {
        return f.write_str(field);
    }
    f.write_str("\"")?;
    for ch in field.chars() {
        if ch == '"' {
            f.write_str("\"\"")?;
        } else {
            write!(f, "{ch}")?;
        }
    }
    f.write_str("\"")
}

fn parse_csv(body: &str) -> Result<Vec<Vec<String>>, SidecarError> {
    if body.is_empty() {
        return Ok(Vec::new());
    }

    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = body.chars().peekable();
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut field_started = false;
    let mut record_dirty = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                field.push(ch);
            }
            continue;
        }

        if after_quote {
            match ch {
                ',' => {
                    row.push(std::mem::take(&mut field));
                    field_started = false;
                    after_quote = false;
                    record_dirty = true;
                }
                '\r' | '\n' => {
                    if ch == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                    field_started = false;
                    after_quote = false;
                    record_dirty = false;
                }
                other => {
                    return Err(SidecarError::MalformedCsv(format!(
                        "unexpected character {other:?} after closing quote"
                    )));
                }
            }
            continue;
        }

        match ch {
            '"' => {
                if field_started {
                    return Err(SidecarError::MalformedCsv(
                        "unexpected quote inside unquoted field".to_owned(),
                    ));
                }
                in_quotes = true;
                field_started = true;
                record_dirty = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
                record_dirty = true;
            }
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                field_started = false;
                record_dirty = false;
            }
            other => {
                field.push(other);
                field_started = true;
                record_dirty = true;
            }
        }
    }

    if in_quotes {
        return Err(SidecarError::MalformedCsv(
            "unclosed quoted field".to_owned(),
        ));
    }
    if after_quote || record_dirty || field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }

    Ok(rows)
}
