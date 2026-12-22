//! Country shares over attendance facts, ported from
//! `gpp_stats/analytics/aggregates.py` (P4-12).
//!
//! Rows are ordered by country name so the stable value-descending sort in
//! [`CountryShares::top`] breaks equal-share ties deterministically by country
//! name. Legacy SQL left `GROUP BY` ordering unspecified; SQLite commonly
//! produced the same country-key order.

use std::cmp::Ordering;

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};

use super::shared::{country_source, sum_f64, AnalyticsError, Basis, Presence, UNRESOLVED};

/// Country shares result with coverage and top-N folding.
#[derive(Debug, Clone, PartialEq)]
pub struct CountryShares {
    /// Raw country values and their measure (SQL group order by country name).
    pub rows: Vec<(String, f64)>,
    /// Sum of all row measures.
    pub total: f64,
    /// Measure of the `(unresolved)` row(s), which may be absent.
    pub unresolved: f64,
    /// Resolution version used for the owner join.
    pub version: i64,
    /// Country basis.
    pub basis: Basis,
    /// Presence definition.
    pub presence: Presence,
    /// True when measures are weighted by meeting weight.
    pub weighted: bool,
}

impl CountryShares {
    /// Measure attributed to resolved countries (`total - unresolved`).
    pub fn resolved(&self) -> f64 {
        self.total - self.unresolved
    }

    /// Share of total measure that is resolved (`0.0` when total is zero).
    pub fn resolved_share(&self) -> f64 {
        if self.total != 0.0 {
            self.resolved() / self.total
        } else {
            0.0
        }
    }

    /// Short coverage note: `"no rows"` or
    /// `"{pct:.0f}% resolved, {unresolved:.0f} unclassified"`.
    pub fn coverage_note(&self) -> String {
        if self.total == 0.0 {
            "no rows".to_owned()
        } else {
            format!(
                "{:.0}% resolved, {:.0} unclassified",
                100.0 * self.resolved_share(),
                self.unresolved
            )
        }
    }

    /// Fold all but the top `n` named countries into `("others", sum tail)`.
    ///
    /// Rows are sorted by value descending with ties preserving row order
    /// (deterministic country-name order from [`country_shares`]). The
    /// `(unresolved)` row(s) are excluded from the named ranking and always
    /// placed last. An `others` row is appended only when there is a non-empty
    /// named tail.
    pub fn top(&self, n: usize) -> CountryShares {
        let mut ordered = self.rows.clone();
        ordered.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
        let mut named = Vec::new();
        let mut unresolved_rows = Vec::new();
        for row in ordered {
            if row.0 == UNRESOLVED {
                unresolved_rows.push(row);
            } else {
                named.push(row);
            }
        }
        let mut rows: Vec<(String, f64)> = named.iter().take(n).cloned().collect();
        if named.len() > n {
            let tail = sum_f64(named.iter().skip(n).map(|(_, value)| *value));
            rows.push(("others".to_owned(), tail));
        }
        rows.extend(unresolved_rows);
        CountryShares {
            rows,
            total: self.total,
            unresolved: self.unresolved,
            version: self.version,
            basis: self.basis,
            presence: self.presence,
            weighted: self.weighted,
        }
    }
}

/// Compute country shares from the canonical attendance facts.
///
/// Mirrors the legacy SQL and filters exactly:
///
/// - registration basis reads `attendance.registration_country` without a
///   join; owner basis with `version == 0` reads
///   `attendance.legacy_owner_country`; owner basis with `version >= 1`
///   joins `org_ownership` on `org_id = hiring_org_id AND version = ?`;
/// - weighted measures sum `meeting.weight`, unweighted count rows;
/// - cancelled meetings are excluded unless `include_cancelled`;
/// - empty role/group filter slices are ignored like falsy Python lists;
/// - `period` compares `substr(start_date, 1, 10)` inclusively.
///
/// Rows are returned raw (no display-name mapping, matching legacy),
/// ordered by country name for determinism.
#[allow(clippy::too_many_arguments)]
pub fn country_shares(
    conn: &Connection,
    version: i64,
    basis: Basis,
    presence: Presence,
    weighted: bool,
    role_classes: Option<&[String]>,
    groups: Option<&[String]>,
    period: Option<(&str, &str)>,
    include_cancelled: bool,
) -> Result<CountryShares, AnalyticsError> {
    let source = country_source(basis, version);
    let country_col = source.country_col;
    let join_sql = source.join_sql;
    let mut params = source.join_params;
    let measure = if weighted {
        "COALESCE(SUM(m.weight), 0)"
    } else {
        "COUNT(*)"
    };

    let mut where_clauses: Vec<String> = Vec::new();
    if !include_cancelled {
        where_clauses.push("m.cancelled = 0".to_owned());
    }
    if let Some(predicate) = presence.sql_predicate() {
        where_clauses.push(predicate.to_owned());
    }
    if let Some(classes) = role_classes.filter(|values| !values.is_empty()) {
        let placeholders = vec!["?"; classes.len()].join(",");
        where_clauses.push(format!("a.role_class IN ({placeholders})"));
        params.extend(classes.iter().cloned().map(Value::Text));
    }
    if let Some(group_codes) = groups.filter(|values| !values.is_empty()) {
        let placeholders = vec!["?"; group_codes.len()].join(",");
        where_clauses.push(format!("m.group_code IN ({placeholders})"));
        params.extend(group_codes.iter().cloned().map(Value::Text));
    }
    if let Some((start, end)) = period {
        where_clauses
            .push("substr(m.start_date,1,10) >= ? AND substr(m.start_date,1,10) <= ?".to_owned());
        params.push(Value::Text(start.to_owned()));
        params.push(Value::Text(end.to_owned()));
    }
    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let sql = format!(
        "SELECT COALESCE({country_col}, '{UNRESOLVED}') AS country, {measure} AS n\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         {join_sql}\n\
         {where_sql}\n\
         GROUP BY country\n\
         ORDER BY country"
    );

    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(params_from_iter(params.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
    })?;
    let mut rows = Vec::new();
    for row in mapped {
        rows.push(row?);
    }
    let total = sum_f64(rows.iter().map(|(_, value)| *value));
    let unresolved = sum_f64(
        rows.iter()
            .filter(|(country, _)| country == UNRESOLVED)
            .map(|(_, value)| *value),
    );

    Ok(CountryShares {
        rows,
        total,
        unresolved,
        version,
        basis,
        presence,
        weighted,
    })
}
