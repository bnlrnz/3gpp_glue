//! Tolerant 3GPP title catalog model, series-page HTML parser, merge-safe
//! update/check orchestration and the packaged seed catalog.
//!
//! The catalog JSON remains the title source of truth for Specs. Loading is
//! deliberately tolerant: legacy catalogs may contain bare-string entries,
//! objects with extra fields or non-object values. Like the legacy
//! `build_entries`, only `type` and `title` are consumed from entry objects on
//! load (bare strings become titles); `number`/`series` are populated by the
//! series-page parser and written out for new entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::filename::{archive_format, parse_spec_filename};

/// One catalog entry. Serialized field names follow the legacy JSON shape
/// (`type`, `number`, `title`, `series`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CatalogEntry {
    #[serde(rename = "type")]
    pub doc_type: String,
    pub number: String,
    pub title: String,
    pub series: String,
}

impl CatalogEntry {
    /// Construct an entry with all four legacy fields.
    pub fn new(
        doc_type: impl Into<String>,
        number: impl Into<String>,
        title: impl Into<String>,
        series: impl Into<String>,
    ) -> Self {
        Self {
            doc_type: doc_type.into(),
            number: number.into(),
            title: title.into(),
            series: series.into(),
        }
    }

    /// Parse one catalog value tolerantly per the legacy loader.
    ///
    /// - a JSON string is a title (all other fields empty);
    /// - an object consumes only `title` and `type` (missing/null becomes `""`);
    /// - any other JSON value becomes an empty entry.
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::String(title) => Self {
                title: title.clone(),
                ..Self::default()
            },
            Value::Object(map) => Self {
                doc_type: legacy_text_field(map, "type"),
                number: String::new(),
                title: legacy_text_field(map, "title"),
                series: String::new(),
            },
            _ => Self::default(),
        }
    }
}

impl<'de> Deserialize<'de> for CatalogEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_value(&value))
    }
}

/// Legacy `str(metadata.get(key) or "").strip()` approximation for the two
/// fields the catalog consumer actually reads. Missing, null, false and zero
/// are empty; truthy scalars are stringified.
fn legacy_text_field(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => {
            if value.as_f64() == Some(0.0) {
                String::new()
            } else {
                value.to_string()
            }
        }
        Some(Value::Bool(true)) => "True".to_owned(),
        _ => String::new(),
    }
}

fn coerce_catalog_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

/// Errors from parsing catalog JSON.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CatalogError {
    #[error("cannot parse metadata catalog JSON: {0}")]
    Json(String),

    #[error("metadata catalog is not a JSON object")]
    NotObject,

    #[error("metadata catalog has no 'specs' object")]
    SpecsNotObject,
}

/// Title catalog source of truth. `specs` is sorted by key for deterministic
/// serialization; unknown top-level fields are ignored on load.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Catalog {
    pub generated_at: Option<String>,
    pub source: Option<String>,
    pub series: Vec<String>,
    pub specs: BTreeMap<String, CatalogEntry>,
}

/// Tolerant load result. On a missing file the catalog is empty and
/// `existed` is false. On a malformed or unreadable existing file the catalog
/// is empty plus a non-empty `error`; callers retain their previous catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogLoad {
    pub catalog: Catalog,
    pub generated_at: Option<String>,
    pub source: Option<String>,
    pub count: usize,
    pub error: Option<String>,
    pub existed: bool,
}

impl CatalogLoad {
    fn from_catalog(catalog: Catalog, existed: bool, error: Option<String>) -> Self {
        Self {
            generated_at: catalog.generated_at.clone(),
            source: catalog.source.clone(),
            count: catalog.specs.len(),
            catalog,
            error,
            existed,
        }
    }

    /// True when the file was absent or parsed without error.
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }
}

impl Catalog {
    /// Empty catalog with no metadata.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Number of title entries.
    pub fn count(&self) -> usize {
        self.specs.len()
    }

    /// Parse catalog JSON tolerantly.
    ///
    /// The top level must be an object. A missing `specs` field is treated as
    /// an empty object; a non-object `specs` value is an error. Missing
    /// `generated_at`/`source` become `None`, and a missing/non-array `series`
    /// becomes empty (scalar array members are coerced to strings). Unknown
    /// top-level fields are ignored.
    pub fn from_json_str(input: &str) -> Result<Self, CatalogError> {
        let value: Value =
            serde_json::from_str(input).map_err(|error| CatalogError::Json(error.to_string()))?;
        let Value::Object(data) = value else {
            return Err(CatalogError::NotObject);
        };

        let specs = match data.get("specs") {
            None => BTreeMap::new(),
            Some(Value::Object(specs)) => specs
                .iter()
                .map(|(key, value)| (key.clone(), CatalogEntry::from_value(value)))
                .collect(),
            Some(_) => return Err(CatalogError::SpecsNotObject),
        };

        let generated_at = data
            .get("generated_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let source = data
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let series = match data.get("series") {
            Some(Value::Array(values)) => values
                .iter()
                .filter_map(coerce_catalog_string)
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };

        Ok(Self {
            generated_at,
            source,
            series,
            specs,
        })
    }

    /// Load a catalog file without panicking or failing hard.
    pub fn load_tolerant(path: impl AsRef<Path>) -> CatalogLoad {
        let path = path.as_ref();
        match fs::metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return CatalogLoad::from_catalog(Self::empty(), false, None);
            }
            Err(error) => {
                return CatalogLoad::from_catalog(
                    Self::empty(),
                    true,
                    Some(format!(
                        "cannot read metadata catalog {}: {error}",
                        path.display()
                    )),
                );
            }
            Ok(metadata) if metadata.is_dir() => {
                return CatalogLoad::from_catalog(
                    Self::empty(),
                    true,
                    Some(format!(
                        "cannot read metadata catalog {}: is a directory",
                        path.display()
                    )),
                );
            }
            Ok(_) => {}
        }

        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                return CatalogLoad::from_catalog(
                    Self::empty(),
                    true,
                    Some(format!(
                        "cannot read metadata catalog {}: {error}",
                        path.display()
                    )),
                );
            }
        };

        match Self::from_json_str(&text) {
            Ok(catalog) => CatalogLoad::from_catalog(catalog, true, None),
            Err(error) => {
                let message = match &error {
                    CatalogError::NotObject => {
                        format!("metadata catalog {} is not a JSON object", path.display())
                    }
                    CatalogError::SpecsNotObject => {
                        format!("metadata catalog {} has no 'specs' object", path.display())
                    }
                    CatalogError::Json(detail) => {
                        format!("cannot read metadata catalog {}: {detail}", path.display())
                    }
                };
                CatalogLoad::from_catalog(Self::empty(), true, Some(message))
            }
        }
    }

    /// Deterministic pretty JSON: two-space indent, sorted `specs` keys,
    /// fixed top-level field order, non-ASCII characters preserved, trailing
    /// newline.
    pub fn to_json_string(&self) -> String {
        let mut output =
            serde_json::to_string_pretty(self).expect("catalog serialization cannot fail");
        output.push('\n');
        output
    }

    /// Atomically write the catalog, creating missing parent directories.
    pub fn write_to(&self, path: impl AsRef<Path>) -> Result<(), glue_core::FsError> {
        glue_core::fs::atomic_write_create_parents(path, self.to_json_string().as_bytes())
    }

    /// Trimmed non-empty title for a document key, if any.
    pub fn title_for(&self, doc_key: &str) -> Option<&str> {
        self.specs
            .get(doc_key)
            .map(|entry| entry.title.as_str())
            .filter(|title| !title.trim().is_empty())
    }

    /// Display fallback: title, then filename, then document key.
    pub fn display_title(&self, doc_key: &str, filename: &str) -> String {
        if let Some(title) = self.title_for(doc_key) {
            return title.to_owned();
        }
        if !filename.is_empty() {
            return filename.to_owned();
        }
        doc_key.to_owned()
    }

    /// Parse the packaged public 3GPP-derived seed catalog.
    pub fn packaged_seed() -> Result<Self, CatalogError> {
        Self::from_json_str(include_str!("../data/spec_titles.json"))
    }
}

/// Free-function form of [`Catalog::display_title`].
pub fn display_title(catalog: &Catalog, doc_key: &str, filename: &str) -> String {
    catalog.display_title(doc_key, filename)
}

/// Free-function form of [`Catalog::packaged_seed`].
pub fn packaged_seed() -> Result<Catalog, CatalogError> {
    Catalog::packaged_seed()
}

static ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<tr[^>]*>.*?<td[^>]*>\s*(TS|TR)\s*<a[^>]*>\s*([^<]+?)\s*</a>.*?</td>\s*<td[^>]*>(.*?)</td>",
    )
    .expect("series page row regex is valid")
});

static TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").expect("HTML tag regex is valid"));

static WHITESPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("whitespace regex is valid"));

fn clean_html(value: &str) -> String {
    let without_tags = TAG_RE.replace_all(value, " ");
    let unescaped = html_unescape(without_tags.as_ref());
    WHITESPACE_RE.replace_all(&unescaped, " ").trim().to_owned()
}

fn html_unescape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        if let Some(semicolon) = after.find(';') {
            let entity = &after[..semicolon];
            if let Some(decoded) = decode_entity(entity) {
                output.push(decoded);
                rest = &after[semicolon + 1..];
                continue;
            }
        }
        output.push('&');
        rest = after;
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<char> {
    if entity.is_empty() {
        return None;
    }
    if let Some(number) = entity.strip_prefix('#') {
        let code = if let Some(hex) = number
            .strip_prefix('x')
            .or_else(|| number.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            number.parse::<u32>().ok()?
        };
        return char::from_u32(code);
    }

    let decoded = match entity {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "copy" | "COPY" => '\u{00A9}',
        "reg" | "REG" => '\u{00AE}',
        "trade" => '\u{2122}',
        "deg" => '\u{00B0}',
        "plusmn" => '\u{00B1}',
        "times" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "micro" => '\u{00B5}',
        "middot" => '\u{00B7}',
        "bull" => '\u{2022}',
        "hellip" => '\u{2026}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "laquo" => '\u{00AB}',
        "raquo" => '\u{00BB}',
        "euro" => '\u{20AC}',
        "pound" => '\u{00A3}',
        "yen" => '\u{00A5}',
        "cent" => '\u{00A2}',
        "sect" => '\u{00A7}',
        "para" => '\u{00B6}',
        "larr" => '\u{2190}',
        "uarr" => '\u{2191}',
        "rarr" => '\u{2192}',
        "darr" => '\u{2193}',
        "harr" => '\u{2194}',
        "alpha" => '\u{03B1}',
        "beta" => '\u{03B2}',
        "gamma" => '\u{03B3}',
        "delta" => '\u{03B4}',
        "mu" => '\u{03BC}',
        "pi" => '\u{03C0}',
        "sigma" => '\u{03C3}',
        "omega" => '\u{03C9}',
        "szlig" => '\u{00DF}',
        "auml" => '\u{00E4}',
        "ouml" => '\u{00F6}',
        "uuml" => '\u{00FC}',
        "Auml" => '\u{00C4}',
        "Ouml" => '\u{00D6}',
        "Uuml" => '\u{00DC}',
        "eacute" => '\u{00E9}',
        "egrave" => '\u{00E8}',
        "ccedil" => '\u{00E7}',
        "ntilde" => '\u{00F1}',
        "sup2" => '\u{00B2}',
        "sup3" => '\u{00B3}',
        "frac12" => '\u{00BD}',
        "frac14" => '\u{00BC}',
        _ => return None,
    };
    Some(decoded)
}

/// Parse a 3GPP series index page into entries keyed by cleaned document
/// number.
///
/// Matches the legacy updater's table-row shape: a first cell starting with
/// `TS`/`TR` and an anchor containing the number, followed by a title cell.
/// Tags are stripped, common HTML entities decoded, whitespace collapsed.
/// Rows without a number or title are skipped. The series comes from the
/// number prefix before `.`; a number without a dot uses `series_hint`.
pub fn parse_series_page(html: &str, series_hint: Option<&str>) -> BTreeMap<String, CatalogEntry> {
    let mut specs = BTreeMap::new();
    for captures in ROW_RE.captures_iter(html) {
        let (Some(doc_type), Some(number), Some(title)) =
            (captures.get(1), captures.get(2), captures.get(3))
        else {
            continue;
        };
        let doc_type = doc_type.as_str().to_ascii_uppercase();
        let number = clean_html(number.as_str());
        let title = clean_html(title.as_str());
        if number.is_empty() || title.is_empty() {
            continue;
        }
        let series = match number.split_once('.') {
            Some((prefix, _)) => prefix.to_owned(),
            None => series_hint.unwrap_or("").to_owned(),
        };
        specs.insert(
            number.clone(),
            CatalogEntry {
                doc_type,
                number,
                title,
                series,
            },
        );
    }
    specs
}

/// Legacy no-hint wrapper around [`parse_series_page`].
pub fn parse_titles(page: &str) -> BTreeMap<String, CatalogEntry> {
    parse_series_page(page, None)
}

/// Merge fetched series entries into an existing catalog exactly like the
/// legacy updater: fetched entries replace colliding keys, all other existing
/// entries are retained, and series is the sorted union of existing and
/// successfully fetched series.
pub fn merge_series_update(
    existing: &Catalog,
    fetched: &BTreeMap<String, CatalogEntry>,
    series_fetched: &[String],
    source_base: &str,
    generated_at: String,
) -> Catalog {
    let mut specs = existing.specs.clone();
    for (number, entry) in fetched {
        specs.insert(number.clone(), entry.clone());
    }
    let mut series = BTreeSet::new();
    series.extend(existing.series.iter().cloned());
    series.extend(series_fetched.iter().cloned());

    Catalog {
        generated_at: Some(generated_at),
        source: Some(source_base.to_owned()),
        series: series.into_iter().collect(),
        specs,
    }
}

/// Merge the packaged seed catalog into an on-disk catalog (Nix preStart
/// semantics): existing entries win over packaged ones, packaged fills
/// missing keys, series is the sorted union, and the lexicographically newer
/// `generated_at` string wins. Existing `source` stays as-is like the jq
/// merge; `None` returns the packaged catalog unchanged.
pub fn merge_packaged_seed(packaged: &Catalog, existing: Option<&Catalog>) -> Catalog {
    let Some(existing) = existing else {
        return packaged.clone();
    };

    let mut specs = packaged.specs.clone();
    for (key, entry) in &existing.specs {
        specs.insert(key.clone(), entry.clone());
    }

    let mut series = BTreeSet::new();
    series.extend(packaged.series.iter().cloned());
    series.extend(existing.series.iter().cloned());

    let packaged_generated_at = packaged.generated_at.as_deref().unwrap_or("");
    let existing_generated_at = existing.generated_at.as_deref().unwrap_or("");
    let generated_at = if packaged_generated_at > existing_generated_at {
        packaged.generated_at.clone()
    } else {
        existing.generated_at.clone()
    };

    Catalog {
        generated_at,
        source: existing.source.clone(),
        series: series.into_iter().collect(),
        specs,
    }
}

/// Series refreshed by `--all-series` (21 through 38 inclusive).
pub const ALL_SERIES: &[&str] = &[
    "21", "22", "23", "24", "25", "26", "27", "28", "29", "30", "31", "32", "33", "34", "35", "36",
    "37", "38",
];

static DOCUMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{2}\.[0-9A-Za-z]+(-[0-9A-Za-z]+)*$").expect("document number regex is valid")
});

/// Errors from validating catalog update selectors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SelectionError {
    #[error("invalid series: {0}")]
    InvalidSeries(String),

    #[error("invalid document number(s): {0}")]
    InvalidDocuments(String),

    #[error("no PDFs found in --static and no --series/--all-series/--documents given")]
    NoSeries,

    #[error("cannot read static directory {path}: {message}")]
    StaticDir { path: PathBuf, message: String },

    #[error("no static directory configured for --check")]
    CheckStaticDirMissing,
}

/// Alias kept for callers that prefer the explicit catalog prefix.
pub type CatalogSelectionError = SelectionError;

/// Parse and validate a comma-separated document-number list the way the
/// legacy updater does: trim, uppercase letter suffixes, validate against the
/// legacy document pattern, deduplicate and sort.
pub fn parse_documents(value: &str) -> Result<Vec<String>, SelectionError> {
    let numbers: Vec<String> = value
        .split(',')
        .map(|part| part.trim().to_uppercase())
        .filter(|part| !part.is_empty())
        .collect();
    let invalid: Vec<&str> = numbers
        .iter()
        .filter(|number| !DOCUMENT_RE.is_match(number))
        .map(String::as_str)
        .collect();
    if !invalid.is_empty() {
        return Err(SelectionError::InvalidDocuments(invalid.join(", ")));
    }
    Ok(numbers
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// Parse and validate a comma-separated series list: non-empty ASCII digit
/// tokens only, deduplicated and sorted.
pub fn parse_series(value: &str) -> Result<Vec<String>, SelectionError> {
    let tokens: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    let invalid: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|token| !token.bytes().all(|byte| byte.is_ascii_digit()))
        .collect();
    if !invalid.is_empty() {
        return Err(SelectionError::InvalidSeries(invalid.join(", ")));
    }
    Ok(tokens
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// Detect series from top-level supported archive files in `static_dir`.
/// Unparsed names and unsupported suffixes are ignored. Returns an empty list
/// when the directory contains no parseable archive files.
pub fn detect_series(static_dir: &Path) -> Result<Vec<String>, SelectionError> {
    let entries = fs::read_dir(static_dir).map_err(|error| SelectionError::StaticDir {
        path: static_dir.to_path_buf(),
        message: error.to_string(),
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| SelectionError::StaticDir {
            path: static_dir.to_path_buf(),
            message: error.to_string(),
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    let mut series = BTreeSet::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if archive_format(filename).is_none() {
            continue;
        }
        if let Some(parsed) = parse_spec_filename(filename) {
            if !parsed.series().is_empty() {
                series.insert(parsed.series().to_owned());
            }
        }
    }
    Ok(series.into_iter().collect())
}

/// Report sorted unique document keys present in `static_dir` archive files
/// that have no entry in the catalog. Unparsed files and files whose parsed
/// doc key is empty are ignored.
pub fn check_catalog(catalog: &Catalog, static_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(static_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();

    let mut missing = BTreeSet::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if archive_format(filename).is_none() {
            continue;
        }
        if let Some(parsed) = parse_spec_filename(filename) {
            let doc_key = parsed.doc_key();
            if !doc_key.is_empty() && !catalog.specs.contains_key(doc_key) {
                missing.insert(doc_key.to_owned());
            }
        }
    }
    missing.into_iter().collect()
}

/// Selectors for a catalog refresh/check (mirrors the legacy updater CLI).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogUpdateSelection {
    pub series: Vec<String>,
    pub documents: Vec<String>,
    pub all_series: bool,
    pub check: bool,
    pub static_dir: Option<PathBuf>,
}

impl CatalogUpdateSelection {
    /// Empty selection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build and validate a selection from CLI-like comma-separated values.
    pub fn from_cli(
        series: Option<&str>,
        documents: Option<&str>,
        all_series: bool,
        check: bool,
        static_dir: Option<PathBuf>,
    ) -> Result<Self, SelectionError> {
        let series = match series {
            Some(value) => parse_series(value)?,
            None => Vec::new(),
        };
        let documents = match documents {
            Some(value) => parse_documents(value)?,
            None => Vec::new(),
        };
        Ok(Self {
            series,
            documents,
            all_series,
            check,
            static_dir,
        })
    }

    /// Validate and normalize the requested document list (uppercase,
    /// deduplicated, sorted).
    pub fn resolved_documents(&self) -> Result<Vec<String>, SelectionError> {
        parse_documents(&self.documents.join(","))
    }

    /// Resolve the series list to fetch:
    ///
    /// - `all_series` always returns [`ALL_SERIES`] (21..=38), overriding other
    ///   selectors;
    /// - explicit series plus the series prefixes of requested documents;
    /// - otherwise detect series from `static_dir`, erroring when nothing is
    ///   found or no static directory is configured.
    pub fn resolve_series(&self) -> Result<Vec<String>, SelectionError> {
        let documents = self.resolved_documents()?;
        if self.all_series {
            return Ok(ALL_SERIES
                .iter()
                .map(|series| (*series).to_owned())
                .collect());
        }

        let explicit_series = parse_series(&self.series.join(","))?;
        if !explicit_series.is_empty() || !documents.is_empty() {
            let mut chosen: BTreeSet<String> = explicit_series.into_iter().collect();
            for document in &documents {
                if let Some((series, _)) = document.split_once('.') {
                    chosen.insert(series.to_owned());
                }
            }
            return Ok(chosen.into_iter().collect());
        }

        let Some(static_dir) = self.static_dir.as_deref() else {
            return Err(SelectionError::NoSeries);
        };
        let detected = detect_series(static_dir)?;
        if detected.is_empty() {
            return Err(SelectionError::NoSeries);
        }
        Ok(detected)
    }
}

/// Result of a fetch-driven catalog update/check run. Callers write
/// `catalog` when `wrote_catalog` is true and use `exit_code` (or
/// `success()`) for process exit semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub catalog: Catalog,
    pub fetched_series: Vec<String>,
    pub failed_series: Vec<String>,
    pub warnings: Vec<String>,
    pub missing_requested: Vec<String>,
    pub check_missing: Vec<String>,
    pub wrote_catalog: bool,
    /// Legacy-compatible exit code: 0 success, 1 refresh/check failure, 2
    /// selector validation error.
    pub exit_code: i32,
    pub error: Option<String>,
}

impl UpdateOutcome {
    /// True for exit code 0.
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    /// Alias for [`UpdateOutcome::success`].
    pub fn is_success(&self) -> bool {
        self.success()
    }

    /// True when the caller should write the resulting catalog.
    pub fn should_write(&self) -> bool {
        self.wrote_catalog
    }

    /// Legacy exit code.
    pub fn exit_status(&self) -> i32 {
        self.exit_code
    }
}

fn selection_failure(existing: &Catalog, error: SelectionError) -> UpdateOutcome {
    let message = error.to_string();
    UpdateOutcome {
        catalog: existing.clone(),
        fetched_series: Vec::new(),
        failed_series: Vec::new(),
        warnings: vec![message.clone()],
        missing_requested: Vec::new(),
        check_missing: Vec::new(),
        wrote_catalog: false,
        exit_code: 2,
        error: Some(message),
    }
}

/// Run a fetch-driven catalog refresh with injectable network source and
/// timestamp. Matches the legacy updater's flow and exit semantics: failed or
/// empty series pages warn and continue; partial success exits 0 unless
/// `--check` finds missing documents or requested documents stay missing; all
/// failures still rewrite an existing catalog but exit 1; no fetched metadata
/// and an empty catalog exits 1 without writing.
pub fn update_catalog<F>(
    existing: &Catalog,
    selection: &CatalogUpdateSelection,
    mut fetch_series: F,
    source_base: &str,
    now: impl Into<String>,
) -> UpdateOutcome
where
    F: FnMut(&str) -> Result<String, String>,
{
    let documents = match selection.resolved_documents() {
        Ok(documents) => documents,
        Err(error) => return selection_failure(existing, error),
    };
    let series_list = match selection.resolve_series() {
        Ok(series) => series,
        Err(error) => return selection_failure(existing, error),
    };
    if selection.check && selection.static_dir.is_none() {
        return selection_failure(existing, SelectionError::CheckStaticDirMissing);
    }

    let mut fetched_entries = BTreeMap::new();
    let mut fetched_series = Vec::new();
    let mut failed_series = Vec::new();
    let mut warnings = Vec::new();

    for series in &series_list {
        match fetch_series(series) {
            Err(error) => {
                warnings.push(format!("warning: could not fetch series {series}: {error}"));
                failed_series.push(series.clone());
            }
            Ok(page) => {
                let parsed = parse_series_page(&page, Some(series));
                if parsed.is_empty() {
                    warnings.push(format!("warning: no titles found for series {series}"));
                    failed_series.push(series.clone());
                } else {
                    fetched_entries.extend(parsed);
                    fetched_series.push(series.clone());
                }
            }
        }
    }

    if fetched_series.is_empty() && existing.specs.is_empty() {
        warnings.push("no metadata could be fetched".to_owned());
        return UpdateOutcome {
            catalog: existing.clone(),
            fetched_series,
            failed_series,
            warnings,
            missing_requested: Vec::new(),
            check_missing: Vec::new(),
            wrote_catalog: false,
            exit_code: 1,
            error: None,
        };
    }

    let catalog = merge_series_update(
        existing,
        &fetched_entries,
        &fetched_series,
        source_base,
        now.into(),
    );
    let missing_requested: Vec<String> = documents
        .iter()
        .filter(|document| !catalog.specs.contains_key(document.as_str()))
        .cloned()
        .collect();
    let check_missing = if selection.check {
        selection
            .static_dir
            .as_deref()
            .map(|static_dir| check_catalog(&catalog, static_dir))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut exit_code = 0;
    if !check_missing.is_empty() {
        exit_code = 1;
    }
    if !missing_requested.is_empty() {
        exit_code = 1;
    }
    if !failed_series.is_empty() && fetched_series.is_empty() {
        exit_code = 1;
    }

    UpdateOutcome {
        catalog,
        fetched_series,
        failed_series,
        warnings,
        missing_requested,
        check_missing,
        wrote_catalog: true,
        exit_code,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn entry(doc_type: &str, number: &str, title: &str, series: &str) -> CatalogEntry {
        CatalogEntry {
            doc_type: doc_type.to_owned(),
            number: number.to_owned(),
            title: title.to_owned(),
            series: series.to_owned(),
        }
    }

    fn catalog_with(entries: &[(&str, CatalogEntry)]) -> Catalog {
        let mut catalog = Catalog::empty();
        for (key, value) in entries {
            catalog.specs.insert((*key).to_owned(), value.clone());
        }
        catalog
    }

    const SERIES_33_PAGE: &str = r#"
    <table>
      <tr><td>TS <a href="/dynareport/33117.htm">33.117</a></td>
          <td>Catalogue of general security assurance requirements</td></tr>
      <tr><td>TR <a href="/dynareport/33858.htm">33.858</a></td>
          <td>Study on security aspects of enhanced support of Non-Public Networks</td></tr>
    </table>
    "#;

    #[test]
    fn catalog_entry_deserializes_tolerantly() {
        let catalog = Catalog::from_json_str(
            r#"{
              "generated_at": "2026-01-01T00:00:00+00:00",
              "source": "test",
              "series": ["33", 28, null, true],
              "ignored_top_level": {"anything": 1},
              "specs": {
                "33.001": "Bare title",
                "33.002": {"type": "TR", "number": "33.002", "title": "Object title", "series": "33", "extra": true},
                "33.003": {"type": 7},
                "33.004": null,
                "33.005": ["not", "an", "entry"],
                "33.006": {"title": "  padded  "}
              }
            }"#,
        )
        .expect("tolerant catalog parses");

        assert_eq!(
            catalog.generated_at.as_deref(),
            Some("2026-01-01T00:00:00+00:00")
        );
        assert_eq!(catalog.source.as_deref(), Some("test"));
        assert_eq!(catalog.series, vec!["33", "28", "true"]);

        let bare = catalog.specs.get("33.001").unwrap();
        assert_eq!(bare.title, "Bare title");
        assert_eq!(bare.doc_type, "");
        assert_eq!(bare.number, "");
        assert_eq!(bare.series, "");

        let object = catalog.specs.get("33.002").unwrap();
        assert_eq!(object.doc_type, "TR");
        assert_eq!(object.title, "Object title");
        // Legacy object consumption only reads type/title.
        assert_eq!(object.number, "");
        assert_eq!(object.series, "");

        assert_eq!(catalog.specs["33.003"].doc_type, "7");
        assert_eq!(catalog.specs["33.003"].title, "");
        assert_eq!(catalog.specs["33.004"], CatalogEntry::default());
        assert_eq!(catalog.specs["33.005"], CatalogEntry::default());
        assert_eq!(catalog.specs["33.006"].title, "  padded  ");

        let from_serde: CatalogEntry =
            serde_json::from_str(r#"{"type": "TS", "title": "Serde"}"#).unwrap();
        assert_eq!(from_serde.doc_type, "TS");
        assert_eq!(from_serde.title, "Serde");
        let from_string: CatalogEntry = serde_json::from_str(r#""String entry""#).unwrap();
        assert_eq!(from_string.title, "String entry");
    }

    #[test]
    fn catalog_json_validation_errors_and_defaults() {
        let missing_specs = Catalog::from_json_str(r#"{"generated_at": "t"}"#).unwrap();
        assert!(missing_specs.specs.is_empty());
        assert_eq!(missing_specs.generated_at.as_deref(), Some("t"));
        assert_eq!(missing_specs.source, None);
        assert!(missing_specs.series.is_empty());

        assert_eq!(
            Catalog::from_json_str("not json"),
            Err(CatalogError::Json(
                serde_json::from_str::<Value>("not json")
                    .unwrap_err()
                    .to_string()
            ))
        );
        assert_eq!(Catalog::from_json_str("[]"), Err(CatalogError::NotObject));
        assert_eq!(
            Catalog::from_json_str(r#"{"specs": []}"#),
            Err(CatalogError::SpecsNotObject)
        );
        assert_eq!(
            Catalog::from_json_str(r#"{"specs": null}"#),
            Err(CatalogError::SpecsNotObject)
        );
    }

    #[test]
    fn load_tolerant_handles_missing_valid_and_malformed_files() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let load = Catalog::load_tolerant(&missing);
        assert!(!load.existed);
        assert!(load.error.is_none());
        assert!(load.catalog.specs.is_empty());
        assert_eq!(load.count, 0);
        assert_eq!(load.generated_at, None);
        assert_eq!(load.source, None);
        assert!(load.is_ok());

        let valid = dir.path().join("valid.json");
        fs::write(
            &valid,
            r#"{"generated_at":"g","source":"s","series":["33"],"specs":{"33.328":{"type":"TS","title":"Valid"}}}"#,
        )
        .unwrap();
        let load = Catalog::load_tolerant(&valid);
        assert!(load.existed);
        assert!(load.error.is_none());
        assert_eq!(load.count, 1);
        assert_eq!(load.generated_at.as_deref(), Some("g"));
        assert_eq!(load.source.as_deref(), Some("s"));
        assert_eq!(load.catalog.title_for("33.328"), Some("Valid"));

        let malformed = dir.path().join("malformed.json");
        fs::write(&malformed, "{broken").unwrap();
        let load = Catalog::load_tolerant(&malformed);
        assert!(load.existed);
        assert!(load.catalog.specs.is_empty());
        let error = load.error.expect("malformed error");
        assert!(error.contains("cannot read metadata catalog"));
        assert!(error.contains("malformed.json"));

        let bad_specs = dir.path().join("bad_specs.json");
        fs::write(&bad_specs, r#"{"specs": 4}"#).unwrap();
        let load = Catalog::load_tolerant(&bad_specs);
        assert!(load.existed);
        assert!(load
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("'specs'"));

        let not_object = dir.path().join("array.json");
        fs::write(&not_object, "[]").unwrap();
        let load = Catalog::load_tolerant(&not_object);
        assert!(load
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("JSON object"));

        let load = Catalog::load_tolerant(dir.path());
        assert!(load.existed);
        assert!(load.error.is_some());
    }

    #[test]
    fn writer_is_deterministic_sorted_pretty_and_roundtrips() {
        let mut catalog = Catalog {
            generated_at: Some("2026-01-02T00:00:00+00:00".to_owned()),
            source: Some("test-source".to_owned()),
            series: vec!["24".to_owned(), "33".to_owned()],
            specs: BTreeMap::new(),
        };
        catalog.specs.insert(
            "33.328".to_owned(),
            entry("TS", "", "IP Multimedia – café", ""),
        );
        catalog
            .specs
            .insert("24.501".to_owned(), entry("TS", "", "Mobility", ""));

        let text = catalog.to_json_string();
        assert!(text.ends_with("}\n"));
        assert!(text.contains("  \"specs\": {"));
        assert!(text.contains("– café"));
        assert!(!text.contains("\\u"));
        let first = text.find("\"24.501\"").unwrap();
        let second = text.find("\"33.328\"").unwrap();
        assert!(first < second);
        assert_eq!(text, catalog.to_json_string());

        let reloaded = Catalog::from_json_str(&text).unwrap();
        assert_eq!(reloaded, catalog);
        assert_eq!(reloaded.to_json_string(), text);

        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("spec_titles.json");
        catalog.write_to(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|item| item.path() != path)
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn title_lookup_and_display_fallback() {
        let catalog = catalog_with(&[
            ("33.328", entry("TS", "33.328", "IMS security", "33")),
            ("33.999", entry("TR", "33.999", "   ", "33")),
        ]);
        assert_eq!(catalog.title_for("33.328"), Some("IMS security"));
        assert_eq!(catalog.title_for("33.999"), None);
        assert_eq!(catalog.title_for("38.133"), None);
        assert_eq!(
            catalog.display_title("33.328", "33328-h10.pdf"),
            "IMS security"
        );
        assert_eq!(
            catalog.display_title("33.999", "33999-h00.pdf"),
            "33999-h00.pdf"
        );
        assert_eq!(catalog.display_title("38.133", ""), "38.133");
        assert_eq!(
            display_title(&catalog, "33.328", "33328-h10.pdf"),
            "IMS security"
        );
    }

    #[test]
    fn series_page_parser_matches_legacy_and_handles_entities_whitespace() {
        let page = r#"
        <table>
          <tr class="odd">
            <td width="100">TS <a href="/dynareport/33328.htm">33.328</a></td>
            <td width="500">IP Multimedia Subsystem (IMS) media plane security</td>
            <td width="160">&nbsp;</td>
          </tr>
          <tr class="even">
            <td width="100">TR <a href="/dynareport/33853.htm">33.853</a></td>
            <td width="500">Study on &amp; test</td>
            <td width="160">&nbsp;</td>
          </tr>
          <tr><td>ts <a href="/x">33.900</a></td>
              <td>
                <b>Nested</b> &amp;
                <i>italic</i>&nbsp;&#8211;&#x20AC; &bogus;
              </td>
              <td>ignored extra cell</td></tr>
          <tr><td>TS 33.999</td><td>No anchor</td></tr>
          <tr><td>TR <a href="/x">33.901</a></td><td>   &nbsp; </td></tr>
          <tr><td>TR <a href="/x">bare-number</a></td><td>Hinted series</td></tr>
        </table>
        "#;
        let parsed = parse_series_page(page, Some("33"));
        assert_eq!(parsed.len(), 4);

        let first = &parsed["33.328"];
        assert_eq!(first.doc_type, "TS");
        assert_eq!(first.number, "33.328");
        assert_eq!(
            first.title,
            "IP Multimedia Subsystem (IMS) media plane security"
        );
        assert_eq!(first.series, "33");

        assert_eq!(parsed["33.853"].doc_type, "TR");
        assert_eq!(parsed["33.853"].title, "Study on & test");

        let nested = &parsed["33.900"];
        assert_eq!(nested.doc_type, "TS");
        assert_eq!(nested.title, "Nested & italic –€ &bogus;");
        assert_eq!(nested.series, "33");

        assert!(!parsed.contains_key("33.901"));
        assert_eq!(parsed["bare-number"].series, "33");
        let unhinted = parse_series_page(
            r#"<tr><td>TS <a>99.001</a></td><td>Dot prefix wins</td></tr>
               <tr><td>TR <a>nodot</a></td><td>No hint</td></tr>"#,
            None,
        );
        assert_eq!(unhinted["99.001"].series, "99");
        assert_eq!(unhinted["nodot"].series, "");
        assert_eq!(parse_titles(SERIES_33_PAGE).len(), 2);
    }

    #[test]
    fn series_page_parser_overwrites_duplicate_numbers_in_order() {
        let page = r#"
          <tr><td>TS <a>33.001</a></td><td>First</td></tr>
          <tr><td>TR <a>33.001</a></td><td>Second</td></tr>
        "#;
        let parsed = parse_series_page(page, None);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["33.001"].title, "Second");
        assert_eq!(parsed["33.001"].doc_type, "TR");
    }

    #[test]
    fn merge_series_update_retains_existing_entries_and_unions_series() {
        let existing = Catalog {
            generated_at: Some("old".to_owned()),
            source: Some("old-source".to_owned()),
            series: vec!["38".to_owned(), "24".to_owned(), "33".to_owned()],
            specs: BTreeMap::from([
                (
                    "33.117".to_owned(),
                    entry("TS", "33.117", "Old title", "33"),
                ),
                (
                    "33.999".to_owned(),
                    entry("TR", "33.999", "Absent from page", "33"),
                ),
                (
                    "24.501".to_owned(),
                    entry("TS", "24.501", "Unfetched series", "24"),
                ),
            ]),
        };
        let fetched = BTreeMap::from([
            (
                "33.117".to_owned(),
                entry("TS", "33.117", "New title", "33"),
            ),
            (
                "33.858".to_owned(),
                entry("TR", "33.858", "New document", "33"),
            ),
        ]);

        let merged = merge_series_update(
            &existing,
            &fetched,
            &["33".to_owned(), "29".to_owned()],
            "https://example.test/{series}",
            "2026-02-01T00:00:00+00:00".to_owned(),
        );

        assert_eq!(
            merged.generated_at.as_deref(),
            Some("2026-02-01T00:00:00+00:00")
        );
        assert_eq!(
            merged.source.as_deref(),
            Some("https://example.test/{series}")
        );
        assert_eq!(merged.series, vec!["24", "29", "33", "38"]);
        assert_eq!(merged.specs.len(), 4);
        assert_eq!(merged.specs["33.117"].title, "New title");
        assert_eq!(merged.specs["33.858"].series, "33");
        assert_eq!(merged.specs["33.999"].title, "Absent from page");
        assert_eq!(merged.specs["24.501"].title, "Unfetched series");
    }

    #[test]
    fn merge_packaged_seed_fills_gaps_and_keeps_existing_precedence() {
        let packaged = Catalog {
            generated_at: Some("2026-12-11T15:22:28+00:00".to_owned()),
            source: Some("packaged-source".to_owned()),
            series: vec!["33".to_owned(), "24".to_owned()],
            specs: BTreeMap::from([
                ("33.328".to_owned(), entry("TS", "", "Packaged title", "")),
                ("24.501".to_owned(), entry("TS", "", "Packaged only", "")),
            ]),
        };
        let existing = Catalog {
            generated_at: Some("2026-10-01T00:00:00+00:00".to_owned()),
            source: Some("existing-source".to_owned()),
            series: vec!["38".to_owned(), "33".to_owned()],
            specs: BTreeMap::from([
                ("33.328".to_owned(), entry("TS", "", "Existing title", "")),
                ("38.133".to_owned(), entry("TS", "", "Existing only", "")),
            ]),
        };

        let merged = merge_packaged_seed(&packaged, Some(&existing));
        assert_eq!(merged.specs["33.328"].title, "Existing title");
        assert_eq!(merged.specs["24.501"].title, "Packaged only");
        assert_eq!(merged.specs["38.133"].title, "Existing only");
        assert_eq!(merged.series, vec!["24", "33", "38"]);
        assert_eq!(
            merged.generated_at.as_deref(),
            Some("2026-12-11T15:22:28+00:00")
        );
        assert_eq!(merged.source.as_deref(), Some("existing-source"));

        let newer_existing = Catalog {
            generated_at: Some("2027-01-01T00:00:00+00:00".to_owned()),
            ..existing.clone()
        };
        let merged = merge_packaged_seed(&packaged, Some(&newer_existing));
        assert_eq!(
            merged.generated_at.as_deref(),
            Some("2027-01-01T00:00:00+00:00")
        );

        let same_existing = Catalog {
            generated_at: Some("2026-12-11T15:22:28+00:00".to_owned()),
            ..existing.clone()
        };
        let merged = merge_packaged_seed(&packaged, Some(&same_existing));
        assert_eq!(
            merged.generated_at.as_deref(),
            Some("2026-12-11T15:22:28+00:00")
        );

        assert_eq!(merge_packaged_seed(&packaged, None), packaged);
    }

    #[test]
    fn document_and_series_parsing_validation_dedupe_and_uppercase() {
        assert_eq!(
            parse_documents("33.858, 24.04u,33.858").unwrap(),
            vec!["24.04U", "33.858"]
        );
        assert_eq!(
            parse_documents("33.129-1, 33.129-1").unwrap(),
            vec!["33.129-1"]
        );
        assert_eq!(parse_documents("").unwrap(), Vec::<String>::new());
        let error = parse_documents("33.858; rm -rf /").unwrap_err();
        assert!(error.to_string().contains("invalid document number"));
        assert!(parse_documents("3.328").is_err());
        assert!(parse_documents("33.328-").is_err());

        assert_eq!(parse_series(" 33, 24,33,, ").unwrap(), vec!["24", "33"]);
        assert_eq!(parse_series("").unwrap(), Vec::<String>::new());
        let error = parse_series("33, abc, 38x").unwrap_err();
        assert!(error.to_string().contains("invalid series"));
        assert!(error.to_string().contains("abc"));
        assert!(error.to_string().contains("38x"));
    }

    #[test]
    fn all_series_is_fixed_21_through_38() {
        assert_eq!(ALL_SERIES.len(), 18);
        let expected: Vec<String> = (21..=38).map(|number| number.to_string()).collect();
        assert_eq!(
            ALL_SERIES,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );

        let selection = CatalogUpdateSelection {
            series: vec!["33".to_owned()],
            documents: vec!["38.133".to_owned()],
            all_series: true,
            check: false,
            static_dir: None,
        };
        assert_eq!(selection.resolve_series().unwrap(), expected);
    }

    #[test]
    fn selection_unions_explicit_series_and_document_prefixes() {
        let selection = CatalogUpdateSelection {
            series: vec!["38".to_owned(), "33".to_owned(), "33".to_owned()],
            documents: vec!["24.04u".to_owned(), "33.858".to_owned()],
            all_series: false,
            check: false,
            static_dir: None,
        };
        assert_eq!(selection.resolve_series().unwrap(), vec!["24", "33", "38"]);
        assert_eq!(
            selection.resolved_documents().unwrap(),
            vec!["24.04U", "33.858"]
        );

        let from_cli = CatalogUpdateSelection::from_cli(
            Some("33, 24, 33"),
            Some("38.133, 24.04u"),
            false,
            true,
            Some(PathBuf::from("/tmp/unused")),
        )
        .unwrap();
        assert_eq!(from_cli.series, vec!["24", "33"]);
        assert_eq!(from_cli.documents, vec!["24.04U", "38.133"]);
        assert!(from_cli.check);
        assert!(CatalogUpdateSelection::from_cli(Some("bad"), None, false, false, None).is_err());
        assert!(
            CatalogUpdateSelection::from_cli(None, Some("33.328; rm"), false, false, None).is_err()
        );
    }

    #[test]
    fn default_series_detection_scans_top_level_supported_files() {
        let dir = tempdir().unwrap();
        let static_dir = dir.path().join("static");
        fs::create_dir_all(static_dir.join("sub")).unwrap();
        for name in [
            "33328-h10.pdf",
            "33116-h00 (1).pdf",
            "33226-k10.docx",
            "33129-1-010.pdf",
            "24123-h00.doc",
            "38133-h00.PDF",
            "notes.txt",
            "README",
            "unparsed.pdf",
        ] {
            fs::write(static_dir.join(name), b"data").unwrap();
        }
        fs::write(static_dir.join("sub").join("25123-h00.pdf"), b"data").unwrap();

        assert_eq!(detect_series(&static_dir).unwrap(), vec!["24", "33", "38"]);

        let selection = CatalogUpdateSelection {
            static_dir: Some(static_dir.clone()),
            ..CatalogUpdateSelection::default()
        };
        assert_eq!(selection.resolve_series().unwrap(), vec!["24", "33", "38"]);

        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("notes.txt"), b"x").unwrap();
        let empty_selection = CatalogUpdateSelection {
            static_dir: Some(empty),
            ..CatalogUpdateSelection::default()
        };
        assert_eq!(
            empty_selection.resolve_series(),
            Err(SelectionError::NoSeries)
        );

        let no_static = CatalogUpdateSelection::default();
        assert_eq!(no_static.resolve_series(), Err(SelectionError::NoSeries));

        let missing = CatalogUpdateSelection {
            static_dir: Some(dir.path().join("does-not-exist")),
            ..CatalogUpdateSelection::default()
        };
        assert!(matches!(
            missing.resolve_series(),
            Err(SelectionError::StaticDir { .. })
        ));
    }

    #[test]
    fn check_catalog_reports_sorted_missing_doc_keys() {
        let dir = tempdir().unwrap();
        let static_dir = dir.path().join("static");
        fs::create_dir_all(static_dir.join("sub")).unwrap();
        for name in [
            "33328-h10.pdf",
            "33116-h00.pdf",
            "33116-h00 (1).pdf",
            "24123-h00.docx",
            "33129-1-010.pdf",
            "33117-h00.doc",
            "unparsed.pdf",
            "notes.txt",
        ] {
            fs::write(static_dir.join(name), b"data").unwrap();
        }
        fs::write(static_dir.join("sub").join("38133-h00.pdf"), b"data").unwrap();

        let catalog = catalog_with(&[
            ("33.328", entry("TS", "", "Present", "")),
            ("24.123", entry("TS", "", "", "")),
            ("33.117", entry("TS", "", "Present", "")),
        ]);
        assert_eq!(
            check_catalog(&catalog, &static_dir),
            vec!["33.116", "33.129-1"]
        );

        let complete = catalog_with(&[
            ("33.328", entry("TS", "", "Present", "")),
            ("33.116", entry("TS", "", "Present", "")),
            ("33.129-1", entry("TS", "", "Present", "")),
        ]);
        // 24.123 and 33.117 are missing from this catalog.
        assert_eq!(
            check_catalog(&complete, &static_dir),
            vec!["24.123", "33.117"]
        );
        assert!(check_catalog(&complete, &dir.path().join("missing")).is_empty());
    }

    #[test]
    fn update_with_documents_refreshes_their_series_and_reports_missing_requested() {
        let selection = CatalogUpdateSelection {
            documents: parse_documents("33.858").unwrap(),
            ..CatalogUpdateSelection::default()
        };
        let mut fetched = Vec::new();
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |series| {
                fetched.push(series.to_owned());
                Ok(SERIES_33_PAGE.to_owned())
            },
            "https://www.3gpp.org/dynareport?code={series}-series.htm",
            "2026-12-22T00:00:00+00:00",
        );
        assert_eq!(fetched, vec!["33"]);
        assert_eq!(outcome.fetched_series, vec!["33"]);
        assert!(outcome.failed_series.is_empty());
        assert!(outcome.warnings.is_empty());
        assert!(outcome.missing_requested.is_empty());
        assert!(outcome.wrote_catalog);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.success());
        assert_eq!(
            outcome.catalog.generated_at.as_deref(),
            Some("2026-12-22T00:00:00+00:00")
        );
        assert_eq!(outcome.catalog.series, vec!["33"]);
        assert_eq!(
            outcome.catalog.specs["33.117"].title,
            "Catalogue of general security assurance requirements"
        );
        assert!(outcome.catalog.specs["33.858"]
            .title
            .starts_with("Study on security aspects"));

        let missing_selection = CatalogUpdateSelection {
            documents: parse_documents("33.999").unwrap(),
            ..CatalogUpdateSelection::default()
        };
        let outcome = update_catalog(
            &outcome.catalog,
            &missing_selection,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:01+00:00",
        );
        assert_eq!(outcome.missing_requested, vec!["33.999"]);
        assert_eq!(outcome.exit_code, 1);
        assert!(!outcome.success());
        assert!(outcome.catalog.specs.contains_key("33.858"));

        // A requested document already present in the existing catalog is
        // not reported missing.
        let present_selection = CatalogUpdateSelection {
            documents: parse_documents("33.858").unwrap(),
            ..CatalogUpdateSelection::default()
        };
        let present = update_catalog(
            &outcome.catalog,
            &present_selection,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:02+00:00",
        );
        assert!(present.missing_requested.is_empty());
        assert_eq!(present.exit_code, 0);
    }

    #[test]
    fn update_warns_continues_on_fetch_failure_and_empty_page() {
        let selection = CatalogUpdateSelection {
            series: parse_series("24,29,33").unwrap(),
            ..CatalogUpdateSelection::default()
        };
        let mut fetched = Vec::new();
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |series| {
                fetched.push(series.to_owned());
                match series {
                    "24" => Err("connection refused".to_owned()),
                    "29" => Ok("<html>no table rows</html>".to_owned()),
                    "33" => Ok(SERIES_33_PAGE.to_owned()),
                    _ => Err("unexpected series".to_owned()),
                }
            },
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert_eq!(fetched, vec!["24", "29", "33"]);
        assert_eq!(outcome.fetched_series, vec!["33"]);
        assert_eq!(outcome.failed_series, vec!["24", "29"]);
        assert_eq!(outcome.warnings.len(), 2);
        assert!(outcome.warnings[0].contains("could not fetch series 24"));
        assert!(outcome.warnings[0].contains("connection refused"));
        assert!(outcome.warnings[1].contains("no titles found for series 29"));
        assert!(outcome.wrote_catalog);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.catalog.series, vec!["33"]);
        assert_eq!(outcome.catalog.specs.len(), 2);
    }

    #[test]
    fn update_all_failures_exit_semantics() {
        let selection = CatalogUpdateSelection {
            series: parse_series("24,33").unwrap(),
            ..CatalogUpdateSelection::default()
        };
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |_| Err("network down".to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert!(outcome.fetched_series.is_empty());
        assert_eq!(outcome.failed_series, vec!["24", "33"]);
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("network down")));
        assert!(outcome
            .warnings
            .iter()
            .any(|warning| warning == "no metadata could be fetched"));
        assert!(!outcome.wrote_catalog);
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.catalog, Catalog::empty());

        // With existing titles, the legacy updater still rewrites the catalog
        // (new timestamp/source) but exits 1 when no series could be fetched.
        let existing = catalog_with(&[("33.999", entry("TR", "33.999", "Existing", "33"))]);
        let outcome = update_catalog(
            &existing,
            &selection,
            |_| Err("network down".to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert!(outcome.wrote_catalog);
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.catalog.specs["33.999"].title, "Existing");
        assert_eq!(
            outcome.catalog.generated_at.as_deref(),
            Some("2026-12-22T00:00:00+00:00")
        );
    }

    #[test]
    fn update_all_series_uses_fixed_list() {
        let selection = CatalogUpdateSelection {
            series: vec!["33".to_owned()],
            documents: Vec::new(),
            all_series: true,
            check: false,
            static_dir: None,
        };
        let mut fetched = Vec::new();
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |series| {
                fetched.push(series.to_owned());
                Ok(format!(
                    "<tr><td>TS <a>{series}.001</a></td><td>Series {series} title</td></tr>"
                ))
            },
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        let expected: Vec<String> = (21..=38).map(|number| number.to_string()).collect();
        assert_eq!(fetched, expected);
        assert_eq!(outcome.fetched_series, expected);
        assert!(outcome.failed_series.is_empty());
        assert_eq!(outcome.catalog.specs.len(), 18);
        assert_eq!(outcome.catalog.series, expected);
        assert_eq!(outcome.exit_code, 0);
    }

    #[test]
    fn update_check_reports_missing_static_documents_and_exit_code() {
        let dir = tempdir().unwrap();
        let static_dir = dir.path().join("static");
        fs::create_dir_all(&static_dir).unwrap();
        fs::write(static_dir.join("33117-h10.pdf"), b"data").unwrap();
        fs::write(static_dir.join("33328-h10.pdf"), b"data").unwrap();

        let selection = CatalogUpdateSelection {
            series: vec!["33".to_owned()],
            check: true,
            static_dir: Some(static_dir.clone()),
            ..CatalogUpdateSelection::default()
        };
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert_eq!(outcome.check_missing, vec!["33.328"]);
        assert_eq!(outcome.exit_code, 1);
        assert!(outcome.wrote_catalog);

        fs::remove_file(static_dir.join("33328-h10.pdf")).unwrap();
        let outcome = update_catalog(
            &Catalog::empty(),
            &selection,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert!(outcome.check_missing.is_empty());
        assert_eq!(outcome.exit_code, 0);

        let invalid_check = CatalogUpdateSelection {
            series: vec!["33".to_owned()],
            check: true,
            static_dir: None,
            ..CatalogUpdateSelection::default()
        };
        let outcome = update_catalog(
            &Catalog::empty(),
            &invalid_check,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert_eq!(outcome.exit_code, 2);
        assert!(!outcome.wrote_catalog);
        assert!(outcome.error.is_some());

        let invalid_series = CatalogUpdateSelection {
            series: vec!["bad".to_owned()],
            ..CatalogUpdateSelection::default()
        };
        let outcome = update_catalog(
            &Catalog::empty(),
            &invalid_series,
            |_| Ok(SERIES_33_PAGE.to_owned()),
            "base",
            "2026-12-22T00:00:00+00:00",
        );
        assert_eq!(outcome.exit_code, 2);
        assert!(!outcome.wrote_catalog);
    }

    #[test]
    fn packaged_seed_parses_expected_entries_and_unicode() {
        let seed = Catalog::packaged_seed().unwrap();
        assert_eq!(seed.specs.len(), 3814);
        assert_eq!(seed.count(), 3814);
        assert_eq!(
            seed.generated_at.as_deref(),
            Some("2026-12-11T15:22:28+00:00")
        );
        assert_eq!(
            seed.source.as_deref(),
            Some("https://www.3gpp.org/dynareport?code={series}-series.htm")
        );
        assert_eq!(seed.series.len(), 18);
        assert_eq!(seed.series.first().map(String::as_str), Some("21"));
        assert_eq!(seed.series.last().map(String::as_str), Some("38"));

        let entry = seed.specs.get("33.328").expect("seed representative entry");
        assert_eq!(entry.doc_type, "TS");
        assert_eq!(
            entry.title,
            "IP Multimedia Subsystem (IMS) media plane security"
        );
        assert_eq!(
            seed.specs["33.117"].title,
            "Catalogue of general security assurance requirements"
        );
        assert_eq!(seed.specs["21.01U"].doc_type, "TR");
        assert!(seed.specs["26.911"].title.contains('’'));
        assert!(seed.to_json_string().contains('–'));

        let reloaded = Catalog::from_json_str(&seed.to_json_string()).unwrap();
        assert_eq!(reloaded, seed);
    }
}
