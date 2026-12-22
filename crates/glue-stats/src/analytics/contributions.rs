//! Contribution/company/country analytics (P4-13), ported from
//! `gpp_stats/analytics/contributions.py`.
//!
//! This module bridges SA3 TDoc workbooks to resolved companies/countries and
//! the portal attendance database:
//!
//! - [`load_contributions`] reads the registry/workbooks and explodes each
//!   Source cell into one row per resolved company part (1/n split, institutions
//!   excluded, unresolved countries kept as `None`);
//! - [`match_attendance_meetings`] / [`attendance_tables`] match SA3 registry
//!   meetings to portal rows and tabulate confirmed delegates by country,
//!   company and synthetic government agency groups;
//! - pure aggregations ([`totals`], [`outcome_table`],
//!   [`concentration_series`], [`portfolio_table`], [`cooperation_pairs`],
//!   [`rework_table`], [`lifecycle_series`]) and attendance-backed analyses
//!   ([`cross_group_footprint`], [`host_effect`], [`negative_host_effect`] and
//!   the all-groups [`negative_host_effect_all_groups`] family).
//!
//! Historical semantics are retained verbatim: source splitting, 1/n company
//! weights, the clean revision filter, exact city-to-country map and cutoffs,
//! insertion-order ties (legacy Python `Counter`/dict order), and no guessing of
//! unresolved organisations or countries. All output structures are serde
//! friendly with the legacy field names.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::NaiveDate;
use regex::Regex;
use rusqlite::{params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::resolve::display_name;
use crate::resolve::entities::{base_name, normalize_name};
use crate::resolve::source_bridge::{company_key, resolve_sources, KIND_COMPANY};
use crate::sa3::{
    load_meetings, read_registry, LoadedMeeting, MeetingEntry, Sa3Error, TdocWorkbook,
};

use super::shared::{round_to, sum_f64, Presence};

/// Status substrings classified as positive outcomes.
pub const POSITIVE: &[&str] = &["approved", "agreed", "merged", "endorsed"];

/// Technical document types (compared lowercased/trimmed) used by outcome
/// charts and the technical selection filter.
pub const TECHNICAL_TYPES: &[&str] = &[
    "pcr",
    "cr",
    "draftcr",
    "draft tr",
    "draft ts",
    "ts or tr cover",
];

/// Company keys folded into the synthetic UK government cooperation node.
pub const UK_GOV_KEYS: &[&str] = &["ncsc", "uk ncsc", "npl", "ntac", "uk ntac", "dsit"];

/// Company keys folded into the synthetic US government cooperation node.
pub const US_GOV_KEYS: &[&str] = &[
    "nsa",
    "us nsa",
    "us national security agency",
    "u s national security agency",
    "us national",
    "u s",
    "nist",
    "fbi",
    "cisa",
    "cisa ecd",
];

/// Fixed order of synthetic government delegate columns.
pub const GOV_LABEL_ORDER: [&str; 2] = ["US Gov", "UK Gov"];

/// Home countries of the synthetic government delegate groups.
pub const GOV_HOME: [(&str, &str); 2] = [("US Gov", "United States"), ("UK Gov", "United Kingdom")];

/// Country labels treated as unresolved attendance countries.
pub const UNRESOLVED_KEYS: &[&str] = &["(unresolved)", "unresolved"];

/// Exact portal meeting location -> host country map (legacy
/// `LOCATION_COUNTRY`), including the legacy US city additions.
pub static LOCATION_COUNTRY: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    let entries: &[(&str, &str)] = &[
        ("Athens", "Greece"),
        ("Athen", "Greece"),
        ("Berlin", "Germany"),
        ("Bratislava", "Slovakia"),
        ("Dalian", "China"),
        ("Wuhan", "China"),
        ("Chongqing", "China"),
        ("Chennai", "India"),
        ("Hyderabad", "India"),
        ("New Delhi", "India"),
        ("Goa", "India"),
        ("India", "India"),
        ("China", "China"),
        ("Dallas", "United States"),
        ("Orlando", "United States"),
        ("Chicago", "United States"),
        ("Washington", "United States"),
        ("Washington DC", "United States"),
        ("Jeju", "Korea (Republic of)"),
        ("Busan", "Korea (Republic of)"),
        ("Fukuoka", "Japan"),
        ("Sapporo", "Japan"),
        ("Goteborg", "Sweden"),
        ("Gothenburg", "Sweden"),
        ("Gothenburg Metropolitan Area", "Sweden"),
        ("Stor-Göteborg", "Sweden"),
        ("Stockholm", "Sweden"),
        ("Prague", "Czechia"),
        ("Toulouse", "France"),
        ("Sophia-Antipolis", "France"),
        ("Maastricht", "Netherlands"),
        ("Amsterdam", "Netherlands"),
        ("Florence", "Italy"),
        ("Lecce", "Italy"),
        ("Malta", "Malta"),
        ("Saint Paul's Bay", "Malta"),
        ("Saint Julian's", "Malta"),
        ("Calgary", "Canada"),
        ("Singapore", "Singapore"),
        ("Sydney", "Australia"),
        ("Kochi", "India"),
        ("Dali", "China"),
        ("Harbin", "China"),
        ("Ljubljana", "Slovenia"),
        ("Belgrade", "Serbia"),
        ("Wroclaw", "Poland"),
        ("Dubrovnik", "Croatia"),
        ("Sevilla", "Spain"),
        ("Tenerife - Santa Cruz", "Spain"),
        // Additional unambiguous host cities seen in all-groups portal data.
        ("Vancouver", "Canada"),
        ("Toronto", "Canada"),
        ("Montreal", "Canada"),
        ("Ottawa", "Canada"),
        ("Yokohama", "Japan"),
        ("Tokyo", "Japan"),
        ("Paris", "France"),
        ("London", "United Kingdom"),
        ("Madrid", "Spain"),
        ("Brussels", "Belgium"),
        ("Helsinki", "Finland"),
        ("Copenhagen", "Denmark"),
        ("Oslo", "Norway"),
        ("Zurich", "Switzerland"),
        ("Geneva", "Switzerland"),
        ("Taipei", "Taiwan"),
        ("Seoul", "Korea (Republic of)"),
        ("Beijing", "China"),
        ("Shanghai", "China"),
        ("Shenzhen", "China"),
        ("Melbourne", "Australia"),
        ("New York", "United States"),
        ("Los Angeles", "United States"),
        ("Austin", "United States"),
        // US city names that appear in older portal data.
        ("Albuquerque", "United States"),
        ("Basking Ridge (NJ)", "United States"),
        ("Kansas City", "United States"),
        ("La Jolla", "United States"),
        ("La Jolla (California)", "United States"),
        ("Las Vegas", "United States"),
        ("Newport Beach", "United States"),
        ("Newport Beach, California", "United States"),
        ("Reno, Nevada", "United States"),
        ("San Diego", "United States"),
        ("San Francisco", "United States"),
        ("San Jose del Cabo", "United States"),
        ("Spokane", "United States"),
        ("West Palm Beach", "United States"),
        ("West Palm Beach, Florida", "United States"),
        ("San Antonio", "United States"),
    ];
    for (city, country) in entries {
        map.insert(*city, *country);
    }
    map
});

static SHORT_SPEC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d\d\.\d\d$").expect("valid short spec regex"));
static SA3_NUMBER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"SA3#(\d+)").expect("valid SA3 meeting number regex"));

/// Typed errors from contribution loading, attendance queries and analysis.
#[derive(Debug, Error)]
pub enum ContributionsError {
    /// Filesystem error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// CSV error.
    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    /// SQLite query failure.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// SA3 registry/workbook/metrics error (including malformed workbooks and
    /// registry IO errors).
    #[error("SA3 error: {0}")]
    Sa3(#[from] Sa3Error),

    /// Malformed workbook data encountered during conversion.
    #[error("malformed workbook {workbook}: {message}")]
    MalformedWorkbook {
        /// Workbook name/path or `<memory>`.
        workbook: String,
        /// Detail of the malformed data.
        message: String,
    },

    /// Required TDoc column missing from a workbook.
    #[error("workbook {workbook} is missing required column `{column}`")]
    MissingColumn {
        /// Workbook name/path or `<memory>`.
        workbook: String,
        /// Missing column name.
        column: String,
    },

    /// Entry/workbook slices passed to in-memory loading have different sizes.
    #[error("meeting/workbook count mismatch: {entries} entries, {workbooks} workbooks")]
    MeetingCountMismatch {
        /// Number of meeting entries.
        entries: usize,
        /// Number of workbooks.
        workbooks: usize,
    },

    /// Unknown grouping dimension string.
    #[error("unknown dimension: {0}")]
    UnknownDimension(String),

    /// Unknown portfolio column kind string.
    #[error("unknown portfolio column: {0}")]
    UnknownColumn(String),
}

/// Grouping dimension used by contribution tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dimension {
    /// Owner country.
    Country,
    /// Grouping company key.
    Company,
}

impl Dimension {
    /// Legacy string spelling (`"country"` or `"company"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Country => "country",
            Self::Company => "company",
        }
    }
}

impl FromStr for Dimension {
    type Err = ContributionsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "country" => Ok(Self::Country),
            "company" => Ok(Self::Company),
            other => Err(ContributionsError::UnknownDimension(other.to_owned())),
        }
    }
}

impl fmt::Display for Dimension {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Column kind for [`portfolio_table`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortfolioColumn {
    /// Normalized specification (`Spec` column).
    Spec,
    /// Related work items (`Related WIs` column).
    Wi,
}

impl PortfolioColumn {
    /// Legacy string spelling (`"spec"` or `"wi"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Spec => "spec",
            Self::Wi => "wi",
        }
    }
}

impl FromStr for PortfolioColumn {
    type Err = ContributionsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "spec" => Ok(Self::Spec),
            "wi" => Ok(Self::Wi),
            other => Err(ContributionsError::UnknownColumn(other.to_owned())),
        }
    }
}

impl fmt::Display for PortfolioColumn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One registered meeting's metadata attached to contribution parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingMeta {
    /// Display label (registry label or filename stem).
    pub label: String,
    /// Optional ISO date from the registry.
    pub date: Option<String>,
    /// Meeting number parsed from `#<digits>`.
    pub number: Option<u32>,
    /// True when the filename marks an ad-hoc meeting.
    pub adhoc: bool,
    /// Registry file value.
    pub file: String,
}

/// One exploded company part of a TDoc document. Field names match the legacy
/// part dictionary (`type` is a Rust raw identifier).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ContributionPart {
    /// Document counter (1-based, in registry/workbook row order).
    pub doc_id: i64,
    /// Meeting label.
    pub meeting: String,
    /// Meeting number metadata.
    pub number: Option<u32>,
    /// Meeting date metadata.
    pub date: Option<String>,
    /// Meeting ad-hoc flag.
    pub adhoc: bool,
    /// Company display spelling from the Source bridge.
    pub company: String,
    /// Company grouping key.
    pub company_key: String,
    /// Owner country, or `None` when unresolved.
    pub country: Option<String>,
    /// Attribution weight (`1 / number of company parts`).
    pub weight: f64,
    /// True when `TDoc Status` does not contain `revised`.
    pub clean: bool,
    /// Outcome bucket (`positive`/`pending`/`negative`/`revised`).
    pub outcome: String,
    /// Raw `TDoc Status` cell.
    pub status: String,
    /// Raw `Type` cell.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Normalized `Spec` cell.
    pub spec: String,
    /// Parsed `Related WIs` values.
    pub wis: Vec<String>,
    /// True when any WI contains `SCAS`.
    pub scas: bool,
    /// Raw `Contact` cell.
    pub contact: String,
    /// Optional `Contact ID` cell parsed as an integer.
    pub contact_id: Option<i64>,
}

/// Alias matching the legacy "contribution document" wording.
pub type ContributionDoc = ContributionPart;

/// Exploded contribution parts plus meeting metadata and loading coverage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ContributionData {
    /// One row per resolved company part.
    pub parts: Vec<ContributionPart>,
    /// Registry meeting metadata in registry order.
    pub meetings: Vec<MeetingMeta>,
    /// Total workbook rows seen.
    pub docs_total: i64,
    /// Workbook rows whose status is clean.
    pub docs_clean: i64,
    /// Institution parts excluded from company/country statistics.
    pub parts_institution: i64,
    /// Company parts with unresolved country.
    pub parts_unresolved_country: i64,
}

/// Internal insertion-ordered map mirroring Python dict/Counter insertion
/// order, which determines legacy tie ordering.
#[derive(Debug, Clone)]
struct OrderedMap<V> {
    entries: Vec<(String, V)>,
    index: HashMap<String, usize>,
}

impl<V> OrderedMap<V> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn get_or_insert_with(&mut self, key: &str, make: impl FnOnce() -> V) -> &mut V {
        if let Some(&position) = self.index.get(key) {
            return &mut self.entries[position].1;
        }
        let position = self.entries.len();
        self.index.insert(key.to_owned(), position);
        self.entries.push((key.to_owned(), make()));
        &mut self.entries[position].1
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.index
            .get(key)
            .map(|&position| &self.entries[position].1)
    }

    fn into_entries(self) -> Vec<(String, V)> {
        self.entries
    }
}

impl OrderedMap<f64> {
    fn add(&mut self, key: &str, delta: f64) {
        *self.get_or_insert_with(key, || 0.0) += delta;
    }
}

impl OrderedMap<i64> {
    fn add(&mut self, key: &str, delta: i64) {
        *self.get_or_insert_with(key, || 0) += delta;
    }
}

/// Portal location -> host country, or `None` for unknown/online locations.
pub fn location_country(location: Option<&str>) -> Option<&'static str> {
    let location = location?;
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return None;
    }
    LOCATION_COUNTRY.get(trimmed).copied()
}

/// Legacy `_outcome` classification.
pub fn outcome(status: &str) -> &'static str {
    let lowered = status.to_lowercase();
    if lowered.contains("revised") {
        return "revised";
    }
    if POSITIVE.iter().any(|marker| lowered.contains(marker)) {
        return "positive";
    }
    if lowered.contains("withdrawn") || lowered.contains("not pursued") {
        return "negative";
    }
    "pending"
}

/// Legacy `_norm_spec`: trim, and append `0` to an `NN.NN` spec.
pub fn norm_spec(spec: &str) -> String {
    let mut normalized = spec.trim().to_owned();
    if SHORT_SPEC_RE.is_match(&normalized) {
        normalized.push('0');
    }
    normalized
}

/// Legacy `_is_adhoc_file`.
pub fn is_adhoc_file(name: &str) -> bool {
    let lowered = name.to_lowercase();
    lowered.contains("adhoc") || lowered.contains("ad hoc")
}

/// Legacy `_text` cell conversion: missing cells are empty, numbers/strings
/// keep their workbook display text.
pub fn text_cell(cell: Option<&str>) -> String {
    cell.unwrap_or("").to_owned()
}

fn parse_contact_id(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = trimmed.parse::<i64>() {
        return Some(value);
    }
    let value = trimmed.parse::<f64>().ok()?;
    if value.is_finite()
        && value.fract() == 0.0
        && value >= i64::MIN as f64
        && value <= i64::MAX as f64
    {
        Some(value as i64)
    } else {
        None
    }
}

/// Read the SA3 registry and workbooks under `data_dir` and explode Source
/// cells via the P4-04 bridge.
///
/// The legacy optional `con` argument was never used by `load_contributions`;
/// attendance matching is performed separately by
/// [`match_attendance_meetings`].
pub fn load_contributions(
    data_dir: &Path,
    registry: Option<&Path>,
) -> Result<ContributionData, ContributionsError> {
    let entries = read_registry(data_dir, registry)?;
    let loaded = load_meetings(&entries, data_dir)?;
    load_contributions_from_loaded(&loaded)
}

/// Build contribution data from already-loaded registry entries and workbooks.
pub fn load_contributions_from_loaded(
    meetings: &[LoadedMeeting],
) -> Result<ContributionData, ContributionsError> {
    load_contribution_pairs(
        meetings
            .iter()
            .map(|meeting| (&meeting.entry, &meeting.workbook)),
    )
}

/// Build contribution data from parallel entry and workbook slices (in-memory
/// workbooks for tests or callers with already-parsed rows).
pub fn load_contributions_from_workbooks(
    entries: &[MeetingEntry],
    workbooks: &[TdocWorkbook],
) -> Result<ContributionData, ContributionsError> {
    if entries.len() != workbooks.len() {
        return Err(ContributionsError::MeetingCountMismatch {
            entries: entries.len(),
            workbooks: workbooks.len(),
        });
    }
    load_contribution_pairs(entries.iter().zip(workbooks.iter()))
}

fn load_contribution_pairs<'a>(
    pairs: impl IntoIterator<Item = (&'a MeetingEntry, &'a TdocWorkbook)>,
) -> Result<ContributionData, ContributionsError> {
    let mut data = ContributionData::default();
    let mut doc_id: i64 = 0;
    for (entry, workbook) in pairs {
        let file = entry.file.to_string_lossy().into_owned();
        let meta = MeetingMeta {
            label: entry.label.clone(),
            date: entry.date.clone(),
            number: entry.number,
            adhoc: is_adhoc_file(&file),
            file,
        };
        data.meetings.push(meta.clone());

        let source_col = required_column(workbook, "Source")?;
        let status_col = required_column(workbook, "TDoc Status")?;
        let type_col = required_column(workbook, "Type")?;
        let spec_col = required_column(workbook, "Spec")?;
        let wis_col = required_column(workbook, "Related WIs")?;
        let contact_col = required_column(workbook, "Contact")?;
        let contact_id_col = workbook.column_index("Contact ID");

        for row in workbook.rows() {
            doc_id += 1;
            let status = row.get(status_col);
            let clean = !status.to_lowercase().contains("revised");
            data.docs_total += 1;
            if clean {
                data.docs_clean += 1;
            }
            let infos = resolve_sources(Some(row.get(source_col)));
            let companies: Vec<_> = infos
                .iter()
                .filter(|info| info.kind == KIND_COMPANY)
                .collect();
            data.parts_institution += (infos.len() - companies.len()) as i64;
            if companies.is_empty() {
                continue;
            }
            let weight = 1.0 / companies.len() as f64;
            let wis: Vec<String> = row
                .get(wis_col)
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty() && value.to_lowercase() != "nan")
                .map(str::to_owned)
                .collect();
            let scas = wis
                .iter()
                .any(|value| value.to_uppercase().contains("SCAS"));
            let spec = norm_spec(row.get(spec_col));
            let outcome_bucket = outcome(status).to_owned();
            let type_value = row.get(type_col);
            let contact = row.get(contact_col);
            let contact_id = contact_id_col.and_then(|column| parse_contact_id(row.get(column)));

            for info in companies {
                if info.country.is_none() {
                    data.parts_unresolved_country += 1;
                }
                data.parts.push(ContributionPart {
                    doc_id,
                    meeting: meta.label.clone(),
                    number: meta.number,
                    date: meta.date.clone(),
                    adhoc: meta.adhoc,
                    company: info.canonical.clone(),
                    company_key: company_key(&info.canonical),
                    country: info.country.clone(),
                    weight,
                    clean,
                    outcome: outcome_bucket.clone(),
                    status: status.to_owned(),
                    r#type: type_value.to_owned(),
                    spec: spec.clone(),
                    wis: wis.clone(),
                    scas,
                    contact: contact.to_owned(),
                    contact_id,
                });
            }
        }
    }
    Ok(data)
}

fn required_column(workbook: &TdocWorkbook, column: &str) -> Result<usize, ContributionsError> {
    workbook
        .column_index(column)
        .ok_or_else(|| ContributionsError::MissingColumn {
            workbook: workbook.workbook_name().to_owned(),
            column: column.to_owned(),
        })
}

// --------------------------------------------------------------------------
// Attendance matching and tables
// --------------------------------------------------------------------------

/// One portal meeting row matched to a registry meeting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttendanceMeeting {
    /// Portal meeting id.
    pub meeting_id: i64,
    /// Portal title.
    pub title: Option<String>,
    /// Portal short title.
    pub short_title: Option<String>,
    /// Portal start date/time text.
    pub start_date: Option<String>,
    /// Portal location.
    pub location: Option<String>,
    /// Online flag (nonzero means online).
    pub online: Option<i64>,
    /// Portal meeting type (`OR`/`AH`/...).
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    /// Portal document count.
    pub doc_count: Option<i64>,
}

fn attendance_days_difference(meta: &MeetingMeta, row: &AttendanceMeeting) -> i64 {
    let portal_prefix: String = row
        .start_date
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(10)
        .collect();
    let comparison = meta
        .date
        .as_deref()
        .filter(|date| !date.is_empty())
        .unwrap_or(portal_prefix.as_str());
    let portal_date = NaiveDate::parse_from_str(&portal_prefix, "%Y-%m-%d").ok();
    let comparison_date = NaiveDate::parse_from_str(comparison, "%Y-%m-%d").ok();
    match (portal_date, comparison_date) {
        (Some(portal), Some(target)) => portal.signed_duration_since(target).num_days().abs(),
        // Missing dates behave like the legacy NaT difference (unordered);
        // document count then decides, keeping the first row on ties.
        _ => 0,
    }
}

/// Map registry label -> portal attendance meeting row (SA3, non-cancelled,
/// by `SA3#<number>` in title/short_title, AH/OR preference and closest date).
pub fn match_attendance_meetings(
    conn: &Connection,
    meetings: &[MeetingMeta],
) -> Result<BTreeMap<String, AttendanceMeeting>, ContributionsError> {
    let mut statement = conn.prepare(
        "SELECT meeting_id, title, short_title, start_date, location, online, \
         type, doc_count FROM meeting WHERE group_code='SA3' AND cancelled=0",
    )?;
    let rows: Vec<AttendanceMeeting> = statement
        .query_map([], |row| {
            Ok(AttendanceMeeting {
                meeting_id: row.get(0)?,
                title: row.get(1)?,
                short_title: row.get(2)?,
                start_date: row.get(3)?,
                location: row.get(4)?,
                online: row.get(5)?,
                r#type: row.get(6)?,
                doc_count: row.get(7)?,
            })
        })?
        .collect::<Result<_, _>>()?;

    let mut by_number: HashMap<u32, Vec<&AttendanceMeeting>> = HashMap::new();
    for row in &rows {
        let title = row.title.as_deref().filter(|text| !text.is_empty());
        let short = row.short_title.as_deref().filter(|text| !text.is_empty());
        let text = title.or(short).unwrap_or("");
        if let Some(captures) = SA3_NUMBER_RE.captures(text) {
            if let Some(number) = captures
                .get(1)
                .and_then(|digits| digits.as_str().parse::<u32>().ok())
            {
                by_number.entry(number).or_default().push(row);
            }
        }
    }

    let mut out = BTreeMap::new();
    for meta in meetings {
        let Some(number) = meta.number else {
            continue;
        };
        let Some(candidates) = by_number.get(&number) else {
            continue;
        };
        let preferred = if meta.adhoc {
            candidates
                .iter()
                .copied()
                .filter(|row| row.r#type.as_deref() == Some("AH"))
                .collect::<Vec<_>>()
        } else {
            candidates
                .iter()
                .copied()
                .filter(|row| row.r#type.as_deref() == Some("OR"))
                .collect::<Vec<_>>()
        };
        let pool = if preferred.is_empty() {
            candidates.clone()
        } else {
            preferred
        };
        let Some(&first) = pool.first() else {
            continue;
        };
        let mut best = first;
        let mut best_key = (
            attendance_days_difference(meta, best),
            -best.doc_count.unwrap_or(0),
        );
        for &row in pool.iter().skip(1) {
            let key = (
                attendance_days_difference(meta, row),
                -row.doc_count.unwrap_or(0),
            );
            if key < best_key {
                best = row;
                best_key = key;
            }
        }
        out.insert(meta.label.clone(), best.clone());
    }
    Ok(out)
}

/// Per-matched-meeting attendance tables keyed by registry label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AttendanceTables {
    /// Delegates per country/region (attendance-row counts).
    pub by_meeting_country: BTreeMap<String, BTreeMap<String, i64>>,
    /// Distinct people per country/region.
    pub by_meeting_people_country: BTreeMap<String, BTreeMap<String, i64>>,
    /// Delegates per company key.
    pub by_meeting_company: BTreeMap<String, BTreeMap<String, i64>>,
    /// Distinct people per company key.
    pub by_meeting_company_people: BTreeMap<String, BTreeMap<String, i64>>,
    /// Distinct people per synthetic government label.
    pub by_meeting_gov_people: BTreeMap<String, BTreeMap<String, i64>>,
    /// First-seen country display name per company key.
    pub company_country: BTreeMap<String, String>,
    /// The label -> portal meeting mapping used.
    pub matched: BTreeMap<String, AttendanceMeeting>,
}

type NestedCounts = BTreeMap<String, BTreeMap<String, i64>>;

fn add_nested_count(map: &mut NestedCounts, label: &str, key: &str, value: i64) {
    *map.entry(label.to_owned())
        .or_default()
        .entry(key.to_owned())
        .or_insert(0) += value;
}

fn government_group(key: &str) -> Option<&'static str> {
    if UK_GOV_KEYS.contains(&key) {
        Some("uk gov")
    } else if US_GOV_KEYS.contains(&key) {
        Some("us gov")
    } else {
        None
    }
}

/// Fold a company grouping key into its synthetic government cooperation key
/// (`"uk gov"` / `"us gov"`), if any.
pub fn government_group_key(key: &str) -> Option<&'static str> {
    government_group(key)
}

/// Map a company name to its synthetic government delegate display label
/// (`"UK Gov"` / `"US Gov"`), if it belongs to a folded agency.
pub fn government_group_label(name: &str) -> Option<&'static str> {
    match government_group(&company_key(name)) {
        Some("uk gov") => Some("UK Gov"),
        Some("us gov") => Some("US Gov"),
        _ => None,
    }
}

/// Map attendance-DB org ids to synthetic government labels for matched
/// agencies.
pub fn gov_org_labels(
    conn: &Connection,
) -> Result<BTreeMap<i64, &'static str>, ContributionsError> {
    let mut statement = conn.prepare("SELECT org_id, canonical_name FROM org")?;
    let mut out = BTreeMap::new();
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (org_id, name) = row?;
        let Some(name) = name.filter(|text| !text.is_empty()) else {
            continue;
        };
        if let Some(label) = government_group_label(&name) {
            out.insert(org_id, label);
        }
    }
    Ok(out)
}

fn gov_home(label: &str) -> Option<&'static str> {
    GOV_HOME
        .iter()
        .find(|(gov_label, _)| *gov_label == label)
        .map(|(_, home)| *home)
}

/// Per matched SA3 meeting attendance aggregates by country, company and
/// synthetic government group.
///
/// Presence filters mirror [`super::shared::Presence`]: `registered` adds no
/// predicate; the others add the same SQL predicates as P4-12 aggregates.
pub fn attendance_tables(
    conn: &Connection,
    matched: &BTreeMap<String, AttendanceMeeting>,
    presence: Presence,
) -> Result<AttendanceTables, ContributionsError> {
    let presence_sql = presence
        .sql_predicate()
        .map(|fragment| format!("AND {fragment}"))
        .unwrap_or_default();
    let mut id_to_label: HashMap<i64, String> = HashMap::new();
    for (label, meeting) in matched {
        id_to_label.insert(meeting.meeting_id, label.clone());
    }

    let mut by_country: NestedCounts = BTreeMap::new();
    let mut people_country: NestedCounts = BTreeMap::new();
    {
        let sql = format!(
            "SELECT m.meeting_id, m.title, o.owner_country AS grp, COUNT(*) AS n, \
             COUNT(DISTINCT a.person_id) AS people \
             FROM attendance a \
             JOIN meeting m ON m.meeting_id = a.meeting_id \
             JOIN org_ownership o ON o.org_id = a.hiring_org_id AND o.version = 1 \
             WHERE m.cancelled = 0 AND m.group_code = 'SA3' {presence_sql} \
             GROUP BY m.meeting_id, grp"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (meeting_id, group, n, people) = row?;
            let Some(label) = id_to_label.get(&meeting_id) else {
                continue;
            };
            let country = match group {
                Some(value) if !value.is_empty() => value,
                _ => "(unresolved)".to_owned(),
            };
            let country = display_name(Some(country.as_str()));
            add_nested_count(&mut by_country, label, &country, n);
            add_nested_count(&mut people_country, label, &country, people);
        }
    }

    let mut by_company: NestedCounts = BTreeMap::new();
    let mut company_people: NestedCounts = BTreeMap::new();
    let mut company_country: BTreeMap<String, String> = BTreeMap::new();
    {
        let sql = format!(
            "SELECT a.hiring_org_id, o.canonical_name AS org, \
             COALESCE(oo.owner_country, '(unresolved)') AS country, \
             COUNT(*) AS n, COUNT(DISTINCT a.person_id) AS people, m.meeting_id \
             FROM attendance a JOIN meeting m ON m.meeting_id = a.meeting_id \
             JOIN org o ON o.org_id = a.hiring_org_id \
             JOIN org_ownership oo ON oo.org_id = o.org_id AND oo.version = 1 \
             WHERE m.cancelled = 0 AND m.group_code = 'SA3' {presence_sql} \
             GROUP BY a.meeting_id, a.hiring_org_id"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (org, country, n, people, meeting_id) = row?;
            let Some(label) = id_to_label.get(&meeting_id) else {
                continue;
            };
            let key = company_key(&org);
            add_nested_count(&mut by_company, label, &key, n);
            add_nested_count(&mut company_people, label, &key, people);
            company_country
                .entry(key)
                .or_insert_with(|| display_name(Some(country.as_str())));
        }
    }

    let mut gov_people: NestedCounts = BTreeMap::new();
    let org_group = gov_org_labels(conn)?;
    if !org_group.is_empty() {
        let org_ids: Vec<i64> = org_group.keys().copied().collect();
        let placeholders = vec!["?"; org_ids.len()].join(",");
        let sql = format!(
            "SELECT DISTINCT a.meeting_id, a.person_id, a.hiring_org_id \
             FROM attendance a JOIN meeting m ON m.meeting_id = a.meeting_id \
             WHERE m.cancelled = 0 AND m.group_code = 'SA3' {presence_sql} \
             AND a.hiring_org_id IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(org_ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut gov_sets: HashMap<String, BTreeMap<&'static str, BTreeSet<i64>>> = HashMap::new();
        for row in rows {
            let (meeting_id, person_id, org_id) = row?;
            let Some(label) = id_to_label.get(&meeting_id) else {
                continue;
            };
            let Some(&gov_label) = org_group.get(&org_id) else {
                continue;
            };
            gov_sets
                .entry(label.clone())
                .or_default()
                .entry(gov_label)
                .or_default()
                .insert(person_id);
        }
        for (label, groups) in gov_sets {
            for (gov_label, people) in groups {
                add_nested_count(
                    &mut gov_people,
                    &label,
                    gov_label,
                    i64::try_from(people.len()).unwrap_or(i64::MAX),
                );
            }
        }
    }

    Ok(AttendanceTables {
        by_meeting_country: by_country,
        by_meeting_people_country: people_country,
        by_meeting_company: by_company,
        by_meeting_company_people: company_people,
        by_meeting_gov_people: gov_people,
        company_country,
        matched: matched.clone(),
    })
}

// --------------------------------------------------------------------------
// Pure aggregations
// --------------------------------------------------------------------------

/// Legacy `_select` filter over contribution parts.
pub fn select<'a>(
    parts: &'a [ContributionPart],
    clean_only: bool,
    technical_only: bool,
    meeting_labels: Option<&BTreeSet<String>>,
) -> Vec<&'a ContributionPart> {
    parts
        .iter()
        .filter(|part| {
            if clean_only && !part.clean {
                return false;
            }
            if technical_only {
                let lowered = part.r#type.trim().to_lowercase();
                if !TECHNICAL_TYPES.contains(&lowered.as_str()) {
                    return false;
                }
            }
            if let Some(labels) = meeting_labels {
                if !labels.contains(&part.meeting) {
                    return false;
                }
            }
            true
        })
        .collect()
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// Stable display name per company key.
///
/// Preference: a raw spelling whose normalised form equals the key, else one
/// whose `base_name` equals the key, else the shortest spelling. Ties by
/// frequency, then alphabetically; deterministic regardless of part order.
pub fn company_display_names(parts: &[ContributionPart]) -> BTreeMap<String, String> {
    company_display_names_for(parts)
}

fn company_display_names_for<'a>(
    parts: impl IntoIterator<Item = &'a ContributionPart>,
) -> BTreeMap<String, String> {
    let mut by_key: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    for part in parts {
        *by_key
            .entry(part.company_key.clone())
            .or_default()
            .entry(part.company.clone())
            .or_insert(0) += 1;
    }
    let mut out = BTreeMap::new();
    for (key, counter) in by_key {
        let exact: Vec<(&String, &i64)> = counter
            .iter()
            .filter(|(raw, _)| normalize_name(raw) == key)
            .collect();
        let based: Vec<(&String, &i64)> = counter
            .iter()
            .filter(|(raw, _)| base_name(raw) == key)
            .collect();
        let chosen = if !exact.is_empty() || !based.is_empty() {
            let pool = if !exact.is_empty() { exact } else { based };
            pool.into_iter()
                .min_by(|(left, left_count), (right, right_count)| {
                    right_count
                        .cmp(left_count)
                        .then_with(|| char_len(left).cmp(&char_len(right)))
                        .then_with(|| left.cmp(right))
                })
                .map(|(raw, _)| raw.clone())
        } else {
            counter
                .iter()
                .min_by(|(left, left_count), (right, right_count)| {
                    char_len(left)
                        .cmp(&char_len(right))
                        .then_with(|| right_count.cmp(left_count))
                        .then_with(|| left.cmp(right))
                })
                .map(|(raw, _)| raw.clone())
        };
        if let Some(chosen) = chosen {
            out.insert(key, chosen);
        }
    }
    out
}

/// One weighted total row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TotalRow {
    /// Grouping key.
    pub key: String,
    /// Display name.
    pub name: String,
    /// Weighted total rounded to 3 decimals.
    pub value: f64,
}

/// Weighted totals grouped by country or company.
pub fn totals(parts: &[ContributionPart], by: Dimension) -> Vec<TotalRow> {
    totals_with(parts, by, true, false, None)
}

/// Weighted totals with explicit selection filters.
pub fn totals_with(
    parts: &[ContributionPart],
    by: Dimension,
    clean_only: bool,
    technical_only: bool,
    meeting_labels: Option<&BTreeSet<String>>,
) -> Vec<TotalRow> {
    let selected = select(parts, clean_only, technical_only, meeting_labels);
    let mut agg: OrderedMap<f64> = OrderedMap::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let display = if by == Dimension::Company {
        company_display_names_for(selected.iter().copied())
    } else {
        BTreeMap::new()
    };
    for part in &selected {
        match by {
            Dimension::Country => {
                let Some(country) = part.country.as_deref() else {
                    continue;
                };
                agg.add(country, part.weight);
                names.insert(country.to_owned(), country.to_owned());
            }
            Dimension::Company => {
                agg.add(&part.company_key, part.weight);
                names.insert(
                    part.company_key.clone(),
                    display
                        .get(&part.company_key)
                        .cloned()
                        .unwrap_or_else(|| part.company.clone()),
                );
            }
        }
    }
    let mut entries = agg.into_entries();
    entries.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    entries
        .into_iter()
        .map(|(key, value)| TotalRow {
            name: names.get(&key).cloned().unwrap_or_else(|| key.clone()),
            key,
            value: round_to(value, 3),
        })
        .collect()
}

/// One outcome composition row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeRow {
    /// Grouping key.
    pub key: String,
    /// Display name.
    pub name: String,
    /// Weighted total rounded to 2 decimals.
    pub total: f64,
    /// Positive share percent (1 decimal).
    pub positive: f64,
    /// Pending share percent (1 decimal).
    pub pending: f64,
    /// Negative share percent (1 decimal).
    pub negative: f64,
}

/// Clean technical-only outcome buckets per country/company (default top 15).
pub fn outcome_table(parts: &[ContributionPart], by: Dimension) -> Vec<OutcomeRow> {
    outcome_table_top(parts, by, 15)
}

/// Clean technical-only outcome buckets with explicit top-N cutoff.
pub fn outcome_table_top(parts: &[ContributionPart], by: Dimension, top: usize) -> Vec<OutcomeRow> {
    let selected = select(parts, true, true, None);
    let buckets = ["positive", "pending", "negative"];
    let mut agg: OrderedMap<OrderedMap<f64>> = OrderedMap::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let display = company_display_names_for(selected.iter().copied());
    for part in &selected {
        if !buckets.contains(&part.outcome.as_str()) {
            continue;
        }
        let key = match by {
            Dimension::Country => {
                let Some(country) = part.country.as_deref() else {
                    continue;
                };
                country.to_owned()
            }
            Dimension::Company => part.company_key.clone(),
        };
        agg.get_or_insert_with(&key, OrderedMap::new)
            .add(&part.outcome, part.weight);
        let name = match by {
            Dimension::Country => part.country.clone().unwrap_or_default(),
            Dimension::Company => display
                .get(&part.company_key)
                .cloned()
                .unwrap_or_else(|| part.company.clone()),
        };
        names.insert(key, name);
    }
    let mut ranked: Vec<(String, OrderedMap<f64>, f64)> = agg
        .into_entries()
        .into_iter()
        .map(|(key, counts)| {
            let total = sum_f64(counts.entries.iter().map(|(_, value)| *value));
            (key, counts, total)
        })
        .collect();
    ranked.sort_by(|left, right| right.2.partial_cmp(&left.2).unwrap_or(Ordering::Equal));
    ranked.truncate(top);
    ranked
        .into_iter()
        .map(|(key, counts, raw_total)| {
            let total = if raw_total == 0.0 { 1.0 } else { raw_total };
            OutcomeRow {
                name: names.get(&key).cloned().unwrap_or_else(|| key.clone()),
                key,
                total: round_to(total, 2),
                positive: round_to(
                    100.0 * counts.get("positive").copied().unwrap_or(0.0) / total,
                    1,
                ),
                pending: round_to(
                    100.0 * counts.get("pending").copied().unwrap_or(0.0) / total,
                    1,
                ),
                negative: round_to(
                    100.0 * counts.get("negative").copied().unwrap_or(0.0) / total,
                    1,
                ),
            }
        })
        .collect()
}

/// One per-meeting concentration row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConcentrationRow {
    /// Meeting label.
    pub meeting: String,
    /// Meeting date metadata.
    pub date: Option<String>,
    /// Country HHI rounded to 4 decimals.
    pub country_hhi: Option<f64>,
    /// Country top-1 share rounded to 3 decimals.
    pub country_top1: Option<f64>,
    /// Country top-5 share rounded to 3 decimals.
    pub country_top5: Option<f64>,
    /// Company HHI rounded to 4 decimals.
    pub company_hhi: Option<f64>,
    /// Company top-1 share rounded to 3 decimals.
    pub company_top1: Option<f64>,
    /// Company top-5 share rounded to 3 decimals.
    pub company_top5: Option<f64>,
    /// Attendance-country HHI rounded to 4 decimals.
    pub attendance_country_hhi: Option<f64>,
    /// Clean weighted documents rounded to 1 decimal.
    pub docs: f64,
}

fn concentration_stats<F>(
    selected: &[&ContributionPart],
    key_fn: F,
) -> (Option<f64>, Option<f64>, Option<f64>)
where
    F: Fn(&ContributionPart) -> Option<String>,
{
    let mut counts: OrderedMap<f64> = OrderedMap::new();
    for part in selected {
        if let Some(key) = key_fn(part) {
            counts.add(&key, part.weight);
        }
    }
    let total = sum_f64(counts.entries.iter().map(|(_, value)| *value));
    if total == 0.0 {
        return (None, None, None);
    }
    let hhi = sum_f64(
        counts
            .entries
            .iter()
            .map(|(_, value)| (*value / total).powi(2)),
    );
    let top1 = counts
        .entries
        .iter()
        .map(|(_, value)| *value)
        .fold(f64::NEG_INFINITY, f64::max)
        / total;
    let mut values: Vec<f64> = counts.entries.iter().map(|(_, value)| *value).collect();
    values.sort_by(|left, right| right.partial_cmp(left).unwrap_or(Ordering::Equal));
    let top5 = sum_f64(values.into_iter().take(5)) / total;
    (Some(hhi), Some(top1), Some(top5))
}

/// Per-meeting contribution concentration (country + company HHI/top shares).
pub fn concentration_series(
    parts: &[ContributionPart],
    meetings: &[MeetingMeta],
) -> Vec<ConcentrationRow> {
    concentration_series_with(parts, meetings, None)
}

/// Per-meeting concentration with optional attendance-country counts.
pub fn concentration_series_with(
    parts: &[ContributionPart],
    meetings: &[MeetingMeta],
    attendance_by_meeting_country: Option<&BTreeMap<String, BTreeMap<String, i64>>>,
) -> Vec<ConcentrationRow> {
    let mut rows = Vec::with_capacity(meetings.len());
    for meta in meetings {
        let mut labels = BTreeSet::new();
        labels.insert(meta.label.clone());
        let selected = select(parts, true, false, Some(&labels));
        let (country_hhi, country_top1, country_top5) =
            concentration_stats(&selected, |part| part.country.clone());
        let (company_hhi, company_top1, company_top5) =
            concentration_stats(&selected, |part| Some(part.company_key.clone()));
        let mut attendance_hhi = None;
        if let Some(attendance) = attendance_by_meeting_country {
            if let Some(counts) = attendance.get(&meta.label) {
                let total = sum_f64(counts.values().map(|value| *value as f64));
                if total != 0.0 {
                    attendance_hhi = Some(sum_f64(
                        counts.values().map(|value| (*value as f64 / total).powi(2)),
                    ));
                }
            }
        }
        rows.push(ConcentrationRow {
            meeting: meta.label.clone(),
            date: meta.date.clone(),
            country_hhi: country_hhi.map(|value| round_to(value, 4)),
            country_top1: country_top1.map(|value| round_to(value, 3)),
            country_top5: country_top5.map(|value| round_to(value, 3)),
            company_hhi: company_hhi.map(|value| round_to(value, 4)),
            company_top1: company_top1.map(|value| round_to(value, 3)),
            company_top5: company_top5.map(|value| round_to(value, 3)),
            attendance_country_hhi: attendance_hhi.map(|value| round_to(value, 4)),
            docs: round_to(sum_f64(selected.iter().map(|part| part.weight)), 1),
        });
    }
    rows
}

/// One portfolio heatmap row; dynamic columns live in `values` and serialize
/// flattened alongside `key`/`name`/`total`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioRow {
    /// Row grouping key.
    pub key: String,
    /// Row display name.
    pub name: String,
    /// Row weighted total rounded to 1 decimal.
    pub total: f64,
    /// Row-normalized percentages keyed by column value.
    #[serde(flatten)]
    pub values: BTreeMap<String, f64>,
}

impl PortfolioRow {
    /// Row-normalized percentage for a column (0.0 when absent).
    pub fn value(&self, column: &str) -> f64 {
        self.values.get(column).copied().unwrap_or(0.0)
    }
}

/// Row/column weighted counts for spec or WI heatmaps (default top 15 each).
pub fn portfolio_table(
    parts: &[ContributionPart],
    row_by: Dimension,
    col: PortfolioColumn,
) -> (Vec<PortfolioRow>, Vec<String>, Vec<String>) {
    portfolio_table_top(parts, row_by, col, 15, 15)
}

/// Portfolio heatmap rows with explicit top row/column cutoffs.
pub fn portfolio_table_top(
    parts: &[ContributionPart],
    row_by: Dimension,
    col: PortfolioColumn,
    top_rows: usize,
    top_cols: usize,
) -> (Vec<PortfolioRow>, Vec<String>, Vec<String>) {
    let selected = select(parts, true, false, None);
    let mut cell: OrderedMap<OrderedMap<f64>> = OrderedMap::new();
    let mut row_names: HashMap<String, String> = HashMap::new();
    let display = company_display_names_for(selected.iter().copied());
    let mut col_totals: OrderedMap<f64> = OrderedMap::new();
    for part in &selected {
        let row_key = match row_by {
            Dimension::Country => {
                let Some(country) = part.country.as_deref() else {
                    continue;
                };
                country.to_owned()
            }
            Dimension::Company => part.company_key.clone(),
        };
        let columns: Vec<&str> = match col {
            PortfolioColumn::Spec => {
                if part.spec.is_empty() {
                    Vec::new()
                } else {
                    vec![part.spec.as_str()]
                }
            }
            PortfolioColumn::Wi => part
                .wis
                .iter()
                .map(String::as_str)
                .filter(|value| !value.is_empty())
                .collect(),
        };
        for column in columns {
            cell.get_or_insert_with(&row_key, OrderedMap::new)
                .add(column, part.weight);
            col_totals.add(column, part.weight);
        }
        let name = match row_by {
            Dimension::Country => part.country.clone().unwrap_or_default(),
            Dimension::Company => display
                .get(&part.company_key)
                .cloned()
                .unwrap_or_else(|| part.company.clone()),
        };
        row_names.insert(row_key, name);
    }

    let mut ranked_rows: Vec<(String, OrderedMap<f64>, f64)> = cell
        .into_entries()
        .into_iter()
        .map(|(key, columns)| {
            let total = sum_f64(columns.entries.iter().map(|(_, value)| *value));
            (key, columns, total)
        })
        .collect();
    ranked_rows.sort_by(|left, right| right.2.partial_cmp(&left.2).unwrap_or(Ordering::Equal));
    ranked_rows.truncate(top_rows);

    let mut col_entries = col_totals.into_entries();
    col_entries.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    let columns: Vec<String> = col_entries
        .into_iter()
        .take(top_cols)
        .map(|(column, _)| column)
        .collect();

    let mut rows = Vec::with_capacity(ranked_rows.len());
    for (key, counts, raw_total) in ranked_rows {
        let total = if raw_total == 0.0 { 1.0 } else { raw_total };
        let mut values = BTreeMap::new();
        for column in &columns {
            let value = counts.get(column).copied().unwrap_or(0.0);
            values.insert(column.clone(), round_to(100.0 * value / total, 1));
        }
        rows.push(PortfolioRow {
            name: row_names.get(&key).cloned().unwrap_or_else(|| key.clone()),
            key,
            total: round_to(total, 1),
            values,
        });
    }
    let row_keys = rows.iter().map(|row| row.key.clone()).collect();
    (rows, columns, row_keys)
}

/// One co-authorship lift row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CooperationRow {
    /// First key (`a <= b`).
    pub a: String,
    /// Second key.
    pub b: String,
    /// Documents co-authored by both keys.
    pub docs: i64,
    /// Lift rounded to 2 decimals.
    pub lift: f64,
    /// Documents containing the first key (legacy name `meetings_a`).
    pub meetings_a: i64,
    /// Documents containing the second key (legacy name `meetings_b`).
    pub meetings_b: i64,
}

/// Co-authorship lift between countries or companies (clean docs only).
pub fn cooperation_pairs(data: &ContributionData, by: Dimension) -> Vec<CooperationRow> {
    cooperation_pairs_with(data, by, false)
}

/// Co-authorship lift with optional government agency folding (company only).
pub fn cooperation_pairs_with(
    data: &ContributionData,
    by: Dimension,
    group_gov: bool,
) -> Vec<CooperationRow> {
    let mut doc_order: Vec<i64> = Vec::new();
    let mut documents: HashMap<i64, Vec<&ContributionPart>> = HashMap::new();
    for part in &data.parts {
        if !part.clean {
            continue;
        }
        if !documents.contains_key(&part.doc_id) {
            doc_order.push(part.doc_id);
        }
        documents.entry(part.doc_id).or_default().push(part);
    }

    let keys_of = |part: &ContributionPart| -> Option<String> {
        match by {
            Dimension::Country => part.country.clone(),
            Dimension::Company => {
                let key = part.company_key.clone();
                if group_gov {
                    Some(government_group(&key).map_or(key.clone(), str::to_owned))
                } else {
                    Some(key)
                }
            }
        }
    };

    let mut total_docs: i64 = 0;
    let mut presence: OrderedMap<i64> = OrderedMap::new();
    let mut co_order: Vec<(String, String)> = Vec::new();
    let mut co_counts: HashMap<(String, String), i64> = HashMap::new();
    for doc_id in doc_order {
        let Some(parts) = documents.get(&doc_id) else {
            continue;
        };
        let keys: BTreeSet<String> = parts.iter().filter_map(|part| keys_of(part)).collect();
        if keys.len() < 2 {
            continue;
        }
        total_docs += 1;
        let keys: Vec<String> = keys.into_iter().collect();
        for key in &keys {
            presence.add(key, 1);
        }
        for left in 0..keys.len() {
            for right in (left + 1)..keys.len() {
                let pair = (keys[left].clone(), keys[right].clone());
                if !co_counts.contains_key(&pair) {
                    co_order.push(pair.clone());
                }
                *co_counts.entry(pair).or_insert(0) += 1;
            }
        }
    }

    let mut rows = Vec::with_capacity(co_order.len());
    for (a, b) in co_order {
        let count = co_counts.get(&(a.clone(), b.clone())).copied().unwrap_or(0);
        let presence_a = presence.get(&a).copied().unwrap_or(0);
        let presence_b = presence.get(&b).copied().unwrap_or(0);
        let lift = if presence_a != 0 && presence_b != 0 {
            count as f64 * total_docs as f64 / (presence_a as f64 * presence_b as f64)
        } else {
            0.0
        };
        rows.push(CooperationRow {
            a,
            b,
            docs: count,
            lift: round_to(lift, 2),
            meetings_a: presence_a,
            meetings_b: presence_b,
        });
    }
    rows.sort_by(|left, right| {
        right
            .lift
            .partial_cmp(&left.lift)
            .unwrap_or(Ordering::Equal)
    });
    rows
}

/// One rework-intensity row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReworkRow {
    /// Grouping key.
    pub key: String,
    /// Display name.
    pub name: String,
    /// First-seen country (or empty string).
    pub country: String,
    /// Clean weighted documents rounded to 2 decimals.
    pub clean: f64,
    /// Revised weighted documents rounded to 2 decimals.
    pub revised: f64,
    /// Total weighted documents rounded to 2 decimals.
    pub total: f64,
    /// `(total - clean) / clean` rounded to 3 decimals.
    pub ratio: Option<f64>,
}

struct ReworkAggregate {
    clean: f64,
    total: f64,
    country: Option<String>,
}

/// Revision intensity per company (default `min_clean = 10`, `top = 25`).
pub fn rework_table(parts: &[ContributionPart]) -> Vec<ReworkRow> {
    rework_table_with(parts, Dimension::Company, 10.0, 25)
}

/// Revision intensity with explicit grouping, minimum clean weight and top-N.
pub fn rework_table_with(
    parts: &[ContributionPart],
    by: Dimension,
    min_clean: f64,
    top: usize,
) -> Vec<ReworkRow> {
    let mut agg: OrderedMap<ReworkAggregate> = OrderedMap::new();
    let display = company_display_names(parts);
    for part in parts {
        let key = match by {
            Dimension::Country => {
                let Some(country) = part.country.as_deref() else {
                    continue;
                };
                country.to_owned()
            }
            Dimension::Company => part.company_key.clone(),
        };
        let aggregate = agg.get_or_insert_with(&key, || ReworkAggregate {
            clean: 0.0,
            total: 0.0,
            country: part.country.clone(),
        });
        aggregate.total += part.weight;
        if part.clean {
            aggregate.clean += part.weight;
        }
    }
    let mut rows = Vec::new();
    for (key, aggregate) in agg.into_entries() {
        if aggregate.clean < min_clean {
            continue;
        }
        let ratio = if aggregate.clean != 0.0 {
            Some(round_to(
                (aggregate.total - aggregate.clean) / aggregate.clean,
                3,
            ))
        } else {
            None
        };
        rows.push(ReworkRow {
            name: if by == Dimension::Country {
                key.clone()
            } else {
                display.get(&key).cloned().unwrap_or_else(|| key.clone())
            },
            key,
            country: aggregate.country.unwrap_or_default(),
            clean: round_to(aggregate.clean, 2),
            revised: round_to(aggregate.total - aggregate.clean, 2),
            total: round_to(aggregate.total, 2),
            ratio,
        });
    }
    rows.sort_by(|left, right| {
        right
            .ratio
            .unwrap_or(0.0)
            .partial_cmp(&left.ratio.unwrap_or(0.0))
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                right
                    .clean
                    .partial_cmp(&left.clean)
                    .unwrap_or(Ordering::Equal)
            })
    });
    rows.truncate(top);
    rows
}

/// One lifecycle row per meeting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleRow {
    /// Meeting label.
    pub meeting: String,
    /// Meeting date or empty string.
    pub date: String,
    /// Eligible companies present at this meeting.
    pub active_companies: i64,
    /// Eligible companies whose first..last span covers this meeting.
    pub within_span: i64,
    /// Eligible companies whose first contribution is this meeting.
    pub new_companies: i64,
    /// Eligible companies whose last contribution is this meeting.
    pub departing_companies: i64,
    /// Total eligible companies.
    pub eligible_companies: i64,
}

/// Per-meeting company entry/exit counts (default `min_docs = 5`).
pub fn lifecycle_series(parts: &[ContributionPart], meetings: &[MeetingMeta]) -> Vec<LifecycleRow> {
    lifecycle_series_with(parts, meetings, 5.0)
}

/// Per-meeting company entry/exit counts with explicit eligibility threshold.
pub fn lifecycle_series_with(
    parts: &[ContributionPart],
    meetings: &[MeetingMeta],
    min_docs: f64,
) -> Vec<LifecycleRow> {
    let order: HashMap<&str, usize> = meetings
        .iter()
        .enumerate()
        .map(|(index, meta)| (meta.label.as_str(), index))
        .collect();
    let mut totals_weight: OrderedMap<f64> = OrderedMap::new();
    let mut spans: HashMap<String, (usize, usize)> = HashMap::new();
    for part in parts {
        if !part.clean {
            continue;
        }
        let Some(&meeting_index) = order.get(part.meeting.as_str()) else {
            continue;
        };
        totals_weight.add(&part.company_key, part.weight);
        spans
            .entry(part.company_key.clone())
            .and_modify(|span| {
                span.0 = span.0.min(meeting_index);
                span.1 = span.1.max(meeting_index);
            })
            .or_insert((meeting_index, meeting_index));
    }
    let eligible: BTreeSet<String> = totals_weight
        .into_entries()
        .into_iter()
        .filter(|(_, weight)| *weight >= min_docs)
        .map(|(key, _)| key)
        .collect();
    let eligible_companies = i64::try_from(eligible.len()).unwrap_or(i64::MAX);
    let mut rows = Vec::with_capacity(meetings.len());
    for (index, meta) in meetings.iter().enumerate() {
        let within_span = eligible
            .iter()
            .filter(|key| {
                spans
                    .get(*key)
                    .is_some_and(|span| span.0 <= index && index <= span.1)
            })
            .count();
        let present: BTreeSet<&str> = parts
            .iter()
            .filter(|part| part.clean && part.meeting == meta.label)
            .filter(|part| eligible.contains(&part.company_key))
            .map(|part| part.company_key.as_str())
            .collect();
        let new_companies = eligible
            .iter()
            .filter(|key| spans.get(*key).is_some_and(|span| span.0 == index))
            .count();
        let departing = eligible
            .iter()
            .filter(|key| spans.get(*key).is_some_and(|span| span.1 == index))
            .count();
        rows.push(LifecycleRow {
            meeting: meta.label.clone(),
            date: meta.date.clone().unwrap_or_default(),
            active_companies: i64::try_from(present.len()).unwrap_or(i64::MAX),
            within_span: i64::try_from(within_span).unwrap_or(i64::MAX),
            new_companies: i64::try_from(new_companies).unwrap_or(i64::MAX),
            departing_companies: i64::try_from(departing).unwrap_or(i64::MAX),
            eligible_companies,
        });
    }
    rows
}

/// One cross-group footprint row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossGroupRow {
    /// Company key.
    pub key: String,
    /// Display name.
    pub name: String,
    /// Company country (or empty string).
    pub country: String,
    /// SA3 contribution weight rounded to 1 decimal.
    pub sa3_weight: f64,
    /// Distinct non-SA3 groups attended.
    pub other_groups: i64,
    /// Distinct people present outside SA3.
    pub other_people: i64,
    /// Distinct people present in SA3.
    pub sa3_people: i64,
}

/// SA3 contribution weight vs attendance in other 3GPP groups (default top
/// 20, confirmed F2F presence).
pub fn cross_group_footprint(
    parts: &[ContributionPart],
    conn: &Connection,
) -> Result<Vec<CrossGroupRow>, ContributionsError> {
    cross_group_footprint_with(parts, conn, 20, Presence::ConfirmedF2f)
}

/// Cross-group footprint with explicit top-N and presence basis.
pub fn cross_group_footprint_with(
    parts: &[ContributionPart],
    conn: &Connection,
    top: usize,
    presence: Presence,
) -> Result<Vec<CrossGroupRow>, ContributionsError> {
    let presence_sql = presence
        .sql_predicate()
        .map(|fragment| format!("AND {fragment}"))
        .unwrap_or_default();
    let display = company_display_names(parts);
    let mut weights: OrderedMap<f64> = OrderedMap::new();
    let mut countries: HashMap<String, String> = HashMap::new();
    for part in parts {
        if !part.clean {
            continue;
        }
        weights.add(&part.company_key, part.weight);
        countries
            .entry(part.company_key.clone())
            .or_insert_with(|| part.country.clone().unwrap_or_default());
    }
    let mut org_ids: HashMap<String, Vec<i64>> = HashMap::new();
    {
        let mut statement = conn.prepare("SELECT org_id, canonical_name FROM org")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (org_id, org) = row?;
            org_ids.entry(company_key(&org)).or_default().push(org_id);
        }
    }

    let mut entries = weights.into_entries();
    entries.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    let mut rows = Vec::new();
    for (key, weight) in entries {
        if rows.len() >= top {
            break;
        }
        let Some(ids) = org_ids.get(&key).filter(|ids| !ids.is_empty()) else {
            continue;
        };
        let placeholders = vec!["?"; ids.len()].join(",");
        let other_sql = format!(
            "SELECT COUNT(DISTINCT m.group_code), COUNT(DISTINCT a.person_id) \
             FROM attendance a JOIN meeting m ON m.meeting_id = a.meeting_id \
             WHERE a.hiring_org_id IN ({placeholders}) \
             AND m.group_code <> 'SA3' AND m.cancelled = 0 {presence_sql}"
        );
        let (other_groups, other_people): (i64, i64) =
            conn.query_row(&other_sql, params_from_iter(ids.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let sa3_sql = format!(
            "SELECT COUNT(DISTINCT m.group_code), COUNT(DISTINCT a.person_id) \
             FROM attendance a JOIN meeting m ON m.meeting_id = a.meeting_id \
             WHERE a.hiring_org_id IN ({placeholders}) \
             AND m.group_code = 'SA3' AND m.cancelled = 0 {presence_sql}"
        );
        let (_, sa3_people): (i64, i64) =
            conn.query_row(&sa3_sql, params_from_iter(ids.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        rows.push(CrossGroupRow {
            name: display.get(&key).cloned().unwrap_or_else(|| key.clone()),
            country: countries.get(&key).cloned().unwrap_or_default(),
            key,
            sa3_weight: round_to(weight, 1),
            other_groups,
            other_people,
            sa3_people,
        });
    }
    Ok(rows)
}

// --------------------------------------------------------------------------
// Host effect
// --------------------------------------------------------------------------

/// One host-effect row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostEffectRow {
    /// Meeting label.
    pub meeting: String,
    /// Meeting date metadata.
    pub date: Option<String>,
    /// Portal location.
    pub location: Option<String>,
    /// Host country (empty when unknown).
    pub host_country: String,
    /// Portal online flag.
    pub online: Option<i64>,
    /// Clean weighted documents rounded to 1 decimal.
    pub docs: f64,
    /// Clean weighted documents from the host country rounded to 1 decimal.
    pub local_docs: f64,
    /// Local share percent rounded to 1 decimal.
    pub local_doc_share_pct: Option<f64>,
    /// Host country's pooled share at non-host meetings rounded to 1 decimal.
    pub baseline_nonhost_share_pct: Option<f64>,
    /// Local minus baseline in percentage points rounded to 1 decimal.
    pub excess_pp: Option<f64>,
    /// Local / baseline ratio rounded to 2 decimals.
    pub lift_ratio: Option<f64>,
    /// Number of baseline meetings in the nearest up-to-8 window.
    pub n_baseline_meetings: usize,
}

/// Local (host-country) share of clean docs vs the country's own era-matched
/// non-host baseline.
pub fn host_effect(
    data: &ContributionData,
    matched: &BTreeMap<String, AttendanceMeeting>,
) -> Vec<HostEffectRow> {
    const WINDOW_N: usize = 8;
    const MIN_N: usize = 3;
    let selected = select(&data.parts, true, false, None);
    let mut totals_by_meeting: HashMap<String, f64> = HashMap::new();
    let mut country_by_meeting: HashMap<String, HashMap<String, f64>> = HashMap::new();
    for part in &selected {
        *totals_by_meeting.entry(part.meeting.clone()).or_insert(0.0) += part.weight;
        if let Some(country) = part.country.as_deref().filter(|value| !value.is_empty()) {
            *country_by_meeting
                .entry(part.meeting.clone())
                .or_default()
                .entry(country.to_owned())
                .or_insert(0.0) += part.weight;
        }
    }

    struct WorkingRow {
        row: HostEffectRow,
        share: Option<f64>,
    }
    let mut rows: Vec<WorkingRow> = Vec::new();
    for meta in &data.meetings {
        let Some(attendance) = matched.get(&meta.label) else {
            continue;
        };
        let host = location_country(attendance.location.as_deref());
        let total = totals_by_meeting.get(&meta.label).copied().unwrap_or(0.0);
        let local = host
            .and_then(|host| {
                country_by_meeting
                    .get(&meta.label)
                    .and_then(|map| map.get(host))
            })
            .copied()
            .unwrap_or(0.0);
        let share = if total != 0.0 {
            Some(100.0 * local / total)
        } else {
            None
        };
        rows.push(WorkingRow {
            row: HostEffectRow {
                meeting: meta.label.clone(),
                date: meta.date.clone(),
                location: attendance.location.clone(),
                host_country: host.unwrap_or("").to_owned(),
                online: attendance.online,
                docs: round_to(total, 1),
                local_docs: round_to(local, 1),
                local_doc_share_pct: share.map(|value| round_to(value, 1)),
                baseline_nonhost_share_pct: None,
                excess_pp: None,
                lift_ratio: None,
                n_baseline_meetings: 0,
            },
            share,
        });
    }

    let known: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.row.host_country.is_empty())
        .map(|(index, _)| index)
        .collect();
    let position: HashMap<usize, usize> = known
        .iter()
        .enumerate()
        .map(|(known_index, &row_index)| (row_index, known_index))
        .collect();
    for row_index in 0..rows.len() {
        let host = rows[row_index].row.host_country.clone();
        let Some(share) = rows[row_index].share else {
            continue;
        };
        if host.is_empty() {
            continue;
        }
        let mut candidates: Vec<usize> = known
            .iter()
            .copied()
            .filter(|&candidate| rows[candidate].row.host_country != host)
            .collect();
        let row_position = position.get(&row_index).copied().unwrap_or(0);
        candidates.sort_by_key(|&candidate| {
            let candidate_position = position.get(&candidate).copied().unwrap_or(0);
            let distance = row_position.abs_diff(candidate_position);
            (distance, candidate)
        });
        let window: Vec<usize> = candidates.into_iter().take(WINDOW_N).collect();
        rows[row_index].row.n_baseline_meetings = window.len();
        if window.len() < MIN_N {
            continue;
        }
        let base_docs = sum_f64(window.iter().map(|&candidate| {
            let meeting = &rows[candidate].row.meeting;
            country_by_meeting
                .get(meeting)
                .and_then(|map| map.get(&host))
                .copied()
                .unwrap_or(0.0)
        }));
        let base_total = sum_f64(window.iter().map(|&candidate| {
            totals_by_meeting
                .get(&rows[candidate].row.meeting)
                .copied()
                .unwrap_or(0.0)
        }));
        if base_total == 0.0 {
            continue;
        }
        let baseline = 100.0 * base_docs / base_total;
        rows[row_index].row.baseline_nonhost_share_pct = Some(round_to(baseline, 1));
        rows[row_index].row.excess_pp = Some(round_to(share - baseline, 1));
        rows[row_index].row.lift_ratio = if baseline > 0.0 {
            Some(round_to(share / baseline, 2))
        } else {
            None
        };
    }
    rows.into_iter().map(|working| working.row).collect()
}

// --------------------------------------------------------------------------
// Negative host effect
// --------------------------------------------------------------------------

/// Tunable cutoffs for the negative host effect analyses (legacy defaults).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NegativeHostOptions {
    /// Number of largest delegate countries considered.
    pub top_countries: usize,
    /// Nearest non-host meetings in the era-matched baseline window.
    pub baseline_window: usize,
    /// Minimum hosted meetings for an eligible host x delegate cell.
    pub min_hosted: usize,
    /// Minimum baseline meetings for an eligible cell.
    pub min_baseline: usize,
    /// Minimum expected people for country cells.
    pub min_expected: f64,
    /// Minimum expected people for government cells.
    pub min_expected_gov: f64,
    /// Minimum share (percent) for delegates beyond the ten-largest guarantee.
    pub min_delegate_share_pct: f64,
    /// Always keep at least this many largest delegate countries.
    pub min_countries: usize,
}

impl Default for NegativeHostOptions {
    fn default() -> Self {
        Self {
            top_countries: 12,
            baseline_window: 8,
            min_hosted: 2,
            min_baseline: 3,
            min_expected: 30.0,
            min_expected_gov: 5.0,
            min_delegate_share_pct: 2.0,
            min_countries: 10,
        }
    }
}

impl NegativeHostOptions {
    /// All-groups defaults: same cutoffs with `baseline_window = 25`.
    pub fn for_all_groups() -> Self {
        Self {
            baseline_window: 25,
            ..Self::default()
        }
    }
}

/// Chronological meeting input for the negative host effect rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NegativeHostMeeting {
    /// Meeting label.
    pub label: String,
    /// Meeting date (optional).
    pub date: Option<String>,
    /// Known host country.
    pub host_country: String,
    /// Ordered `(owner country, distinct confirmed people)` counts.
    pub people: Vec<(String, i64)>,
    /// Ordered `({"US Gov","UK Gov"}, distinct people)` counts.
    #[serde(default)]
    pub gov_people: Vec<(String, i64)>,
}

fn add_count(entries: &mut Vec<(String, i64)>, key: &str, delta: i64) {
    if let Some((_, value)) = entries.iter_mut().find(|(label, _)| label == key) {
        *value += delta;
    } else {
        entries.push((key.to_owned(), delta));
    }
}

/// One negative host effect host x delegate cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NegativeHostRow {
    /// Host country.
    pub host_country: String,
    /// Delegate country or synthetic government label.
    pub delegate_country: String,
    /// `"country"` or `"gov"`.
    pub delegate_kind: String,
    /// True when no mask reason applies.
    pub eligible: bool,
    /// Semicolon-joined mask reasons (empty when eligible).
    pub mask_reason: String,
    /// Number of hosted meetings.
    pub n_hosted_meetings: usize,
    /// Semicolon-joined hosted meeting labels.
    pub hosted_meetings: String,
    /// Number of baseline meetings (after baseline window selection).
    pub n_baseline_meetings: usize,
    /// Actual non-host people of the delegate at hosted meetings.
    pub actual_people: i64,
    /// Expected people (baseline share * actual non-host total), 1 decimal.
    pub expected_people: Option<f64>,
    /// Baseline people of the delegate.
    pub baseline_people: i64,
    /// Actual share percent rounded to 2 decimals.
    pub actual_share_pct: Option<f64>,
    /// Baseline share percent rounded to 2 decimals.
    pub baseline_share_pct: Option<f64>,
    /// Actual / expected rounded to 3 decimals when eligible.
    pub presence_ratio: Option<f64>,
    /// Actual minus baseline share in pp rounded to 2 decimals when eligible.
    pub deficit_pp: Option<f64>,
}

/// Coverage counters for SA3 and all-groups negative host effect payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NegativeHostCoverage {
    /// Meetings in scope before exclusions.
    pub meetings_total: i64,
    /// Meetings actually used.
    pub meetings_used: i64,
    /// Online meetings excluded.
    pub online: i64,
    /// Unknown-location meetings excluded.
    pub unknown_location: i64,
    /// Unmatched registry meetings (SA3 only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmatched: Option<i64>,
    /// Meetings without confirmed-F2F people excluded.
    pub no_f2f: i64,
}

/// Negative host effect payload (SA3, rows-only or all-groups).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NegativeHostPayload {
    /// Host x delegate rows.
    pub rows: Vec<NegativeHostRow>,
    /// Delegate countries followed by government labels.
    pub delegate_countries: Vec<String>,
    /// Government delegate labels present, fixed US/UK order.
    pub gov_delegates: Vec<String>,
    /// Eligible host countries.
    pub hosts: Vec<String>,
    /// Host countries dropped for having no eligible cell.
    pub excluded_hosts: Vec<String>,
    /// Number of meetings passed to row computation.
    pub meetings_used: usize,
    /// Coverage counters when built through a collection wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<NegativeHostCoverage>,
    /// Selected calendar year (`None` for pooled all-groups overall).
    #[serde(default)]
    pub year: Option<i32>,
}

/// Negative host effect row computation over chronological meetings.
pub fn negative_host_effect_rows(meetings: &[NegativeHostMeeting]) -> NegativeHostPayload {
    negative_host_effect_rows_with(meetings, &NegativeHostOptions::default())
}

/// Negative host effect row computation with explicit cutoffs.
pub fn negative_host_effect_rows_with(
    meetings: &[NegativeHostMeeting],
    options: &NegativeHostOptions,
) -> NegativeHostPayload {
    let mut totals: OrderedMap<i64> = OrderedMap::new();
    for meeting in meetings {
        for (country, people) in &meeting.people {
            if !UNRESOLVED_KEYS.contains(&country.as_str()) {
                totals.add(country, *people);
            }
        }
    }
    let grand_total = {
        let sum: i64 = totals.entries.iter().map(|(_, value)| *value).sum();
        if sum == 0 {
            1
        } else {
            sum
        }
    };
    let mut total_entries = totals.entries.clone();
    total_entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let delegates: Vec<String> = total_entries
        .into_iter()
        .take(options.top_countries)
        .enumerate()
        .filter(|(rank, (_, count))| {
            *rank < options.min_countries
                || 100.0 * *count as f64 / grand_total as f64 >= options.min_delegate_share_pct
        })
        .map(|(_, (country, _))| country)
        .collect();

    let mut gov_totals: OrderedMap<i64> = OrderedMap::new();
    for meeting in meetings {
        for (label, people) in &meeting.gov_people {
            gov_totals.add(label, *people);
        }
    }
    let gov_delegates: Vec<String> = GOV_LABEL_ORDER
        .iter()
        .filter(|label| gov_totals.get(label).copied().unwrap_or(0) != 0)
        .map(|label| (*label).to_owned())
        .collect();

    let mut hosts: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for meeting in meetings {
        if seen.insert(meeting.host_country.clone()) {
            hosts.push(meeting.host_country.clone());
        }
    }
    let hosted_people: HashMap<String, i64> = hosts
        .iter()
        .map(|host| {
            let people: i64 = meetings
                .iter()
                .filter(|meeting| meeting.host_country == *host)
                .map(|meeting| meeting.people.iter().map(|(_, count)| *count).sum::<i64>())
                .sum();
            (host.clone(), people)
        })
        .collect();
    hosts.sort_by(|left, right| {
        let left_count = meetings
            .iter()
            .filter(|meeting| meeting.host_country == *left)
            .count();
        let right_count = meetings
            .iter()
            .filter(|meeting| meeting.host_country == *right)
            .count();
        right_count
            .cmp(&left_count)
            .then_with(|| {
                hosted_people
                    .get(right)
                    .copied()
                    .unwrap_or(0)
                    .cmp(&hosted_people.get(left).copied().unwrap_or(0))
            })
            .then_with(|| left.cmp(right))
    });

    let pooled =
        |pool: &[&NegativeHostMeeting], host: &str| -> (OrderedMap<i64>, i64, OrderedMap<i64>) {
            let mut counts: OrderedMap<i64> = OrderedMap::new();
            let mut nonhost_total: i64 = 0;
            let mut gov_counts: OrderedMap<i64> = OrderedMap::new();
            for meeting in pool {
                for (country, people) in &meeting.people {
                    if UNRESOLVED_KEYS.contains(&country.as_str()) || country == host {
                        continue;
                    }
                    counts.add(country, *people);
                    nonhost_total += *people;
                }
                for (label, people) in &meeting.gov_people {
                    if gov_home(label) == Some(host) {
                        continue;
                    }
                    gov_counts.add(label, *people);
                }
            }
            (counts, nonhost_total, gov_counts)
        };

    let mut rows: Vec<NegativeHostRow> = Vec::new();
    for host in &hosts {
        let hosted_positions: Vec<usize> = meetings
            .iter()
            .enumerate()
            .filter(|(_, meeting)| meeting.host_country == *host)
            .map(|(index, _)| index)
            .collect();
        let candidates: Vec<usize> = meetings
            .iter()
            .enumerate()
            .filter(|(_, meeting)| meeting.host_country != *host)
            .map(|(index, _)| index)
            .collect();
        let mut baseline_positions: BTreeSet<usize> = BTreeSet::new();
        for &index in &hosted_positions {
            let mut nearest = candidates.clone();
            nearest.sort_by_key(|&candidate| (index.abs_diff(candidate), candidate));
            baseline_positions.extend(nearest.into_iter().take(options.baseline_window));
        }
        let hosted: Vec<&NegativeHostMeeting> = hosted_positions
            .iter()
            .map(|&index| &meetings[index])
            .collect();
        let baseline: Vec<&NegativeHostMeeting> = baseline_positions
            .iter()
            .map(|&index| &meetings[index])
            .collect();
        let (actual_counts, actual_total, actual_gov) = pooled(&hosted, host);
        let (base_counts, base_total, base_gov) = pooled(&baseline, host);

        let presence_row =
            |country: &str, kind: &str, cutoff: f64, actual: i64, base: i64| -> NegativeHostRow {
                let actual_share = if actual_total != 0 {
                    Some(100.0 * actual as f64 / actual_total as f64)
                } else {
                    None
                };
                let base_share = if base_total != 0 {
                    Some(100.0 * base as f64 / base_total as f64)
                } else {
                    None
                };
                let expected = base_share.map(|share| share / 100.0 * actual_total as f64);
                let ratio = match expected {
                    Some(expected) if expected != 0.0 => Some(actual as f64 / expected),
                    _ => None,
                };
                let mut reasons: Vec<&str> = Vec::new();
                if country == host || gov_home(country) == Some(host.as_str()) {
                    reasons.push("host_country");
                }
                if hosted.len() < options.min_hosted {
                    reasons.push("few_hosted_meetings");
                }
                if baseline.len() < options.min_baseline {
                    reasons.push("few_baseline_meetings");
                }
                if expected.is_none_or(|value| value < cutoff) {
                    reasons.push("small_expected");
                }
                let eligible = reasons.is_empty();
                NegativeHostRow {
                    host_country: host.clone(),
                    delegate_country: country.to_owned(),
                    delegate_kind: kind.to_owned(),
                    eligible,
                    mask_reason: reasons.join(";"),
                    n_hosted_meetings: hosted.len(),
                    hosted_meetings: hosted
                        .iter()
                        .map(|meeting| meeting.label.as_str())
                        .collect::<Vec<_>>()
                        .join(";"),
                    n_baseline_meetings: baseline.len(),
                    actual_people: actual,
                    expected_people: expected.map(|value| round_to(value, 1)),
                    baseline_people: base,
                    actual_share_pct: actual_share.map(|value| round_to(value, 2)),
                    baseline_share_pct: base_share.map(|value| round_to(value, 2)),
                    presence_ratio: if eligible {
                        ratio.map(|value| round_to(value, 3))
                    } else {
                        None
                    },
                    deficit_pp: if eligible {
                        match (actual_share, base_share) {
                            (Some(actual), Some(base)) => Some(round_to(actual - base, 2)),
                            _ => None,
                        }
                    } else {
                        None
                    },
                }
            };

        for country in &delegates {
            rows.push(presence_row(
                country,
                "country",
                options.min_expected,
                actual_counts.get(country).copied().unwrap_or(0),
                base_counts.get(country).copied().unwrap_or(0),
            ));
        }
        for label in &gov_delegates {
            rows.push(presence_row(
                label,
                "gov",
                options.min_expected_gov,
                actual_gov.get(label).copied().unwrap_or(0),
                base_gov.get(label).copied().unwrap_or(0),
            ));
        }
    }

    let eligible_hosts: Vec<String> = hosts
        .iter()
        .filter(|host| {
            rows.iter()
                .any(|row| row.host_country == **host && row.eligible)
        })
        .cloned()
        .collect();
    let rows: Vec<NegativeHostRow> = rows
        .into_iter()
        .filter(|row| eligible_hosts.contains(&row.host_country))
        .collect();
    let excluded_hosts: Vec<String> = hosts
        .iter()
        .filter(|host| !eligible_hosts.contains(host))
        .cloned()
        .collect();
    let mut delegate_countries = delegates;
    delegate_countries.extend(gov_delegates.iter().cloned());

    NegativeHostPayload {
        rows,
        delegate_countries,
        gov_delegates,
        hosts: eligible_hosts,
        excluded_hosts,
        meetings_used: meetings.len(),
        coverage: None,
        year: None,
    }
}

/// SA3 negative host effect from [`attendance_tables`] (confirmed F2F only).
pub fn negative_host_effect(
    data: &ContributionData,
    att: &AttendanceTables,
    matched: &BTreeMap<String, AttendanceMeeting>,
) -> NegativeHostPayload {
    negative_host_effect_with_options(data, att, matched, &NegativeHostOptions::default())
}

/// SA3 negative host effect with explicit cutoffs.
pub fn negative_host_effect_with_options(
    data: &ContributionData,
    att: &AttendanceTables,
    matched: &BTreeMap<String, AttendanceMeeting>,
    options: &NegativeHostOptions,
) -> NegativeHostPayload {
    let people_by_meeting = &att.by_meeting_people_country;
    let gov_by_meeting = &att.by_meeting_gov_people;
    let mut meetings: Vec<NegativeHostMeeting> = Vec::new();
    let mut online: i64 = 0;
    let mut unknown_location: i64 = 0;
    let mut unmatched: i64 = 0;
    let mut no_f2f: i64 = 0;
    for meta in &data.meetings {
        let Some(attendance) = matched.get(&meta.label) else {
            unmatched += 1;
            continue;
        };
        if attendance.online.is_some_and(|value| value != 0) {
            online += 1;
            continue;
        }
        let Some(host) = location_country(attendance.location.as_deref()) else {
            unknown_location += 1;
            continue;
        };
        let people: Vec<(String, i64)> = people_by_meeting
            .get(&meta.label)
            .map(|counts| {
                counts
                    .iter()
                    .filter(|(country, _)| !UNRESOLVED_KEYS.contains(&country.as_str()))
                    .map(|(country, count)| (country.clone(), *count))
                    .collect()
            })
            .unwrap_or_default();
        if people.is_empty() {
            no_f2f += 1;
            continue;
        }
        let gov_people: Vec<(String, i64)> = gov_by_meeting
            .get(&meta.label)
            .map(|counts| {
                counts
                    .iter()
                    .map(|(label, count)| (label.clone(), *count))
                    .collect()
            })
            .unwrap_or_default();
        meetings.push(NegativeHostMeeting {
            label: meta.label.clone(),
            date: meta.date.clone(),
            host_country: host.to_owned(),
            people,
            gov_people,
        });
    }
    let mut payload = negative_host_effect_rows_with(&meetings, options);
    let meetings_used = i64::try_from(payload.meetings_used).unwrap_or(i64::MAX);
    payload.coverage = Some(NegativeHostCoverage {
        meetings_total: i64::try_from(data.meetings.len()).unwrap_or(i64::MAX),
        meetings_used,
        online,
        unknown_location,
        unmatched: Some(unmatched),
        no_f2f,
    });
    payload
}

/// Raw coverage counters for the all-groups meeting scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AllGroupsCoverage {
    /// Non-cancelled meetings in scope.
    pub meetings_total: i64,
    /// Online meetings excluded.
    pub online: i64,
    /// Unknown-location meetings excluded.
    pub unknown_location: i64,
    /// Meetings without confirmed-F2F people excluded.
    pub no_f2f: i64,
}

/// Usable all-groups meetings plus coverage, globally and per start year.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AllGroupsMeetings {
    /// Chronological usable meetings.
    pub meetings: Vec<NegativeHostMeeting>,
    /// Whole-database coverage counts.
    pub coverage: AllGroupsCoverage,
    /// Per start-year coverage counts (including the empty-year key).
    pub by_year_coverage: BTreeMap<String, AllGroupsCoverage>,
}

/// Scan the full portal database for usable all-groups meetings.
pub fn all_groups_meetings(conn: &Connection) -> Result<AllGroupsMeetings, ContributionsError> {
    let mut by_meeting: HashMap<i64, Vec<(String, i64)>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT m.meeting_id, o.owner_country AS country, \
             COUNT(DISTINCT a.person_id) AS people \
             FROM attendance a \
             JOIN meeting m ON m.meeting_id = a.meeting_id \
             JOIN org_ownership o ON o.org_id = a.hiring_org_id AND o.version = 1 \
             WHERE m.cancelled = 0 AND a.presence_type = 2 AND a.presence_confirmed = 1 \
             GROUP BY m.meeting_id, o.owner_country",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (meeting_id, country, people) = row?;
            let country = display_name(country.as_deref());
            if UNRESOLVED_KEYS.contains(&country.as_str()) || people == 0 {
                continue;
            }
            add_count(by_meeting.entry(meeting_id).or_default(), &country, people);
        }
    }

    let org_group = gov_org_labels(conn)?;
    let mut gov_by_meeting: HashMap<i64, Vec<(String, i64)>> = HashMap::new();
    if !org_group.is_empty() {
        let org_ids: Vec<i64> = org_group.keys().copied().collect();
        let placeholders = vec!["?"; org_ids.len()].join(",");
        // Legacy quirk: this query has no meeting join and no cancelled filter.
        let sql = format!(
            "SELECT DISTINCT a.meeting_id, a.person_id, a.hiring_org_id \
             FROM attendance a \
             WHERE a.presence_type = 2 AND a.presence_confirmed = 1 \
             AND a.hiring_org_id IN ({placeholders})"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(org_ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut gov_sets: HashMap<i64, BTreeMap<&'static str, BTreeSet<i64>>> = HashMap::new();
        for row in rows {
            let (meeting_id, person_id, org_id) = row?;
            let Some(&label) = org_group.get(&org_id) else {
                continue;
            };
            gov_sets
                .entry(meeting_id)
                .or_default()
                .entry(label)
                .or_default()
                .insert(person_id);
        }
        for (meeting_id, groups) in gov_sets {
            let entry = gov_by_meeting.entry(meeting_id).or_default();
            for (label, people) in groups {
                add_count(
                    entry,
                    label,
                    i64::try_from(people.len()).unwrap_or(i64::MAX),
                );
            }
        }
    }

    let mut meetings_with_ids: Vec<(NegativeHostMeeting, i64)> = Vec::new();
    let mut total: i64 = 0;
    let mut online: i64 = 0;
    let mut unknown_location: i64 = 0;
    let mut no_f2f: i64 = 0;
    let mut by_year_coverage: BTreeMap<String, AllGroupsCoverage> = BTreeMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT meeting_id, title, short_title, start_date, location, online \
             FROM meeting WHERE cancelled = 0",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })?;
        for row in rows {
            let (meeting_id, title, short_title, start_date, location, online_flag) = row?;
            total += 1;
            let year_key: String = start_date
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(4)
                .collect();
            let bucket = by_year_coverage.entry(year_key).or_default();
            bucket.meetings_total += 1;
            if online_flag.is_some_and(|value| value != 0) {
                online += 1;
                bucket.online += 1;
                continue;
            }
            let Some(host) = location_country(location.as_deref()) else {
                unknown_location += 1;
                bucket.unknown_location += 1;
                continue;
            };
            let people = by_meeting.get(&meeting_id).cloned().unwrap_or_default();
            if people.is_empty() {
                no_f2f += 1;
                bucket.no_f2f += 1;
                continue;
            }
            let label = match short_title.filter(|text| !text.is_empty()) {
                Some(short) => short,
                None => match title.filter(|text| !text.is_empty()) {
                    Some(title) => title,
                    None => format!("meeting#{meeting_id}"),
                },
            };
            let gov_people = gov_by_meeting.get(&meeting_id).cloned().unwrap_or_default();
            meetings_with_ids.push((
                NegativeHostMeeting {
                    label,
                    date: start_date,
                    host_country: host.to_owned(),
                    people,
                    gov_people,
                },
                meeting_id,
            ));
        }
    }
    meetings_with_ids.sort_by(|left, right| {
        let left_date = left.0.date.clone().unwrap_or_default();
        let right_date = right.0.date.clone().unwrap_or_default();
        left_date
            .cmp(&right_date)
            .then_with(|| left.1.cmp(&right.1))
    });
    let meetings = meetings_with_ids
        .into_iter()
        .map(|(meeting, _)| meeting)
        .collect();
    Ok(AllGroupsMeetings {
        meetings,
        coverage: AllGroupsCoverage {
            meetings_total: total,
            online,
            unknown_location,
            no_f2f,
        },
        by_year_coverage,
    })
}

/// Build an all-groups payload from already-scanned meetings and coverage.
pub fn all_groups_payload(
    meetings: &[NegativeHostMeeting],
    coverage: &AllGroupsCoverage,
    year: Option<i32>,
    options: &NegativeHostOptions,
) -> NegativeHostPayload {
    let mut payload = negative_host_effect_rows_with(meetings, options);
    let meetings_used = i64::try_from(payload.meetings_used).unwrap_or(i64::MAX);
    payload.coverage = Some(NegativeHostCoverage {
        meetings_total: coverage.meetings_total,
        meetings_used,
        online: coverage.online,
        unknown_location: coverage.unknown_location,
        unmatched: None,
        no_f2f: coverage.no_f2f,
    });
    payload.year = year;
    payload
}

/// `(overall, by_year)` payloads from one DB pass.
pub fn all_groups_payloads(
    conn: &Connection,
    options: &NegativeHostOptions,
) -> Result<(NegativeHostPayload, BTreeMap<i32, NegativeHostPayload>), ContributionsError> {
    let scan = all_groups_meetings(conn)?;
    let overall = all_groups_payload(&scan.meetings, &scan.coverage, None, options);
    let mut by_year = BTreeMap::new();
    for year_key in scan
        .by_year_coverage
        .keys()
        .filter(|key| key.len() == 4 && key.chars().all(|ch| ch.is_ascii_digit()))
    {
        let subset: Vec<NegativeHostMeeting> = scan
            .meetings
            .iter()
            .filter(|meeting| {
                meeting
                    .date
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(4)
                    .eq(year_key.chars())
            })
            .cloned()
            .collect();
        if subset.is_empty() {
            continue;
        }
        let Ok(year) = year_key.parse::<i32>() else {
            continue;
        };
        let coverage = &scan.by_year_coverage[year_key];
        by_year.insert(
            year,
            all_groups_payload(&subset, coverage, Some(year), options),
        );
    }
    Ok((overall, by_year))
}

/// Negative host effect over all 3GPP groups (pooled, or one calendar year).
pub fn negative_host_effect_all_groups(
    conn: &Connection,
    year: Option<i32>,
) -> Result<NegativeHostPayload, ContributionsError> {
    negative_host_effect_all_groups_with_options(conn, year, &NegativeHostOptions::for_all_groups())
}

/// All-groups negative host effect with explicit cutoffs.
pub fn negative_host_effect_all_groups_with_options(
    conn: &Connection,
    year: Option<i32>,
    options: &NegativeHostOptions,
) -> Result<NegativeHostPayload, ContributionsError> {
    let scan = all_groups_meetings(conn)?;
    let Some(year) = year else {
        return Ok(all_groups_payload(
            &scan.meetings,
            &scan.coverage,
            None,
            options,
        ));
    };
    let year_key = year.to_string();
    let subset: Vec<NegativeHostMeeting> = scan
        .meetings
        .iter()
        .filter(|meeting| {
            meeting
                .date
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(4)
                .eq(year_key.chars())
        })
        .cloned()
        .collect();
    let coverage = scan
        .by_year_coverage
        .get(&year_key)
        .cloned()
        .unwrap_or_default();
    Ok(all_groups_payload(&subset, &coverage, Some(year), options))
}

/// Per-calendar-year negative host effect over all 3GPP groups.
pub fn negative_host_effect_all_groups_by_year(
    conn: &Connection,
) -> Result<BTreeMap<i32, NegativeHostPayload>, ContributionsError> {
    negative_host_effect_all_groups_by_year_with_options(
        conn,
        &NegativeHostOptions::for_all_groups(),
    )
}

/// Per-calendar-year all-groups negative host effect with explicit cutoffs.
pub fn negative_host_effect_all_groups_by_year_with_options(
    conn: &Connection,
    options: &NegativeHostOptions,
) -> Result<BTreeMap<i32, NegativeHostPayload>, ContributionsError> {
    Ok(all_groups_payloads(conn, options)?.1)
}

/// `(overall, by_year)` all-groups payloads from one DB pass.
pub fn negative_host_effect_all_groups_with_by_year(
    conn: &Connection,
) -> Result<(NegativeHostPayload, BTreeMap<i32, NegativeHostPayload>), ContributionsError> {
    negative_host_effect_all_groups_with_by_year_and_options(
        conn,
        &NegativeHostOptions::for_all_groups(),
    )
}

/// `(overall, by_year)` all-groups payloads with explicit cutoffs.
pub fn negative_host_effect_all_groups_with_by_year_and_options(
    conn: &Connection,
    options: &NegativeHostOptions,
) -> Result<(NegativeHostPayload, BTreeMap<i32, NegativeHostPayload>), ContributionsError> {
    all_groups_payloads(conn, options)
}
