//! Human-review workflow for unresolved organisations (P4-03), ported from
//! `gpp_stats/resolve/workflow.py`.
//!
//! [`export_review`] writes unresolved organisations (per ownership version)
//! ordered by attendance and name. [`apply_review`] merges non-empty country
//! decisions from a review CSV into the external overrides CSV
//! (`name,country,source`, sorted by name), reloads overrides, and re-resolves
//! every organisation's ownership row for the target version with
//! `method=review` provenance fields.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use csv::{ReaderBuilder, Terminator, WriterBuilder};
use rusqlite::{params, Connection, OptionalExtension};

use super::ownership::Resolver;
use super::ResolveError;

/// Export unresolved organisations for `version` to a review CSV.
///
/// Columns are `org_id,name,attendance,registration_country,country,note`,
/// with `country` and `note` left empty for the reviewer. Rows come from
/// `org_ownership` where `owner_country IS NULL`, ordered by attendance
/// descending then canonical name. Only rows with attendance at least
/// `min_attendance` are written. Parent directories are created.
pub fn export_review(
    conn: &Connection,
    out_path: impl AsRef<Path>,
    version: i64,
    min_attendance: i64,
) -> Result<usize, ResolveError> {
    let out_path = out_path.as_ref();
    require_tables(conn, &["org", "org_ownership", "attendance"])?;

    let mut statement = conn.prepare(
        r#"
        SELECT o.org_id, o.canonical_name, oo.registration_country,
               COUNT(a.participant_id) AS attendance
        FROM org o
        JOIN org_ownership oo ON oo.org_id = o.org_id AND oo.version = ?
        LEFT JOIN attendance a ON a.hiring_org_id = o.org_id
        WHERE oo.owner_country IS NULL
        GROUP BY o.org_id
        HAVING attendance >= ?
        ORDER BY attendance DESC, o.canonical_name
        "#,
    )?;
    let rows = statement.query_map(params![version, min_attendance], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row?);
    }

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| ResolveError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let file = File::create(out_path).map_err(|source| ResolveError::Io {
        path: out_path.to_path_buf(),
        source,
    })?;
    let mut writer = WriterBuilder::new()
        .terminator(Terminator::CRLF)
        .from_writer(file);
    writer
        .write_record([
            "org_id",
            "name",
            "attendance",
            "registration_country",
            "country",
            "note",
        ])
        .map_err(|source| csv_write_error(out_path, source))?;
    for (org_id, name, registration_country, attendance) in &records {
        writer
            .write_record([
                org_id.to_string().as_str(),
                name.as_str(),
                attendance.to_string().as_str(),
                registration_country.as_deref().unwrap_or(""),
                "",
                "",
            ])
            .map_err(|source| csv_write_error(out_path, source))?;
    }
    writer.flush().map_err(|source| ResolveError::Io {
        path: out_path.to_path_buf(),
        source,
    })?;
    Ok(records.len())
}

/// Read country decisions from a review CSV.
///
/// Rows are keyed by raw `name`; countries are trimmed and empty countries
/// are ignored. A missing `name` or `country` column yields no decisions,
/// matching the legacy `DictReader` behavior of ignoring absent keys.
pub fn read_review_decisions(
    input_path: impl AsRef<Path>,
) -> Result<BTreeMap<String, String>, ResolveError> {
    let input_path = input_path.as_ref();
    let mut file = File::open(input_path).map_err(|source| ResolveError::Io {
        path: input_path.to_path_buf(),
        source,
    })?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|source| ResolveError::Io {
            path: input_path.to_path_buf(),
            source,
        })?;
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|source| csv_read_error(input_path, source))?
        .clone();
    let Some(name_idx) = headers.iter().position(|header| header == "name") else {
        return Ok(BTreeMap::new());
    };
    let Some(country_idx) = headers.iter().position(|header| header == "country") else {
        return Ok(BTreeMap::new());
    };

    let mut decisions = BTreeMap::new();
    for record in reader.records() {
        let record = record.map_err(|source| csv_read_error(input_path, source))?;
        let Some(name) = record.get(name_idx) else {
            continue;
        };
        let Some(country) = record.get(country_idx) else {
            continue;
        };
        let country = country.trim();
        if !name.is_empty() && !country.is_empty() {
            decisions.insert(name.to_owned(), country.to_owned());
        }
    }
    Ok(decisions)
}

/// Read an existing overrides CSV, merge review decisions into it, and write
/// it back sorted by name with `source=review`.
///
/// Existing names are preserved; decisions with the same raw name update the
/// country. Returns the number of decisions merged (not the total file size).
pub fn read_merge_overrides(
    overrides_path: impl AsRef<Path>,
    decisions: &BTreeMap<String, String>,
) -> Result<usize, ResolveError> {
    let overrides_path = overrides_path.as_ref();
    let mut existing: BTreeMap<String, String> = BTreeMap::new();

    match File::open(overrides_path) {
        Ok(mut file) => {
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|source| ResolveError::Io {
                    path: overrides_path.to_path_buf(),
                    source,
                })?;
            let mut reader = ReaderBuilder::new()
                .has_headers(true)
                .flexible(true)
                .from_reader(text.as_bytes());
            let headers = reader
                .headers()
                .map_err(|source| csv_read_error(overrides_path, source))?
                .clone();
            if !headers.is_empty() {
                let name_idx = column_index(&headers, overrides_path, "name")?;
                let country_idx = column_index(&headers, overrides_path, "country")?;
                for record in reader.records() {
                    let record = record.map_err(|source| csv_read_error(overrides_path, source))?;
                    let Some(name) = record.get(name_idx) else {
                        continue;
                    };
                    let Some(country) = record.get(country_idx) else {
                        continue;
                    };
                    existing.insert(name.to_owned(), country.to_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ResolveError::Io {
                path: overrides_path.to_path_buf(),
                source,
            })
        }
    }

    existing.extend(decisions.iter().map(|(k, v)| (k.clone(), v.clone())));

    if let Some(parent) = overrides_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| ResolveError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let file = File::create(overrides_path).map_err(|source| ResolveError::Io {
        path: overrides_path.to_path_buf(),
        source,
    })?;
    let mut writer = WriterBuilder::new()
        .terminator(Terminator::CRLF)
        .from_writer(file);
    writer
        .write_record(["name", "country", "source"])
        .map_err(|source| csv_write_error(overrides_path, source))?;
    for (name, country) in &existing {
        writer
            .write_record([name.as_str(), country.as_str(), "review"])
            .map_err(|source| csv_write_error(overrides_path, source))?;
    }
    writer.flush().map_err(|source| ResolveError::Io {
        path: overrides_path.to_path_buf(),
        source,
    })?;
    Ok(decisions.len())
}

/// Apply review decisions from `input_path` to the ownership rows for
/// `version`.
///
/// Non-empty `country` entries are merged into `overrides_path`, overrides
/// are reloaded, and every `org_ownership` row for `version` is re-resolved
/// from `(canonical_name, registration_country)` using version 1 resolution.
/// All rows get `decided_at` (injected UTC timestamp or now) and
/// `decided_by = "review"`; other versions are untouched. Returns the number
/// of decisions applied, or `0` without touching overrides or the database
/// when the CSV contains no decisions.
pub fn apply_review(
    conn: &Connection,
    input_path: impl AsRef<Path>,
    overrides_path: impl AsRef<Path>,
    version: i64,
    now: Option<DateTime<Utc>>,
) -> Result<usize, ResolveError> {
    let input_path = input_path.as_ref();
    let overrides_path = overrides_path.as_ref();
    let decisions = read_review_decisions(input_path)?;
    if decisions.is_empty() {
        return Ok(0);
    }

    read_merge_overrides(overrides_path, &decisions)?;
    let resolver = Resolver::new(Some(overrides_path))?;
    require_tables(conn, &["org", "org_ownership"])?;

    let orgs = {
        let mut statement = conn.prepare(
            r#"
            SELECT o.org_id, o.canonical_name, oo.registration_country
            FROM org o
            JOIN org_ownership oo ON oo.org_id = o.org_id AND oo.version = ?
            "#,
        )?;
        let rows = statement.query_map(params![version], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut orgs = Vec::new();
        for row in rows {
            orgs.push(row?);
        }
        orgs
    };

    let timestamp = now.unwrap_or_else(|| DateTime::<Utc>::from(SystemTime::now()));
    let decided_at = format_decision_time(timestamp);
    let tx = conn.unchecked_transaction()?;
    for (org_id, canonical_name, registration_country) in &orgs {
        let resolution = resolver.resolve_v1(canonical_name, registration_country.as_deref());
        tx.execute(
            "UPDATE org_ownership SET owner_country=?1, method=?2, confidence=?3, \
             decided_at=?4, decided_by=?5 WHERE org_id=?6 AND version=?7",
            params![
                resolution.owner_country.as_deref(),
                resolution.method,
                resolution.confidence,
                decided_at,
                "review",
                org_id,
                version,
            ],
        )?;
    }
    tx.commit()?;
    Ok(decisions.len())
}

fn format_decision_time(timestamp: DateTime<Utc>) -> String {
    if timestamp.timestamp_subsec_nanos() == 0 {
        timestamp.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        timestamp.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

fn require_tables(conn: &Connection, tables: &[&str]) -> Result<(), ResolveError> {
    let mut missing = Vec::new();
    for table in tables {
        let found: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .optional()?;
        if found.is_none() {
            missing.push(*table);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(ResolveError::Schema(format!(
            "missing required Stats tables: {}",
            missing.join(", ")
        )))
    }
}

fn column_index(
    headers: &csv::StringRecord,
    source: &Path,
    column: &str,
) -> Result<usize, ResolveError> {
    headers
        .iter()
        .position(|header| header == column)
        .ok_or_else(|| ResolveError::CsvColumn {
            path: source.to_path_buf(),
            column: column.to_owned(),
        })
}

fn csv_read_error(source: &Path, error: csv::Error) -> ResolveError {
    ResolveError::Csv {
        path: source.to_path_buf(),
        source: error,
    }
}

fn csv_write_error(source: &Path, error: csv::Error) -> ResolveError {
    ResolveError::Csv {
        path: source.to_path_buf(),
        source: error,
    }
}
