//! Archive filename, version code, duplicate-suffix and ordering rules.
//!
//! These follow the legacy Spec Butler and downloader parsers exactly,
//! including their quirks: two- or three-digit document numbers, hex-ish
//! major/patch digits in three-character version codes, unparsed names sorting
//! last under the doc key `"~"`, and duplicate ranks based on a trailing
//! `"(N)"` suffix.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::spec_ref::SpecRef;

/// Version sort tuple `(release, major, patch)` produced for valid codes.
pub type VersionTuple = (i32, i32, i32);

/// Archive file format recognized for top-level spec files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Pdf,
    Doc,
    Docx,
}

impl ArchiveFormat {
    /// Lowercase extension including the dot.
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Pdf => ".pdf",
            Self::Doc => ".doc",
            Self::Docx => ".docx",
        }
    }

    /// True for `.doc`/`.docx` fallback files (legacy `format != "pdf"`).
    pub const fn is_fallback(self) -> bool {
        !matches!(self, Self::Pdf)
    }
}

/// Legacy filename regex:
/// `^(?P<series>\d{2})(?P<doc>\d{2,3})(?P<part>-\d+)?[-_](?P<version>[0-9A-Za-z]{2,4})(?P<rest>.*)\.(?:pdf|docx?)$`
/// with case-insensitive extensions. Structural digit classes are ASCII only.
static FILENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9]{2})([0-9]{2,3})(-[0-9]+)?[-_]([0-9A-Za-z]{2,4})(.*)\.(?:[pP][dD][fF]|[dD][oO][cC][xX]?)$",
    )
    .expect("archive filename regex is valid")
});

/// Legacy duplicate suffix regex `\s*\(\d+\)$`, matched against the stem.
static DUPLICATE_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\([0-9]+\)$").expect("duplicate suffix regex is valid"));

/// Version code parsed by the legacy `parse_version` algorithm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    /// Release number (`1..=20`) or `None` for unknown/zero releases.
    pub release: Option<u8>,
    /// Dotted version string `"release.major.patch"` when both hex-ish digits
    /// are valid.
    pub version: Option<String>,
    /// Sort tuple; malformed codes from known releases keep the fallback
    /// `(release, -1, -1)`.
    pub tuple: Option<VersionTuple>,
    /// Normalized (trimmed, lowercased) version code that was parsed.
    pub version_code: String,
    /// `version` when available, otherwise the normalized raw `version_code`.
    pub label: String,
}

impl ParsedVersion {
    /// Parse a version code such as `h10`, `ha0` or `gh0`.
    ///
    /// Matches legacy `parse_version`:
    /// - empty input yields all-`None` fields;
    /// - a leading ASCII digit becomes the release number, except `0` (and
    ///   thus draft codes like `010`) yields `None`;
    /// - a leading letter maps only `a..=k` to releases 10..=20 (input is
    ///   lowercased first);
    /// - any code length other than 3 from a known release yields
    ///   `(release, None, Some((release, -1, -1)))`;
    /// - a three-character code decodes both trailing characters as hex
    ///   nibbles; if either is not a hex digit, it falls back to
    ///   `(release, None, Some((release, -1, -1)))`.
    pub fn parse(code: &str) -> Self {
        let normalized = code.trim().to_lowercase();
        if normalized.is_empty() {
            return Self {
                release: None,
                version: None,
                tuple: None,
                version_code: String::new(),
                label: String::new(),
            };
        }

        let chars: Vec<char> = normalized.chars().collect();
        let first = chars[0];
        let release = if first.is_ascii_digit() {
            first.to_digit(10).map(|digit| digit as u8)
        } else {
            release_number_for_letter(first)
        };

        let Some(release) = release else {
            return Self {
                release: None,
                version: None,
                tuple: None,
                label: normalized.clone(),
                version_code: normalized,
            };
        };

        if release == 0 {
            return Self {
                release: None,
                version: None,
                tuple: None,
                label: normalized.clone(),
                version_code: normalized,
            };
        }

        let release_tuple = Some((i32::from(release), -1, -1));
        if chars.len() != 3 {
            return Self {
                release: Some(release),
                version: None,
                tuple: release_tuple,
                label: normalized.clone(),
                version_code: normalized,
            };
        }

        let major = chars[1].to_digit(16);
        let patch = chars[2].to_digit(16);
        let (Some(major), Some(patch)) = (major, patch) else {
            return Self {
                release: Some(release),
                version: None,
                tuple: release_tuple,
                label: normalized.clone(),
                version_code: normalized,
            };
        };

        let version = format!("{}.{}.{}", release, major, patch);
        Self {
            release: Some(release),
            version: Some(version.clone()),
            tuple: Some((i32::from(release), major as i32, patch as i32)),
            version_code: normalized,
            label: version,
        }
    }
}

/// Parse a version code. Convenience wrapper around [`ParsedVersion::parse`].
pub fn parse_version(code: &str) -> ParsedVersion {
    ParsedVersion::parse(code)
}

fn release_number_for_letter(letter: char) -> Option<u8> {
    match letter {
        'a'..='k' => Some(10 + (letter as u8 - b'a')),
        _ => None,
    }
}

/// Parsed top-level spec archive filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFilename {
    filename: String,
    spec: SpecRef,
    doc_key: String,
    doc_digits: String,
    parsed_version: ParsedVersion,
    format: ArchiveFormat,
    rest: String,
    duplicate_style: bool,
}

impl ArchiveFilename {
    /// Parse a top-level spec archive filename, or return `None` when it does
    /// not match the legacy archive naming pattern.
    ///
    /// Matching is case-insensitive only for the extension and lowercases the
    /// version code; structural letters are limited to `[0-9A-Za-z]`.
    pub fn parse(filename: &str) -> Option<Self> {
        let captures = FILENAME_RE.captures(filename)?;
        let series = captures.get(1)?.as_str();
        let doc = captures.get(2)?.as_str();
        let multipart = captures.get(3).map_or("", |matched| matched.as_str());
        let version_raw = captures.get(4)?.as_str();
        let rest = captures.get(5)?.as_str().to_owned();

        let part = format!("{doc}{multipart}");
        let doc_key = format!("{series}.{part}");
        let spec = SpecRef::from_raw_parts(series.to_owned(), part);
        let doc_digits = spec.doc_digits();
        let version_code = version_raw.to_ascii_lowercase();
        let parsed_version = parse_version(&version_code);
        let format = archive_format(filename)?;

        Some(Self {
            filename: filename.to_owned(),
            spec,
            doc_key,
            doc_digits,
            parsed_version,
            format,
            rest,
            duplicate_style: is_duplicate_style_filename(filename),
        })
    }

    /// Original filename as supplied.
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Parsed canonical spec reference.
    pub fn spec(&self) -> &SpecRef {
        &self.spec
    }

    /// Two-digit series.
    pub fn series(&self) -> &str {
        self.spec.series()
    }

    /// Legacy doc key (`33.328`, `33.129-1`).
    pub fn doc_key(&self) -> &str {
        &self.doc_key
    }

    /// Digits-only document key including multipart digits.
    pub fn doc_digits(&self) -> &str {
        &self.doc_digits
    }

    /// Lowercased version code from the filename.
    pub fn version_code(&self) -> &str {
        &self.parsed_version.version_code
    }

    /// Release number when known.
    pub fn release(&self) -> Option<u8> {
        self.parsed_version.release
    }

    /// Dotted version string when valid.
    pub fn version(&self) -> Option<&str> {
        self.parsed_version.version.as_deref()
    }

    /// Sort tuple when the version code is usable.
    pub fn version_tuple(&self) -> Option<VersionTuple> {
        self.parsed_version.tuple
    }

    /// Dotted version or raw version code.
    pub fn version_label(&self) -> &str {
        &self.parsed_version.label
    }

    /// Full parsed version details.
    pub fn parsed_version(&self) -> &ParsedVersion {
        &self.parsed_version
    }

    /// File format from the extension.
    pub fn format(&self) -> ArchiveFormat {
        self.format
    }

    /// True for `.doc`/`.docx` fallback files.
    pub fn is_fallback(&self) -> bool {
        self.format.is_fallback()
    }

    /// Arbitrary text between the version code and the extension (for example
    /// `_AnnexesE_G` or ` (1)`).
    pub fn rest(&self) -> &str {
        &self.rest
    }

    /// True when the filename stem ends in ` (N)`-style duplicate notation.
    pub fn is_duplicate_style(&self) -> bool {
        self.duplicate_style
    }
}

/// Parse a top-level archive filename, returning `None` for non-conforming
/// names (legacy `parse_spec_filename` callers handle those as fallbacks).
pub fn parse_spec_filename(filename: &str) -> Option<ArchiveFilename> {
    ArchiveFilename::parse(filename)
}

/// Return the recognized archive format from a filename suffix,
/// case-insensitively.
pub fn archive_format(filename: &str) -> Option<ArchiveFormat> {
    let dot = filename.rfind('.')?;
    if dot == 0 || dot + 1 >= filename.len() {
        return None;
    }
    let extension = &filename[dot + 1..];
    if extension.eq_ignore_ascii_case("pdf") {
        Some(ArchiveFormat::Pdf)
    } else if extension.eq_ignore_ascii_case("doc") {
        Some(ArchiveFormat::Doc)
    } else if extension.eq_ignore_ascii_case("docx") {
        Some(ArchiveFormat::Docx)
    } else {
        None
    }
}

/// True when `filename` ends with `.pdf`, `.doc` or `.docx`
/// (case-insensitive).
pub fn is_spec_archive_suffix(filename: &str) -> bool {
    archive_format(filename).is_some()
}

/// True when the filename's stem ends in a legacy duplicate marker such as
/// ` (1)` or `(23)` (optional whitespace allowed before the parenthesis).
pub fn is_duplicate_style_filename(filename: &str) -> bool {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    DUPLICATE_SUFFIX_RE.is_match(stem)
}

/// Legacy duplicate rank: `0` for a canonical name, `1` for a duplicate-style
/// name.
pub fn duplicate_rank(filename: &str) -> u8 {
    u8::from(is_duplicate_style_filename(filename))
}

/// Extract the version segment from an archive/PDF filename.
///
/// Matches the downloader's `version_of`: strips a trailing `.zip` or `.pdf`
/// case-insensitively, then returns the text after the last `-`. Returns
/// `None` when there is no hyphen or either side would be empty. The returned
/// slice keeps its original case and borrows from the input.
pub fn version_of_archive_filename(filename: &str) -> Option<&str> {
    let stem = strip_suffix_ignore_ascii_case(filename, ".zip")
        .or_else(|| strip_suffix_ignore_ascii_case(filename, ".pdf"))
        .unwrap_or(filename);
    let (document, version) = stem.rsplit_once('-')?;
    if document.is_empty() || version.is_empty() {
        None
    } else {
        Some(version)
    }
}

fn strip_suffix_ignore_ascii_case<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let value_bytes = value.as_bytes();
    let suffix_bytes = suffix.as_bytes();
    if value_bytes.len() < suffix_bytes.len() {
        return None;
    }
    let split = value_bytes.len() - suffix_bytes.len();
    if value_bytes[split..].eq_ignore_ascii_case(suffix_bytes) {
        value.get(..split)
    } else {
        None
    }
}

/// Legacy entry sort key tuple:
/// `(doc_key or "~", -release, -major, -patch, duplicate_rank, filename)`.
pub type EntrySortKey = (String, i32, i32, i32, u8, String);

/// Build the legacy sort key for one archive entry.
///
/// Unparsed entries use `~` as the doc key and `(-1, -1, -1)` as the version
/// tuple, so they sort after parsed documents. Within a document, newer
/// releases/majors/patches sort first, then canonical filenames before
/// duplicate-style names, then filename lexicographically.
pub fn entry_sort_key(
    doc_key: &str,
    version_tuple: Option<VersionTuple>,
    filename: &str,
) -> EntrySortKey {
    let (release, major, patch) = version_tuple.unwrap_or((-1, -1, -1));
    (
        if doc_key.is_empty() {
            "~".to_owned()
        } else {
            doc_key.to_owned()
        },
        release.saturating_neg(),
        major.saturating_neg(),
        patch.saturating_neg(),
        duplicate_rank(filename),
        filename.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_matches_legacy_table() {
        let cases = [
            (
                "h10",
                Some(17),
                Some("17.1.0"),
                Some((17, 1, 0)),
                "h10",
                "17.1.0",
            ),
            (
                "ha0",
                Some(17),
                Some("17.10.0"),
                Some((17, 10, 0)),
                "ha0",
                "17.10.0",
            ),
            (
                "if0",
                Some(18),
                Some("18.15.0"),
                Some((18, 15, 0)),
                "if0",
                "18.15.0",
            ),
            (
                "k41",
                Some(20),
                Some("20.4.1"),
                Some((20, 4, 1)),
                "k41",
                "20.4.1",
            ),
            ("gh0", Some(16), None, Some((16, -1, -1)), "gh0", "gh0"),
            ("010", None, None, None, "010", "010"),
            ("000", None, None, None, "000", "000"),
            (
                "i00",
                Some(18),
                Some("18.0.0"),
                Some((18, 0, 0)),
                "i00",
                "18.0.0",
            ),
            ("h1", Some(17), None, Some((17, -1, -1)), "h1", "h1"),
            ("k4", Some(20), None, Some((20, -1, -1)), "k4", "k4"),
            ("h", Some(17), None, Some((17, -1, -1)), "h", "h"),
            ("h100", Some(17), None, Some((17, -1, -1)), "h100", "h100"),
            ("z10", None, None, None, "z10", "z10"),
            ("l00", None, None, None, "l00", "l00"),
            (
                "abc",
                Some(10),
                Some("10.11.12"),
                Some((10, 11, 12)),
                "abc",
                "10.11.12",
            ),
            ("", None, None, None, "", ""),
            ("   ", None, None, None, "", ""),
            (
                " H10 ",
                Some(17),
                Some("17.1.0"),
                Some((17, 1, 0)),
                "h10",
                "17.1.0",
            ),
            (
                "H10",
                Some(17),
                Some("17.1.0"),
                Some((17, 1, 0)),
                "h10",
                "17.1.0",
            ),
            (
                "110",
                Some(1),
                Some("1.1.0"),
                Some((1, 1, 0)),
                "110",
                "1.1.0",
            ),
            ("h1z", Some(17), None, Some((17, -1, -1)), "h1z", "h1z"),
            (
                "hf0",
                Some(17),
                Some("17.15.0"),
                Some((17, 15, 0)),
                "hf0",
                "17.15.0",
            ),
        ];
        for (code, release, version, tuple, version_code, label) in cases {
            let parsed = parse_version(code);
            assert_eq!(parsed.release, release, "{code:?}");
            assert_eq!(parsed.version.as_deref(), version, "{code:?}");
            assert_eq!(parsed.tuple, tuple, "{code:?}");
            assert_eq!(parsed.version_code, version_code, "{code:?}");
            assert_eq!(parsed.label, label, "{code:?}");
        }
    }

    #[test]
    fn archive_format_and_suffix_detection() {
        let cases = [
            ("a.pdf", Some((ArchiveFormat::Pdf, ".pdf", false))),
            ("a.PDF", Some((ArchiveFormat::Pdf, ".pdf", false))),
            ("a.Doc", Some((ArchiveFormat::Doc, ".doc", true))),
            ("a.DOCX", Some((ArchiveFormat::Docx, ".docx", true))),
            ("a.docx", Some((ArchiveFormat::Docx, ".docx", true))),
            ("a.txt", None),
            ("pdf", None),
            (".pdf", None),
            ("foo.", None),
            ("foo.PdF", Some((ArchiveFormat::Pdf, ".pdf", false))),
        ];
        for (name, expected) in cases {
            let format = archive_format(name);
            assert_eq!(format.is_some(), is_spec_archive_suffix(name), "{name}");
            match expected {
                Some((expected_format, suffix, fallback)) => {
                    let format = format.expect("recognized suffix");
                    assert_eq!(format, expected_format, "{name}");
                    assert_eq!(format.suffix(), suffix, "{name}");
                    assert_eq!(format.is_fallback(), fallback, "{name}");
                }
                None => assert_eq!(format, None, "{name}"),
            }
        }
    }

    #[test]
    fn archive_filename_parses_butler_and_downloader_examples() {
        let cases = [
            (
                "33328-h10.pdf",
                "33.328",
                "33",
                "33328",
                "h10",
                Some(17),
                Some("17.1.0"),
                Some((17, 1, 0)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "23502-k40.docx",
                "23.502",
                "23",
                "23502",
                "k40",
                Some(20),
                Some("20.4.0"),
                Some((20, 4, 0)),
                ArchiveFormat::Docx,
                "",
                false,
                true,
            ),
            (
                "33116-h00 (1).pdf",
                "33.116",
                "33",
                "33116",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Pdf,
                " (1)",
                true,
                false,
            ),
            (
                "33129-1-010.pdf",
                "33.129-1",
                "33",
                "331291",
                "010",
                None,
                None,
                None,
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "28541-gh0_AnnexesE_G.pdf",
                "28.541",
                "28",
                "28541",
                "gh0",
                Some(16),
                None,
                Some((16, -1, -1)),
                ArchiveFormat::Pdf,
                "_AnnexesE_G",
                false,
                false,
            ),
            (
                "38133-gh0_sB.1-XX.pdf",
                "38.133",
                "38",
                "38133",
                "gh0",
                Some(16),
                None,
                Some((16, -1, -1)),
                ArchiveFormat::Pdf,
                "_sB.1-XX",
                false,
                false,
            ),
            (
                "33117-j01.docx",
                "33.117",
                "33",
                "33117",
                "j01",
                Some(19),
                Some("19.0.1"),
                Some((19, 0, 1)),
                ArchiveFormat::Docx,
                "",
                false,
                true,
            ),
            (
                "33117-H10.PDF",
                "33.117",
                "33",
                "33117",
                "h10",
                Some(17),
                Some("17.1.0"),
                Some((17, 1, 0)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "33117_h00.pdf",
                "33.117",
                "33",
                "33117",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "33117-h00.doc",
                "33.117",
                "33",
                "33117",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Doc,
                "",
                false,
                true,
            ),
            (
                "33117-k4.pdf",
                "33.117",
                "33",
                "33117",
                "k4",
                Some(20),
                None,
                Some((20, -1, -1)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "33117-h100.pdf",
                "33.117",
                "33",
                "33117",
                "h100",
                Some(17),
                None,
                Some((17, -1, -1)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "33117-z10.pdf",
                "33.117",
                "33",
                "33117",
                "z10",
                None,
                None,
                None,
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
            (
                "33116-h00(1).pdf",
                "33.116",
                "33",
                "33116",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Pdf,
                "(1)",
                true,
                false,
            ),
            (
                "33116-h00 (1).tar.pdf",
                "33.116",
                "33",
                "33116",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Pdf,
                " (1).tar",
                false,
                false,
            ),
            (
                "3312-h00.pdf",
                "33.12",
                "33",
                "3312",
                "h00",
                Some(17),
                Some("17.0.0"),
                Some((17, 0, 0)),
                ArchiveFormat::Pdf,
                "",
                false,
                false,
            ),
        ];

        for (
            filename,
            doc_key,
            series,
            doc_digits,
            version_code,
            release,
            version,
            version_tuple,
            format,
            rest,
            duplicate,
            fallback,
        ) in cases
        {
            let parsed = parse_spec_filename(filename).expect("matching archive filename");
            assert_eq!(parsed.filename(), filename);
            assert_eq!(parsed.doc_key(), doc_key, "{filename}");
            assert_eq!(parsed.spec().as_canonical(), doc_key, "{filename}");
            assert_eq!(parsed.series(), series, "{filename}");
            assert_eq!(parsed.doc_digits(), doc_digits, "{filename}");
            assert_eq!(parsed.version_code(), version_code, "{filename}");
            assert_eq!(parsed.release(), release, "{filename}");
            assert_eq!(parsed.version(), version, "{filename}");
            assert_eq!(parsed.version_tuple(), version_tuple, "{filename}");
            assert_eq!(
                parsed.version_label(),
                version.unwrap_or(version_code),
                "{filename}"
            );
            assert_eq!(parsed.format(), format, "{filename}");
            assert_eq!(parsed.is_fallback(), fallback, "{filename}");
            assert_eq!(parsed.rest(), rest, "{filename}");
            assert_eq!(parsed.is_duplicate_style(), duplicate, "{filename}");
            assert_eq!(ArchiveFilename::parse(filename), Some(parsed));
        }
    }

    #[test]
    fn archive_filename_rejects_non_matching_names() {
        for filename in [
            "notes.txt",
            "README",
            "33328-h.pdf",
            "3.328-h10.pdf",
            "33328-h10.txt",
            "33116-h00 (1)",
            "33116-h00.pdf ",
            "33116 h00.pdf",
            "abcdef-h10.pdf",
        ] {
            assert_eq!(parse_spec_filename(filename), None, "{filename:?}");
        }
    }

    #[test]
    fn duplicate_style_detection_matches_stem_suffix() {
        let cases = [
            ("33116-h00 (1).pdf", true, 1),
            ("33116-h00(1).pdf", true, 1),
            ("33116-h00  (23).PDF", true, 1),
            ("33116-h00 (1)", true, 1),
            ("notes (2).txt", true, 1),
            ("33116-h00.pdf", false, 0),
            ("33116-h00 (a).pdf", false, 0),
            ("33116-h00 (1).tar", true, 1),
            ("33116-h00 (1).tar.pdf", false, 0),
            ("33116-h00 (1) .pdf", false, 0),
        ];
        for (filename, duplicate, rank) in cases {
            assert_eq!(
                is_duplicate_style_filename(filename),
                duplicate,
                "{filename}"
            );
            assert_eq!(duplicate_rank(filename), rank, "{filename}");
        }
    }

    #[test]
    fn version_of_archive_filename_matches_downloader() {
        let cases = [
            ("33117-k20.zip", Some("k20")),
            ("33129-1-010.zip", Some("010")),
            ("23502-k40.pdf", Some("k40")),
            ("23700-39-k10.pdf", Some("k10")),
            ("33117-K20.ZIP", Some("K20")),
            ("33129-1-010.Pdf", Some("010")),
            ("33117-h00.docx", Some("h00.docx")),
            ("README", None),
            ("33117.zip", None),
            ("33117-.zip", None),
            ("-k20.zip", None),
            ("-", None),
        ];
        for (filename, expected) in cases {
            assert_eq!(
                version_of_archive_filename(filename),
                expected,
                "{filename}"
            );
        }
    }

    #[test]
    fn entry_sort_key_matches_legacy_order() {
        assert_eq!(
            entry_sort_key("33.328", Some((17, 1, 0)), "33328-h10.pdf"),
            (
                "33.328".to_owned(),
                -17,
                -1,
                0,
                0,
                "33328-h10.pdf".to_owned()
            )
        );
        assert_eq!(
            entry_sort_key("", None, "README"),
            ("~".to_owned(), 1, 1, 1, 0, "README".to_owned())
        );

        let entries = [
            ("33328-h10.pdf", "33.328", Some((17, 1, 0))),
            ("33328-h00.pdf", "33.328", Some((17, 0, 0))),
            ("33328-i00.pdf", "33.328", Some((18, 0, 0))),
            ("33129-1-010.pdf", "33.129-1", None),
            ("33129-1-k10.pdf", "33.129-1", Some((20, 1, 0))),
            ("33116-h00 (1).pdf", "33.116", Some((17, 0, 0))),
            ("33116-h00.pdf", "33.116", Some((17, 0, 0))),
            ("notes.txt", "", None),
            ("README", "", None),
        ];
        let mut sorted = entries.to_vec();
        sorted.sort_by_key(|(filename, doc_key, tuple)| entry_sort_key(doc_key, *tuple, filename));
        let filenames: Vec<&str> = sorted.iter().map(|(filename, _, _)| *filename).collect();
        assert_eq!(
            filenames,
            [
                "33116-h00.pdf",
                "33116-h00 (1).pdf",
                "33129-1-k10.pdf",
                "33129-1-010.pdf",
                "33328-i00.pdf",
                "33328-h10.pdf",
                "33328-h00.pdf",
                "README",
                "notes.txt",
            ]
        );
    }
}
