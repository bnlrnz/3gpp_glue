//! Stats snapshot normalization into canonical facts tables (P4-06).
//!
//! Ports `gpp_stats/ingest/normalize.py`: reads the raw portal snapshots
//! (`meetings.json` plus numerically sorted `part_<digits>.json` files),
//! clears only the canonical facts tables in the legacy delete order and
//! rebuilds `meeting`, `person`, `org`, `org_alias`, `org_ownership` and
//! `attendance`.
//!
//! [`ingest_raw_dir`] wraps the normalization in P4-02's
//! [`crate::db::rebuild_stats_database`] staging flow so `snapshot` and
//! `fetch_log` rows survive, validation and atomic replacement are handled and
//! any failure leaves the canonical database and its existing `.bak` untouched.
//! [`normalize_into_connection`] provides the same normalization inside one
//! transaction on an existing connection (for tests or staged databases) and
//! also preserves `snapshot`/`fetch_log`.
//!
//! Legacy semantics preserved deliberately:
//!
//! - Only part files whose numeric id exists in `meetings.json` are ingested;
//!   meetings without a part file are not inserted (they are reported as
//!   skipped/warnings).
//! - `.NET` dates become UTC ISO-8601 (`+00:00`, microseconds when nonzero);
//!   values not matching `/Date(...)/` are stored verbatim. Empty/missing
//!   dates stay `NULL`.
//! - `group_code` strips `"3GPP"` and every space from `TB`, else `"OTHER"`.
//! - Role names are trimmed/lowercased for the exact legacy role map, else
//!   `"other"`.
//! - Online meetings force `presence_type = 1` even when a snapshot row carries
//!   `PresenceType = 2`; downstream `confirmed_f2f` still requires both
//!   `presence_type = 2` and `presence_confirmed = 1`.
//! - `presence_confirmed` follows Python truthiness of `PresenceStatus`
//!   (`"0"` is truthy, `0`, `false`, `null`, `""`, `[]` and `{}` are falsy).
//! - Org ids and alias ids are sequential from 1 in first-seen order; each new
//!   org stores one alias (`normalize_name(canonical_name)`, `seen_count = 0`,
//!   `source = "portal"`). The org registration country is the first-seen
//!   hiring country.
//! - Ownership rows are inserted deterministically for versions `0` then `1`
//!   in ascending org id order, with `decided_at` injected or now UTC and
//!   `decided_by = "ingest"`. Unresolved v1 orgs store `owner_country = NULL`.
//!
//! Meeting `StartDate`/`EndDate` also pass through the `.NET` date parser, as
//! required for canonical date columns; plain portal date strings remain
//! verbatim. Unlike the legacy dict comprehension, missing or non-integer
//! `Id` entries in `meetings.json` return a typed error; duplicate `Id`s keep
//! the later entry and add a warning.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::db::{rebuild_stats_database, StatsDbError};
use crate::resolve::{normalize_name, ResolveError, Resolver};
use crate::schema::ensure_stats_schema;

/// Legacy default page size used for the participant truncation heuristic.
pub const DEFAULT_RESULTS_PER_PAGE: usize = 1000;

/// Highest ownership resolution version (P4-03 resolves versions 0 and 1).
pub const MAX_RESOLUTION_VERSION: i64 = 1;

/// Canonical fact tables cleared before each normalization, in legacy order.
const FACT_TABLES: [&str; 6] = [
    "attendance",
    "org_ownership",
    "org_alias",
    "org",
    "person",
    "meeting",
];

/// Ownership resolution versions inserted on every ingest, in legacy order.
const OWNERSHIP_VERSIONS: [i64; 2] = [0, 1];

static DOTNET_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/Date\((-?\d+)([+-]\d{4})?\)/").expect("valid .NET date regex"));

/// Typed errors from raw snapshot loading and canonical normalization.
#[derive(Debug, Error)]
pub enum IngestError {
    /// Filesystem failure with the affected path.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path being read or inspected.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// Raw directory exists but is not a directory.
    #[error("raw path is not a directory: {path}")]
    NotDirectory {
        /// Offending raw path.
        path: PathBuf,
    },

    /// The required `meetings.json` snapshot is missing.
    #[error("missing meetings snapshot {path}")]
    MissingMeetings {
        /// Expected `meetings.json` path.
        path: PathBuf,
    },

    /// A JSON file could not be parsed.
    #[error("malformed JSON in {path}: {message}")]
    MalformedJson {
        /// File containing malformed JSON.
        path: PathBuf,
        /// Parser error message.
        message: String,
    },

    /// JSON was valid but had an invalid raw-snapshot shape or field.
    #[error("invalid raw snapshot data in {path}: {message}")]
    InvalidRaw {
        /// File with invalid data.
        path: PathBuf,
        /// Description of the invalid shape or field.
        message: String,
    },

    /// Atomic rebuild, validation, backup or publish failure.
    #[error(transparent)]
    Db(#[from] StatsDbError),

    /// SQLite query/write failure.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    /// Resolution pipeline failure.
    #[error(transparent)]
    Resolve(#[from] ResolveError),
}

/// Options for raw snapshot normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestOptions {
    /// Participant count at or above which a meeting is marked `truncated`.
    pub results_per_page: usize,
    /// Injected UTC timestamp for ownership `decided_at` (defaults to now).
    pub decided_at: Option<DateTime<Utc>>,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            results_per_page: DEFAULT_RESULTS_PER_PAGE,
            decided_at: None,
        }
    }
}

/// Counts and warnings from one canonical normalization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestOutcome {
    /// Meeting rows inserted (meetings with matching part files).
    pub meetings: usize,
    /// Unique person rows inserted across all meeting participants.
    pub persons: usize,
    /// Org rows inserted (first-seen hiring/representing organisations).
    pub orgs: usize,
    /// Org alias rows inserted (one per org in the legacy schema).
    pub aliases: usize,
    /// Ownership rows inserted across versions 0 and 1 (`2 * orgs`).
    pub ownership_rows: usize,
    /// Participant attendance rows processed (legacy `stats["attendance"]`).
    pub attendance: usize,
    /// Inserted meetings whose status is `Cancelled`.
    pub cancelled: usize,
    /// Inserted meetings whose participant count reached `results_per_page`.
    pub truncated: usize,
    /// Part files skipped because their meeting id is absent from `meetings.json`.
    pub skipped_parts: usize,
    /// Meetings in `meetings.json` without a matching part file.
    pub skipped_meetings: usize,
    /// Version 1 ownership rows with an owner country (portal/evidence based).
    pub resolved: usize,
    /// Version 1 ownership rows left unresolved (`owner_country IS NULL`).
    pub unresolved: usize,
    /// Deterministic skip/duplicate warnings collected while ingesting.
    pub warnings: Vec<String>,
}

/// Atomically rebuilds the canonical Stats database from raw portal snapshots.
///
/// Raw files are normalized into a staged copy of `canonical_path` (preserving
/// existing `snapshot` and `fetch_log` rows), validated and atomically
/// published with the previous database retained as `<canonical>.bak`. On any
/// raw, resolution or database error the canonical database and any existing
/// backup are left untouched.
pub fn ingest_raw_dir(
    canonical_path: impl AsRef<Path>,
    raw_dir: impl AsRef<Path>,
    resolver: &Resolver,
    options: &IngestOptions,
) -> Result<IngestOutcome, IngestError> {
    let raw_dir = raw_dir.as_ref();
    let canonical_path = canonical_path.as_ref();
    let mut outcome: Option<IngestOutcome> = None;
    let mut failure: Option<IngestError> = None;

    let rebuild = rebuild_stats_database(canonical_path, |stage| {
        let attempt = (|| -> Result<IngestOutcome, IngestError> {
            let mut conn = glue_core::db::open(stage).map_err(StatsDbError::from)?;
            ensure_stats_schema(&mut conn).map_err(StatsDbError::from)?;
            normalize_into_connection(&conn, raw_dir, resolver, options)
        })();
        match attempt {
            Ok(result) => {
                outcome = Some(result);
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                failure = Some(error);
                Err(StatsDbError::Build(message))
            }
        }
    });

    match rebuild {
        Ok(_) => outcome.ok_or_else(|| {
            IngestError::Db(StatsDbError::Build(
                "stats ingest completed without an outcome".to_owned(),
            ))
        }),
        Err(error) => match failure.take() {
            Some(ingest_error) => Err(ingest_error),
            None => Err(IngestError::Db(error)),
        },
    }
}

/// Normalizes raw portal snapshots into an existing canonical connection.
///
/// All canonical fact tables are cleared and rebuilt inside one transaction;
/// `snapshot` and `fetch_log` rows are preserved. Any error rolls back the
/// transaction so previously stored facts remain intact.
pub fn normalize_into_connection(
    conn: &Connection,
    raw_dir: impl AsRef<Path>,
    resolver: &Resolver,
    options: &IngestOptions,
) -> Result<IngestOutcome, IngestError> {
    let raw_dir = raw_dir.as_ref();
    let meetings_path = raw_dir.join("meetings.json");
    match fs::metadata(raw_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(IngestError::NotDirectory {
                path: raw_dir.to_path_buf(),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(IngestError::MissingMeetings {
                path: meetings_path,
            });
        }
        Err(source) => {
            return Err(IngestError::Io {
                path: raw_dir.to_path_buf(),
                source,
            });
        }
    }

    let mut warnings = Vec::new();
    let meetings = load_meetings(&meetings_path, &mut warnings)?;
    let part_files = scan_part_files(raw_dir, &mut warnings)?;

    let mut outcome = IngestOutcome::default();
    let tx = conn.unchecked_transaction()?;
    {
        let conn: &Connection = &tx;
        for table in FACT_TABLES {
            conn.execute(&format!("DELETE FROM {table}"), [])?;
        }

        let mut insert_meeting = conn.prepare_cached(
            "INSERT OR REPLACE INTO meeting(meeting_id, tb_id, tb, group_code, type, \
             title, short_title, start_date, end_date, location, online, doc_count, \
             cancelled, truncated, f2f_reported, weight) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        )?;
        let mut insert_attendance = conn.prepare_cached(
            "INSERT OR REPLACE INTO attendance(participant_id, person_id, meeting_id, \
             hiring_org_id, representing_org_id, role_raw, role_class, presence_type, \
             presence_confirmed, registered_at, confirmed_at, registration_country, \
             legacy_owner_country, resolution_version) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        )?;

        let mut org_ids: HashMap<String, i64> = HashMap::new();
        let mut orgs: Vec<OrgRow> = Vec::new();
        let mut part_ids_seen: HashSet<i64> = HashSet::new();
        let mut person_order: Vec<i64> = Vec::new();
        let mut people: HashMap<i64, PersonAccumulator> = HashMap::new();

        for (numeric_id, part_name, path) in &part_files {
            let meeting_id = i64::try_from(*numeric_id).ok();
            let Some(meeting) = meeting_id.and_then(|id| meetings.get(&id)) else {
                outcome.skipped_parts += 1;
                warnings.push(format!(
                    "part file {part_name} skipped: meeting {numeric_id} not present in meetings.json"
                ));
                continue;
            };
            let meeting_id = meeting_id.expect("meeting id fit i64 when lookup succeeded");
            part_ids_seen.insert(meeting_id);

            let text = fs::read_to_string(path).map_err(|source| IngestError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let parsed: Value =
                serde_json::from_str(&text).map_err(|error| IngestError::MalformedJson {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                })?;
            let Value::Array(participants) = parsed else {
                return Err(IngestError::InvalidRaw {
                    path: path.to_path_buf(),
                    message: "participants snapshot must be a JSON array".to_owned(),
                });
            };

            let tb = meeting.get("TB").and_then(Value::as_str);
            let group_code = group_code(tb);
            let online = meeting
                .get("Location")
                .and_then(Value::as_str)
                .is_some_and(|location| location.trim().to_lowercase() == "online");
            let cancelled =
                i64::from(meeting.get("Status").and_then(Value::as_str) == Some("Cancelled"));
            let truncated = i64::from(participants.len() >= options.results_per_page);
            let start_date = parse_json_dotnet_date(meeting.get("StartDate"));
            let end_date = parse_json_dotnet_date(meeting.get("EndDate"));
            let meeting_type = meeting.get("Type").and_then(Value::as_str);
            let weight = meeting_weight(resolver, meeting_type, online);

            insert_meeting.execute(params![
                meeting_id,
                sql_value(meeting.get("TBId")),
                sql_value(meeting.get("TB")),
                group_code,
                sql_value(meeting.get("Type")),
                sql_value(meeting.get("Title")),
                sql_value(meeting.get("ShortTitle")),
                start_date.as_deref(),
                end_date.as_deref(),
                sql_value(meeting.get("Location")),
                i64::from(online),
                sql_value(meeting.get("DocCount")),
                cancelled,
                truncated,
                sql_value(meeting.get("Attendeesf2f")),
                weight,
            ])?;

            outcome.meetings += 1;
            if cancelled == 1 {
                outcome.cancelled += 1;
            }
            if truncated == 1 {
                outcome.truncated += 1;
            }
            let person_start_date = start_date.as_deref().unwrap_or("");

            for (index, delegate_value) in participants.iter().enumerate() {
                let Value::Object(delegate) = delegate_value else {
                    return Err(IngestError::InvalidRaw {
                        path: path.to_path_buf(),
                        message: format!("participant entry {index} is not an object"),
                    });
                };

                let hiring = child_object(delegate, "HiringOrganisation");
                let representing = child_object(delegate, "RepresentingOrganisation");
                let short_name = hiring
                    .and_then(|object| truthy_text(object.get("ShortName")))
                    .or_else(|| hiring.and_then(|object| truthy_text(object.get("Name"))))
                    .unwrap_or_else(|| "UNKNOWN".to_owned());
                let country = organisation_country(hiring);
                let hiring_org_id = ensure_org(
                    &short_name,
                    country.as_deref(),
                    &mut org_ids,
                    &mut orgs,
                    conn,
                )?;

                let representing_name = representing
                    .and_then(|object| truthy_text(object.get("ShortName")))
                    .or_else(|| representing.and_then(|object| truthy_text(object.get("Name"))))
                    .unwrap_or_else(|| short_name.clone());
                let representing_country = organisation_country(representing);
                let representing_org_id = ensure_org(
                    &representing_name,
                    representing_country.as_deref(),
                    &mut org_ids,
                    &mut orgs,
                    conn,
                )?;

                let person_raw = if json_truthy(delegate.get("PersonId")) {
                    delegate.get("PersonId")
                } else {
                    delegate.get("ParticipantId")
                };
                let Some(person_id) = person_raw.and_then(json_id_i64) else {
                    return Err(IngestError::InvalidRaw {
                        path: path.to_path_buf(),
                        message: format!(
                            "participant entry {index} is missing PersonId/ParticipantId"
                        ),
                    });
                };

                let first = trimmed_python_text(delegate.get("Firstname"));
                let last = trimmed_python_text(delegate.get("Lastname"));
                match people.get_mut(&person_id) {
                    Some(person) => {
                        person.observe(&first, &last, person_start_date);
                    }
                    None => {
                        person_order.push(person_id);
                        let mut person = PersonAccumulator::default();
                        person.observe(&first, &last, person_start_date);
                        people.insert(person_id, person);
                    }
                }

                let role_map = child_object(delegate, "Role");
                let role_raw = role_map.and_then(|object| optional_text(object.get("Name")));
                let role_class = role_class(role_raw.as_deref());
                let presence_type = if online {
                    SqlValue::Integer(1)
                } else {
                    sql_value(delegate.get("PresenceType"))
                };
                let presence_confirmed = i64::from(json_truthy(delegate.get("PresenceStatus")));
                let registered_at = parse_json_dotnet_date(delegate.get("RegistrationDate"));
                let confirmed_at =
                    parse_json_dotnet_date(delegate.get("LastPresenceConfirmationDate"));
                let registration_country = resolver.canonical_country(country.as_deref());
                let legacy_raw = match resolver.legacy_map().get(&short_name) {
                    Some(mapped) => Some(mapped.as_str()),
                    None => country.as_deref(),
                };
                let legacy_owner_country = resolver.canonical_country(legacy_raw);

                insert_attendance.execute(params![
                    sql_value(delegate.get("ParticipantId")),
                    person_id,
                    meeting_id,
                    hiring_org_id,
                    representing_org_id,
                    role_raw.as_deref(),
                    role_class,
                    presence_type,
                    presence_confirmed,
                    registered_at.as_deref(),
                    confirmed_at.as_deref(),
                    registration_country.as_deref(),
                    legacy_owner_country.as_deref(),
                    MAX_RESOLUTION_VERSION,
                ])?;
                outcome.attendance += 1;
            }
        }

        let mut skipped_ids: Vec<i64> = meetings
            .keys()
            .copied()
            .filter(|meeting_id| !part_ids_seen.contains(meeting_id))
            .collect();
        skipped_ids.sort_unstable();
        outcome.skipped_meetings = skipped_ids.len();
        for meeting_id in skipped_ids {
            warnings.push(format!(
                "meeting {meeting_id} skipped: no matching part_{meeting_id}.json"
            ));
        }

        let mut insert_person = conn.prepare_cached(
            "INSERT OR REPLACE INTO person(person_id, display, first_seen, last_seen) \
             VALUES (?1,?2,?3,?4)",
        )?;
        for person_id in &person_order {
            if let Some(person) = people.get(person_id) {
                insert_person.execute(params![
                    *person_id,
                    person.display.as_deref(),
                    person.first_seen.as_deref(),
                    person.last_seen.as_deref(),
                ])?;
            }
        }
        outcome.persons = person_order.len();
        outcome.orgs = orgs.len();
        outcome.aliases = orgs.len();

        let decided_at = format_decision_time(
            options
                .decided_at
                .unwrap_or_else(|| DateTime::<Utc>::from(std::time::SystemTime::now())),
        );
        let mut insert_ownership = conn.prepare_cached(
            "INSERT OR REPLACE INTO org_ownership(org_id, version, ultimate_org_id, \
             registration_country, owner_country, worker_country, method, confidence, \
             evidence_url, decided_at, decided_by) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        )?;
        for version in OWNERSHIP_VERSIONS {
            for org in &orgs {
                let resolution = resolver.resolve(
                    version,
                    &org.canonical_name,
                    org.registration_country.as_deref(),
                )?;
                if version == 1 {
                    if resolution.owner_country.is_some() {
                        outcome.resolved += 1;
                    } else {
                        outcome.unresolved += 1;
                    }
                }
                insert_ownership.execute(params![
                    org.org_id,
                    version,
                    SqlValue::Null,
                    resolution.registration_country.as_deref(),
                    resolution.owner_country.as_deref(),
                    SqlValue::Null,
                    resolution.method.as_str(),
                    resolution.confidence,
                    SqlValue::Null,
                    decided_at.as_str(),
                    "ingest",
                ])?;
                outcome.ownership_rows += 1;
            }
        }
    }
    tx.commit()?;

    outcome.warnings = warnings;
    Ok(outcome)
}

#[derive(Debug)]
struct OrgRow {
    org_id: i64,
    canonical_name: String,
    registration_country: Option<String>,
}

#[derive(Debug, Default)]
struct PersonAccumulator {
    display: Option<String>,
    first_seen: Option<String>,
    last_seen: Option<String>,
}

impl PersonAccumulator {
    fn observe(&mut self, first: &str, last: &str, start_date: &str) {
        if self.display.is_none() && (!first.is_empty() || !last.is_empty()) {
            self.display = Some(format!("{first} {last}").trim().to_owned());
        }
        if !start_date.is_empty() {
            match &self.first_seen {
                Some(current) if current.as_str() <= start_date => {}
                _ => self.first_seen = Some(start_date.to_owned()),
            }
            match &self.last_seen {
                Some(current) if current.as_str() >= start_date => {}
                _ => self.last_seen = Some(start_date.to_owned()),
            }
        }
    }
}

fn ensure_org(
    short_name: &str,
    country: Option<&str>,
    org_ids: &mut HashMap<String, i64>,
    orgs: &mut Vec<OrgRow>,
    conn: &Connection,
) -> Result<i64, rusqlite::Error> {
    if let Some(&org_id) = org_ids.get(short_name) {
        return Ok(org_id);
    }
    let org_id = i64::try_from(org_ids.len() + 1).unwrap_or(i64::MAX);
    org_ids.insert(short_name.to_owned(), org_id);
    conn.prepare_cached("INSERT INTO org(org_id, canonical_name, kind) VALUES (?1,?2,?3)")?
        .execute(params![org_id, short_name, "unknown"])?;
    conn.prepare_cached(
        "INSERT INTO org_alias(alias_id, raw_name_norm, org_id, seen_count, source) \
         VALUES (?1,?2,?3,0,'portal')",
    )?
    .execute(params![org_id, normalize_name(short_name), org_id])?;
    orgs.push(OrgRow {
        org_id,
        canonical_name: short_name.to_owned(),
        registration_country: country.map(str::to_owned),
    });
    Ok(org_id)
}

fn load_meetings(
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<HashMap<i64, Map<String, Value>>, IngestError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Err(IngestError::MissingMeetings {
                path: path.to_path_buf(),
            });
        }
        Err(source) => {
            return Err(IngestError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let parsed: Value =
        serde_json::from_str(&text).map_err(|error| IngestError::MalformedJson {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    let Value::Array(entries) = parsed else {
        return Err(IngestError::InvalidRaw {
            path: path.to_path_buf(),
            message: "meetings.json must be a JSON array".to_owned(),
        });
    };

    let mut meetings = HashMap::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let Value::Object(meeting) = entry else {
            return Err(IngestError::InvalidRaw {
                path: path.to_path_buf(),
                message: format!("meeting entry {index} is not an object"),
            });
        };
        let Some(meeting_id) = meeting.get("Id").and_then(json_id_i64) else {
            return Err(IngestError::InvalidRaw {
                path: path.to_path_buf(),
                message: format!("meeting entry {index} is missing integer Id"),
            });
        };
        if meetings.contains_key(&meeting_id) {
            warnings.push(format!(
                "meetings.json duplicate Id {meeting_id}: later entry replaces earlier entry"
            ));
        }
        meetings.insert(meeting_id, meeting);
    }
    Ok(meetings)
}

type PartFile = (i128, String, PathBuf);

fn scan_part_files(
    raw_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Vec<PartFile>, IngestError> {
    let entries = fs::read_dir(raw_dir).map_err(|source| IngestError::Io {
        path: raw_dir.to_path_buf(),
        source,
    })?;
    let mut parts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| IngestError::Io {
            path: raw_dir.to_path_buf(),
            source,
        })?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("part_") else {
            continue;
        };
        let Some(digits) = rest.strip_suffix(".json") else {
            continue;
        };
        if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        match digits.parse::<i128>() {
            Ok(numeric) => parts.push((numeric, name.to_owned(), entry.path())),
            Err(_) => warnings.push(format!(
                "part file {name} skipped: meeting id does not fit numeric range"
            )),
        }
    }
    parts.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    Ok(parts)
}

fn group_code(tb: Option<&str>) -> String {
    let Some(tb) = tb.filter(|value| !value.is_empty()) else {
        return "OTHER".to_owned();
    };
    let code = tb.replace("3GPP", "").replace(' ', "").trim().to_owned();
    if code.is_empty() {
        "OTHER".to_owned()
    } else {
        code
    }
}

fn role_class(role: Option<&str>) -> &'static str {
    match role.unwrap_or("").trim().to_lowercase().as_str() {
        "delegate" => "delegate",
        "staff" => "staff",
        "chair" => "chair",
        "vice chair" => "vice_chair",
        "subgroup chair" => "subgroup_chair",
        "secretary" => "secretary",
        _ => "other",
    }
}

fn meeting_class(meeting_type: Option<&str>, online: bool) -> &'static str {
    if online {
        return "e_meeting";
    }
    match meeting_type {
        Some("AH") => "ad_hoc",
        Some("WS") => "working_group",
        Some("OR") => "plenary",
        _ => "working_group",
    }
}

fn meeting_weight(resolver: &Resolver, meeting_type: Option<&str>, online: bool) -> f64 {
    let weights = resolver.labels().meeting_weights();
    if meeting_type == Some("AH") || online {
        let ad_hoc = weights.get("ad_hoc").copied().unwrap_or(0.5);
        let e_meeting = weights.get("e_meeting").copied().unwrap_or(0.5);
        ad_hoc.min(e_meeting)
    } else {
        weights
            .get(meeting_class(meeting_type, online))
            .copied()
            .unwrap_or(1.0)
    }
}

fn parse_json_dotnet_date(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => parse_dotnet_date(raw),
        Some(other) => Some(value_to_text(other)),
    }
}

fn parse_dotnet_date(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let Some(captures) = DOTNET_DATE_RE.captures(raw) else {
        return Some(raw.to_owned());
    };
    let Some(Ok(milliseconds)) = captures.get(1).map(|m| m.as_str().parse::<i64>()) else {
        return Some(raw.to_owned());
    };
    let Some(timestamp) = DateTime::<Utc>::from_timestamp_millis(milliseconds) else {
        return Some(raw.to_owned());
    };
    Some(format_python_iso(timestamp))
}

fn format_python_iso(timestamp: DateTime<Utc>) -> String {
    if timestamp.timestamp_subsec_nanos() == 0 {
        timestamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        timestamp.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

fn format_decision_time(timestamp: DateTime<Utc>) -> String {
    if timestamp.timestamp_subsec_nanos() == 0 {
        timestamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        timestamp.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

fn child_object<'a>(parent: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    match parent.get(key) {
        Some(Value::Object(object)) if !object.is_empty() => Some(object),
        _ => None,
    }
}

fn organisation_country(organisation: Option<&Map<String, Value>>) -> Option<String> {
    let organisation = organisation?;
    let Value::Object(country) = organisation.get("Country")? else {
        return None;
    };
    match country.get("Name") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value_to_text(value)),
    }
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn json_id_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return Some(integer);
            }
            if let Some(unsigned) = number.as_u64() {
                return i64::try_from(unsigned).ok();
            }
            let float = number.as_f64()?;
            if float.is_finite()
                && float.fract() == 0.0
                && float >= i64::MIN as f64
                && float <= i64::MAX as f64
            {
                Some(float as i64)
            } else {
                None
            }
        }
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(other) => Some(value_to_text(other)),
    }
}

fn truthy_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if json_truthy(Some(value)) {
        Some(value_to_text(value))
    } else {
        None
    }
}

fn trimmed_python_text(value: Option<&Value>) -> String {
    if !json_truthy(value) {
        return String::new();
    }
    optional_text(value).unwrap_or_default().trim().to_owned()
}

fn sql_value(value: Option<&Value>) -> SqlValue {
    match value {
        None | Some(Value::Null) => SqlValue::Null,
        Some(Value::Bool(flag)) => SqlValue::Integer(i64::from(*flag)),
        Some(Value::Number(number)) => {
            if let Some(integer) = number.as_i64() {
                SqlValue::Integer(integer)
            } else if let Some(unsigned) = number.as_u64() {
                match i64::try_from(unsigned) {
                    Ok(integer) => SqlValue::Integer(integer),
                    Err(_) => SqlValue::Real(number.as_f64().unwrap_or(0.0)),
                }
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Some(Value::String(text)) => SqlValue::Text(text.clone()),
        Some(other) => SqlValue::Text(other.to_string()),
    }
}
