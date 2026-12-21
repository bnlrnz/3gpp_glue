//! Canonical 3GPP spec references and the two legacy document-token parsers.
//!
//! Butler fetch/sync validation is strict (`NN.NNN` or `NN.NNN-N`), while the
//! downloader's `parse_document` only requires a numeric series and a nonempty
//! remainder after the first dot. Both forms are exposed separately so callers
//! can preserve the behavior of the tool they replace.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// Errors from parsing 3GPP document tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SpecRefError {
    #[error("invalid canonical document number: expected NN.NNN or NN.NNN-N")]
    InvalidCanonical,

    #[error("document token is missing a '.' separator")]
    MissingSeparator,

    #[error("document series is empty")]
    EmptySeries,

    #[error("document series must contain ASCII digits only")]
    NonNumericSeries,

    #[error("document number after '.' is empty")]
    EmptyPart,
}

/// 3GPP spec number: two-digit series and the part after the dot, which may
/// include a multipart suffix (`33.328`, `33.129-1`).
///
/// `parse_canonical` enforces the strict archive/fetch shape. The tolerant
/// downloader `parse_document` constructor may produce other nonempty parts
/// (for example `33.117.1` or `33.abc`), matching the legacy `partition('.')`
/// parser; `parse_canonical` remains the invariant-preserving constructor for
/// canonical values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpecRef {
    series: String,
    part: String,
}

impl SpecRef {
    /// Parse a strict canonical document number matching the legacy
    /// `^\d{2}\.\d{3}(-\d+)?$` validator (ASCII digits).
    pub fn parse_canonical(input: &str) -> Result<Self, SpecRefError> {
        let (series, part) = input
            .split_once('.')
            .ok_or(SpecRefError::InvalidCanonical)?;
        if series.len() != 2 || !series.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(SpecRefError::InvalidCanonical);
        }

        let valid_part = match part.split_once('-') {
            Some((number, multipart)) => {
                number.len() == 3
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && !multipart.is_empty()
                    && multipart.bytes().all(|byte| byte.is_ascii_digit())
            }
            None => part.len() == 3 && part.bytes().all(|byte| byte.is_ascii_digit()),
        };
        if !valid_part {
            return Err(SpecRefError::InvalidCanonical);
        }

        Ok(Self {
            series: series.to_owned(),
            part: part.to_owned(),
        })
    }

    /// Two-digit series (`33` for `33.129-1`).
    pub fn series(&self) -> &str {
        &self.series
    }

    /// Number part after the dot, including any multipart suffix (`328`,
    /// `129-1`).
    pub fn part(&self) -> &str {
        &self.part
    }

    /// Canonical dotted form (`33.129-1`).
    pub fn as_canonical(&self) -> String {
        self.to_string()
    }

    /// Legacy archive filename/doc key form, identical to the canonical
    /// dotted form.
    pub fn doc_key(&self) -> String {
        self.as_canonical()
    }

    /// Digits-only document identifier (`33.129-1` -> `331291`).
    pub fn doc_digits(&self) -> String {
        self.series
            .chars()
            .chain(self.part.chars())
            .filter(char::is_ascii_digit)
            .collect()
    }

    pub(crate) fn from_raw_parts(series: String, part: String) -> Self {
        Self { series, part }
    }
}

impl fmt::Display for SpecRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.series, self.part)
    }
}

impl FromStr for SpecRef {
    type Err = SpecRefError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse_canonical(input)
    }
}

/// Strict legacy butler fetch/sync document-number validator.
///
/// Accepts `NN.NNN` and `NN.NNN-N` (ASCII digits) and returns the parsed
/// reference.
pub fn validate_document_number(input: &str) -> Result<SpecRef, SpecRefError> {
    SpecRef::parse_canonical(input)
}

/// Tolerant legacy downloader `parse_document` parser.
///
/// Splits at the first `.` and requires a nonempty all-digit series and a
/// nonempty document remainder; it does not enforce three-digit document
/// numbers or multipart suffix syntax, matching the downloader's
/// `series.partition(".")` behavior. Input is not trimmed, as in the legacy
/// parser.
pub fn parse_document(input: &str) -> Result<SpecRef, SpecRefError> {
    let (series, part) = input
        .split_once('.')
        .ok_or(SpecRefError::MissingSeparator)?;
    if series.is_empty() {
        return Err(SpecRefError::EmptySeries);
    }
    if !series.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(SpecRefError::NonNumericSeries);
    }
    if part.is_empty() {
        return Err(SpecRefError::EmptyPart);
    }
    Ok(SpecRef::from_raw_parts(series.to_owned(), part.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_accepts_strict_archive_forms() {
        for (input, series, part, key, digits) in [
            ("33.328", "33", "328", "33.328", "33328"),
            ("33.129-1", "33", "129-1", "33.129-1", "331291"),
            ("24.501", "24", "501", "24.501", "24501"),
            ("33.129-12", "33", "129-12", "33.129-12", "3312912"),
        ] {
            let spec = SpecRef::parse_canonical(input).expect("valid canonical reference");
            assert_eq!(spec.series(), series);
            assert_eq!(spec.part(), part);
            assert_eq!(spec.as_canonical(), key);
            assert_eq!(spec.doc_key(), key);
            assert_eq!(spec.doc_digits(), digits);
            assert_eq!(spec.to_string(), key);
            assert_eq!(validate_document_number(input), Ok(spec));
            assert_eq!(
                input.parse::<SpecRef>(),
                Ok(SpecRef {
                    series: series.to_owned(),
                    part: part.to_owned(),
                })
            );
        }
    }

    #[test]
    fn canonical_rejects_non_matching_forms() {
        for input in [
            "",
            "abc",
            "24.04U",
            "3.1",
            "33.12",
            "33.3284",
            "33.129-",
            "33.129-1-2",
            "33.129a",
            "33.129.1",
            " 33.328",
            "33.328 ",
            "33",
            ".328",
            "3328",
            "333.328",
        ] {
            assert_eq!(
                SpecRef::parse_canonical(input),
                Err(SpecRefError::InvalidCanonical),
                "{input:?}"
            );
            assert_eq!(
                validate_document_number(input),
                Err(SpecRefError::InvalidCanonical),
                "{input:?}"
            );
            assert!(input.parse::<SpecRef>().is_err(), "{input:?}");
        }
    }

    #[test]
    fn tolerant_parse_document_matches_downloader_partition_semantics() {
        for (input, series, part) in [
            ("33.117", "33", "117"),
            ("38.101-2", "38", "101-2"),
            ("33.117.1", "33", "117.1"),
            ("33.abc", "33", "abc"),
            ("0.0", "0", "0"),
            ("33.117 ", "33", "117 "),
        ] {
            let spec = parse_document(input).expect("valid downloader token");
            assert_eq!(spec.series(), series);
            assert_eq!(spec.part(), part);
            assert_eq!(spec.to_string(), format!("{series}.{part}"));
        }
    }

    #[test]
    fn tolerant_parse_document_rejects_legacy_invalid_tokens() {
        for (input, expected) in [
            ("33", SpecRefError::MissingSeparator),
            ("", SpecRefError::MissingSeparator),
            (".117", SpecRefError::EmptySeries),
            ("33.", SpecRefError::EmptyPart),
            ("x.117", SpecRefError::NonNumericSeries),
            (" 33.117", SpecRefError::NonNumericSeries),
        ] {
            assert_eq!(parse_document(input), Err(expected), "{input:?}");
        }
    }
}
