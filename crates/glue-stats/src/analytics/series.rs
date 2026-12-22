//! Attendance time series, HHI, newcomers, f2f ratio and org churn, ported
//! from `gpp_stats/analytics/series.py` (P4-12).
//!
//! Tie-order decisions are documented on each function. All SQL values are
//! bound parameters or static fragments (no user text interpolation).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};

use crate::resolve::display_name;

use super::aggregates::country_shares;
use super::shared::{
    country_source, prefix_chars, round_to, sum_f64, AnalyticsError, Basis, CountrySource, Grain,
    Presence, UNRESOLVED,
};

/// One country time-series bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRow {
    /// Grain label (`YYYY-Qn`, `YYYY` or `YYYY-MM`).
    pub period: String,
    /// Meeting group code.
    pub group_code: String,
    /// Display-form country (`(unresolved)` stays as-is).
    pub country: String,
    /// Attendance measure (count or weighted sum).
    pub n: f64,
}

/// Country concentration for one period and group.
#[derive(Debug, Clone, PartialEq)]
pub struct HhiRow {
    /// Grain label.
    pub period: String,
    /// Meeting group code.
    pub group_code: String,
    /// Herfindahl-Hirschman index in `[0, 1]`, rounded to 4 decimals.
    pub hhi: f64,
    /// Most frequent resolved country.
    pub top_country: String,
    /// Share of the top country, rounded to 4 decimals.
    pub top_share: f64,
    /// Total resolved measure for the bucket.
    pub n: f64,
}

/// First confirmed appearance of a person in a group, counted by month and
/// country.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewcomerRow {
    /// First-appearance month (`YYYY-MM`).
    pub month: String,
    /// Display-form country at first appearance.
    pub country: String,
    /// Number of people whose first confirmed appearance is this bucket.
    pub new_people: i64,
}

/// Confirmed physical attendance ratio relative to registrations.
#[derive(Debug, Clone, PartialEq)]
pub struct F2fRow {
    /// Display-form country.
    pub country: String,
    /// Confirmed physical attendance measure.
    pub confirmed_f2f: f64,
    /// Registered attendance measure.
    pub registered: f64,
    /// `confirmed_f2f / registered` rounded to 3 decimals, or `None` when
    /// `registered` is zero.
    pub ratio: Option<f64>,
}

/// Person seen at more than one organisation, in first-appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChurnRow {
    /// Person identifier.
    pub person_id: i64,
    /// Person display name, if present in the `person` table.
    pub display: Option<String>,
    /// Organisation path joined by `" -> "`.
    pub orgs: String,
    /// Earliest confirmed attendance date in the path.
    pub first_date: String,
    /// Number of organisation transitions along the path.
    pub movements: i64,
}

/// Country time series grouped by period and meeting group.
///
/// Mirrors the legacy SQL exactly: cancelled meetings are always excluded,
/// `m.group_code` is selected as-is, rows are ordered by
/// `(period, group_code, n DESC)`, and country values pass through
/// [`display_name`] after aggregation. Equal `n` values have no legacy
/// tie-break; set-like consumers should not rely on their order.
#[allow(clippy::too_many_arguments)]
pub fn country_series(
    conn: &Connection,
    version: i64,
    basis: Basis,
    presence: Presence,
    grain: Grain,
    weighted: bool,
    role_classes: Option<&[String]>,
    period: Option<(&str, &str)>,
) -> Result<Vec<SeriesRow>, AnalyticsError> {
    let CountrySource {
        country_col,
        join_sql,
        join_params,
    } = country_source(basis, version);
    let mut params = join_params;

    let mut where_clauses: Vec<String> = vec!["m.cancelled = 0".to_owned()];
    if let Some(predicate) = presence.sql_predicate() {
        where_clauses.push(predicate.to_owned());
    }
    if let Some(classes) = role_classes.filter(|values| !values.is_empty()) {
        let placeholders = vec!["?"; classes.len()].join(",");
        where_clauses.push(format!("a.role_class IN ({placeholders})"));
        params.extend(classes.iter().cloned().map(Value::Text));
    }
    if let Some((start, end)) = period {
        where_clauses
            .push("substr(m.start_date,1,10) >= ? AND substr(m.start_date,1,10) <= ?".to_owned());
        params.push(Value::Text(start.to_owned()));
        params.push(Value::Text(end.to_owned()));
    }

    let measure = if weighted {
        "SUM(m.weight)"
    } else {
        "COUNT(*)"
    };
    let sql = format!(
        "SELECT {period_expr} AS period, m.group_code,\n\
         COALESCE({country_col}, '{UNRESOLVED}') AS country,\n\
         {measure} AS n\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         {join_sql}\n\
         WHERE {where_sql}\n\
         GROUP BY period, m.group_code, country\n\
         ORDER BY period, m.group_code, n DESC",
        period_expr = grain.sql_expression(),
        where_sql = where_clauses.join(" AND "),
    );

    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(params_from_iter(params.iter()), |row| {
        Ok(SeriesRow {
            period: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            group_code: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            country: row.get::<_, String>(2)?,
            n: row.get::<_, f64>(3)?,
        })
    })?;
    let mut rows = Vec::new();
    for row in mapped {
        let mut row = row?;
        row.country = display_name(Some(row.country.as_str()));
        rows.push(row);
    }
    Ok(rows)
}

/// Herfindahl-Hirschman index of country shares per period and group.
///
/// `(unresolved)` rows are skipped, buckets are emitted in sorted
/// `(period, group_code)` order, and ties for `top_country` are broken by
/// country name ascending (the deterministic order of the counter map).
/// `hhi` and `top_share` are rounded to 4 decimals; a zero bucket total uses
/// the legacy `or 1` denominator.
pub fn hhi_by_group(series: &[SeriesRow]) -> Vec<HhiRow> {
    let mut buckets: BTreeMap<(String, String), BTreeMap<String, f64>> = BTreeMap::new();
    for row in series {
        if row.country == UNRESOLVED {
            continue;
        }
        *buckets
            .entry((row.period.clone(), row.group_code.clone()))
            .or_default()
            .entry(row.country.clone())
            .or_insert(0.0) += row.n;
    }

    let mut out = Vec::with_capacity(buckets.len());
    for ((period, group_code), counts) in buckets {
        let sum = sum_f64(counts.values().copied());
        let total = if sum == 0.0 { 1.0 } else { sum };
        let hhi: f64 = counts.values().map(|value| (value / total).powi(2)).sum();
        let mut top: Option<(&String, &f64)> = None;
        for (country, value) in &counts {
            if top.is_none_or(|(_, best)| *value > *best) {
                top = Some((country, value));
            }
        }
        let Some((top_country, top_n)) = top else {
            continue;
        };
        out.push(HhiRow {
            period,
            group_code,
            hhi: round_to(hhi, 4),
            top_country: top_country.clone(),
            top_share: round_to(top_n / total, 4),
            n: total,
        });
    }
    out
}

/// First confirmed appearance of each person in each group by month/country.
///
/// Preserves the legacy presence quirk: only `presence_confirmed = 1` is
/// required (no `presence_type` filter, so online and any other presence type
/// count). Cancelled meetings are excluded. The country is taken from the
/// person's first date in the group (first attendance row by `participant_id`
/// when several share that date), then mapped through [`display_name`]; rows
/// are sorted by `(month, country)` ascending.
pub fn newcomers(
    conn: &Connection,
    version: i64,
    basis: Basis,
) -> Result<Vec<NewcomerRow>, AnalyticsError> {
    let CountrySource {
        country_col,
        join_sql,
        join_params,
    } = country_source(basis, version);

    let first_sql = format!(
        "SELECT person_id, group_code, MIN(substr(m.start_date,1,10)) AS first_date\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         {join_sql}\n\
         WHERE m.cancelled = 0 AND a.presence_confirmed = 1\n\
         GROUP BY person_id, group_code"
    );
    let firsts = {
        let mut statement = conn.prepare(&first_sql)?;
        let mapped = statement.query_map(params_from_iter(join_params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut rows = Vec::new();
        for row in mapped {
            rows.push(row?);
        }
        rows
    };

    // The legacy lookup keys on (person, group, first date) and keeps the
    // first row returned; ordering by participant_id makes that choice
    // deterministic across SQLite query plans.
    let second_sql = format!(
        "SELECT a.person_id, m.group_code, substr(m.start_date,1,10) AS d,\n\
         COALESCE({country_col}, '{UNRESOLVED}') AS country\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         {join_sql}\n\
         WHERE m.cancelled = 0 AND a.presence_confirmed = 1\n\
         ORDER BY a.person_id, m.group_code, d, a.participant_id"
    );
    let mut by_key: BTreeMap<(i64, String, String), String> = BTreeMap::new();
    {
        let mut statement = conn.prepare(&second_sql)?;
        let mapped = statement.query_map(params_from_iter(join_params.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in mapped {
            let (person_id, group_code, date, country) = row?;
            let key = (
                person_id,
                group_code.unwrap_or_default(),
                date.unwrap_or_default(),
            );
            by_key.entry(key).or_insert(country);
        }
    }

    let mut counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (person_id, group_code, first_date) in firsts {
        let group_code = group_code.unwrap_or_default();
        let first_date = first_date.unwrap_or_default();
        let country = by_key
            .get(&(person_id, group_code, first_date.clone()))
            .cloned()
            .unwrap_or_else(|| UNRESOLVED.to_owned());
        let month = prefix_chars(&first_date, 7);
        let country = display_name(Some(country.as_str()));
        *counts.entry((month, country)).or_insert(0) += 1;
    }

    Ok(counts
        .into_iter()
        .map(|((month, country), new_people)| NewcomerRow {
            month,
            country,
            new_people,
        })
        .collect())
}

/// Confirmed physical attendance ratio relative to registrations per country.
///
/// Uses unweighted [`country_shares`] for `registered` and `confirmed_f2f`
/// with the same version/basis. Countries are display-mapped, ratios are
/// rounded to 3 decimals, and rows are sorted by `confirmed_f2f` descending
/// (stable; ties keep the deterministic country-name order from
/// [`country_shares`]).
pub fn f2f_ratio(
    conn: &Connection,
    version: i64,
    basis: Basis,
) -> Result<Vec<F2fRow>, AnalyticsError> {
    let registered = country_shares(
        conn,
        version,
        basis,
        Presence::Registered,
        false,
        None,
        None,
        None,
        false,
    )?;
    let confirmed = country_shares(
        conn,
        version,
        basis,
        Presence::ConfirmedF2f,
        false,
        None,
        None,
        None,
        false,
    )?;
    let registered_map: BTreeMap<&str, f64> = registered
        .rows
        .iter()
        .map(|(country, value)| (country.as_str(), *value))
        .collect();

    let mut out = Vec::with_capacity(confirmed.rows.len());
    for (country, confirmed_f2f) in &confirmed.rows {
        let base = registered_map.get(country.as_str()).copied().unwrap_or(0.0);
        let ratio = if base != 0.0 {
            Some(round_to(confirmed_f2f / base, 3))
        } else {
            None
        };
        out.push(F2fRow {
            country: display_name(Some(country.as_str())),
            confirmed_f2f: *confirmed_f2f,
            registered: base,
            ratio,
        });
    }
    out.sort_by(|left, right| {
        right
            .confirmed_f2f
            .partial_cmp(&left.confirmed_f2f)
            .unwrap_or(Ordering::Equal)
    });
    Ok(out)
}

/// People seen at more than one organisation, ordered by first appearance.
///
/// Follows the legacy SQL (`presence_confirmed = 1`, non-cancelled meetings,
/// grouped by person and `org_id`) and path semantics (`" -> "` in
/// first-date order; ties keep `org_id` ascending). Rows are ordered by
/// `first_date`, ties by `person_id` ascending. Organisations whose names
/// collide across `org_id`s count as one distinct name, matching legacy.
pub fn org_churn(conn: &Connection) -> Result<Vec<ChurnRow>, AnalyticsError> {
    struct OrgEntry {
        org: String,
        first_date: String,
    }

    let mut by_person: BTreeMap<i64, Vec<OrgEntry>> = BTreeMap::new();
    let mut names: BTreeMap<i64, Option<String>> = BTreeMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT a.person_id, p.display, o.canonical_name AS org,\n\
             MIN(substr(m.start_date,1,10)) AS first_date, COUNT(*) AS n\n\
             FROM attendance a\n\
             JOIN person p ON p.person_id = a.person_id\n\
             JOIN org o ON o.org_id = a.hiring_org_id\n\
             JOIN meeting m ON m.meeting_id = a.meeting_id\n\
             WHERE a.presence_confirmed = 1 AND m.cancelled = 0\n\
             GROUP BY a.person_id, o.org_id\n\
             ORDER BY a.person_id, o.org_id",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in mapped {
            let (person_id, display, org, first_date) = row?;
            by_person.entry(person_id).or_default().push(OrgEntry {
                org,
                first_date: first_date.unwrap_or_default(),
            });
            names.insert(person_id, display);
        }
    }

    let mut out = Vec::new();
    for (person_id, mut orgs) in by_person {
        let distinct: BTreeSet<&str> = orgs.iter().map(|entry| entry.org.as_str()).collect();
        if distinct.len() <= 1 {
            continue;
        }
        orgs.sort_by(|left, right| left.first_date.cmp(&right.first_date));
        let first_date = orgs
            .first()
            .map(|entry| entry.first_date.clone())
            .unwrap_or_default();
        let path = orgs
            .iter()
            .map(|entry| entry.org.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        let movements = i64::try_from(orgs.len().saturating_sub(1)).unwrap_or(i64::MAX);
        out.push(ChurnRow {
            person_id,
            display: names.get(&person_id).cloned().flatten(),
            orgs: path,
            first_date,
            movements,
        });
    }
    out.sort_by(|left, right| left.first_date.cmp(&right.first_date));
    Ok(out)
}
