//! SCAS test search read model.
//!
//! Ports the legacy `/search` route from `scas_browser.py` and
//! `templates/search.html`:
//!
//! - The query is trimmed; an empty or whitespace-only query returns no hits
//!   but still loads the release options.
//! - Matching uses SQLite `LIKE '%query%'` over `section_title`, `test_name`,
//!   `req_name` and `section_nr`. Wildcards (`%` and `_`) are intentionally
//!   not escaped and `LIKE` is ASCII case-insensitive, matching legacy SQLite
//!   behavior. `NULL` fields never match `LIKE`.
//! - The release filter is parsed as an integer and applied only when it
//!   exists in `SELECT DISTINCT release FROM doc`; invalid, non-numeric or
//!   nonexistent values silently clear to `None` and leave results unfiltered.
//!   The filter is only appended to the query when the query is non-empty.
//! - Results use legacy ordering `d.doc_number, d.doc_id, t.section_nr`
//!   (SQLite `ORDER BY`, so `NULL` sorts first) with a `LIMIT 200` and no
//!   extra tie-break.
//! - AIS badge ids come from the latest AIS version only, keyed by the
//!   dot/whitespace-stripped document number, sorted per document and cached
//!   for the request. Missing/malformed AIS tables yield empty badges.
//! - Missing core tables return typed [`ScasError::Shape`] errors.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::db::{Capabilities, ScasDb, ScasError};
use crate::helpers::{doc_number_key, version_display};

const RESULT_LIMIT: usize = 200;

/// One matching test row joined to its linked document.
///
/// Raw document identity fields are exposed as strings with `NULL` mapped to
/// an empty string (the same convention used by the release matrix), while
/// nullable document/test values stay `Option` so callers can distinguish
/// missing values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub doc_id: String,
    pub doc_number: String,
    pub nf_name: String,
    pub release: Option<i64>,
    pub mid_v: Option<i64>,
    pub min_v: Option<i64>,
    /// Legacy version display: `"{release}.{mid_v}.{min_v}"`.
    pub version: String,
    pub test_id: String,
    pub section_nr: Option<String>,
    pub section_title: Option<String>,
    pub threat_refs: Option<String>,
    pub test_name: Option<String>,
    pub req_name: Option<String>,
    pub req_ref: Option<String>,
    pub req_desc: Option<String>,
    pub purpose: Option<String>,
    pub pre_conditions: Option<String>,
    pub exec_steps: Option<String>,
    pub exp_results: Option<String>,
    pub evidence_form: Option<String>,
    /// Refinement ids from the latest AIS version for this hit's document
    /// family (dot/whitespace-stripped `doc_number` match), sorted.
    pub ais_badge_ids: Vec<String>,
}

impl SearchHit {
    /// Raw `section_nr` or an empty string when SQLite stored `NULL`.
    pub fn section_nr(&self) -> &str {
        self.section_nr.as_deref().unwrap_or("")
    }

    /// Raw `section_title` or an empty string when SQLite stored `NULL`.
    pub fn section_title(&self) -> &str {
        self.section_title.as_deref().unwrap_or("")
    }

    /// Raw `test_name` or an empty string when SQLite stored `NULL`.
    pub fn test_name(&self) -> &str {
        self.test_name.as_deref().unwrap_or("")
    }
}

/// Result of a SCAS test search.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Trimmed query string used for the search (empty when absent).
    pub query: String,
    /// Distinct non-null releases from `doc`, ascending.
    pub releases: Vec<i64>,
    /// Validated release filter, or `None` when absent/invalid/nonexistent.
    pub selected_release: Option<i64>,
    pub results: Vec<SearchHit>,
}

impl ScasDb {
    /// Search SCAS tests by name, section, requirement or section number.
    pub fn search_tests(
        &self,
        query: &str,
        release: Option<&str>,
    ) -> Result<SearchResult, ScasError> {
        search_tests(self, query, release)
    }
}

/// Search SCAS tests by name, section, requirement or section number.
///
/// `query` is trimmed. `release` is trimmed, interpreted like legacy Python
/// `int()` for plain decimal integers (including an optional sign) and
/// validated against the releases present in `doc`.
pub fn search_tests(
    db: &ScasDb,
    query: &str,
    release: Option<&str>,
) -> Result<SearchResult, ScasError> {
    let conn = db.connect_read_only()?;
    let capabilities = Capabilities::detect(&conn)?;
    ensure_core_tables(&capabilities)?;

    let mut releases = load_releases(&conn)?;

    let query = query.trim();
    let requested_release = parse_release(release);
    let selected_release = requested_release.filter(|value| releases.contains(value));
    // `releases` is loaded with SQL ORDER BY; sorting again guarantees typed
    // ascending order even if mixed SQLite storage types produced an odd order.
    releases.sort_unstable();
    releases.dedup();

    let mut results = Vec::new();
    if !query.is_empty() {
        let like = format!("%{query}%");
        let mut sql = String::from(
            "SELECT d.nf_name, d.doc_number, d.doc_id, d.release, d.mid_v, d.min_v, \
                    t.test_id, t.section_nr, t.section_title, t.threat_refs, \
                    t.test_name, t.req_name, t.req_ref, t.req_desc, t.purpose, \
                    t.pre_conditions, t.exec_steps, t.exp_results, t.evidence_form \
             FROM test t \
             INNER JOIN test_to_doc td ON td.test_id = t.test_id \
             INNER JOIN doc d ON d.doc_id = td.doc_id \
             WHERE ( \
                 t.section_title LIKE ? \
                 OR t.test_name LIKE ? \
                 OR t.req_name LIKE ? \
                 OR t.section_nr LIKE ? \
             )",
        );
        if selected_release.is_some() {
            sql.push_str(" AND d.release = ?");
        }
        sql.push_str(" ORDER BY d.doc_number, d.doc_id, t.section_nr LIMIT 200");

        let params_as_text = [like.as_str(), like.as_str(), like.as_str(), like.as_str()];
        // Build the parameter vector with SQLite text values plus an optional
        // integer release filter.
        let mut bound: Vec<rusqlite::types::Value> = params_as_text
            .iter()
            .map(|value| rusqlite::types::Value::Text((*value).to_owned()))
            .collect();
        if let Some(release_value) = selected_release {
            bound.push(rusqlite::types::Value::Integer(release_value));
        }

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bound.iter()), map_search_hit)?;

        // Load AIS badges once per request and cache by normalized document
        // number. Missing/malformed AIS tables degrade to empty badges.
        let badges_by_doc = ais_badges_by_doc(db);
        for row in rows {
            let mut hit = row?;
            hit.ais_badge_ids = badges_by_doc
                .get(&doc_number_key(&hit.doc_number))
                .cloned()
                .unwrap_or_default();
            results.push(hit);
        }
        debug_assert!(results.len() <= RESULT_LIMIT);
    }

    Ok(SearchResult {
        query: query.to_owned(),
        releases,
        selected_release,
        results,
    })
}

fn ensure_core_tables(capabilities: &Capabilities) -> Result<(), ScasError> {
    let mut missing = Vec::new();
    if !capabilities.has_doc {
        missing.push("doc");
    }
    if !capabilities.has_test {
        missing.push("test");
    }
    if !capabilities.has_test_to_doc {
        missing.push("test_to_doc");
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(ScasError::Shape(format!(
            "missing core table(s): {}",
            missing.join(", ")
        )))
    }
}

fn load_releases(conn: &rusqlite::Connection) -> Result<Vec<i64>, ScasError> {
    let mut stmt = conn.prepare("SELECT DISTINCT release FROM doc ORDER BY release")?;
    let rows = stmt.query_map([], |row| opt_i64(row, 0))?;
    let mut releases = Vec::new();
    for row in rows {
        if let Some(release) = row? {
            releases.push(release);
        }
    }
    Ok(releases)
}

fn parse_release(release: Option<&str>) -> Option<i64> {
    let trimmed = release?.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Releases are integer values in `doc.release`. Legacy Python `int()`
    // accepts an optional sign, like Rust's `i64::from_str`.
    trimmed.parse::<i64>().ok()
}

fn map_search_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchHit> {
    let nf_name = opt_string(row, 0)?.unwrap_or_default();
    let doc_number = opt_string(row, 1)?.unwrap_or_default();
    let doc_id = opt_string(row, 2)?.unwrap_or_default();
    let release = opt_i64(row, 3)?;
    let mid_v = opt_i64(row, 4)?;
    let min_v = opt_i64(row, 5)?;
    Ok(SearchHit {
        doc_id,
        doc_number,
        nf_name,
        release,
        mid_v,
        min_v,
        version: version_display(release, mid_v, min_v),
        test_id: opt_string(row, 6)?.unwrap_or_default(),
        section_nr: opt_string(row, 7)?,
        section_title: opt_string(row, 8)?,
        threat_refs: opt_string(row, 9)?,
        test_name: opt_string(row, 10)?,
        req_name: opt_string(row, 11)?,
        req_ref: opt_string(row, 12)?,
        req_desc: opt_string(row, 13)?,
        purpose: opt_string(row, 14)?,
        pre_conditions: opt_string(row, 15)?,
        exec_steps: opt_string(row, 16)?,
        exp_results: opt_string(row, 17)?,
        evidence_form: opt_string(row, 18)?,
        ais_badge_ids: Vec::new(),
    })
}

fn ais_badges_by_doc(db: &ScasDb) -> BTreeMap<String, Vec<String>> {
    let refinements = db.ais_refinements(None).unwrap_or_default();
    let mut by_doc: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for refinement in refinements {
        let refinement_id = refinement.refinement_id();
        if refinement_id.is_empty() {
            continue;
        }
        by_doc
            .entry(doc_number_key(refinement.doc_number()))
            .or_default()
            .push(refinement_id.to_owned());
    }
    for ids in by_doc.values_mut() {
        ids.sort();
    }
    by_doc
}

fn opt_string(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}

fn opt_i64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Null | ValueRef::Blob(_) => None,
        ValueRef::Integer(number) => Some(number),
        ValueRef::Real(number) => Some(number as i64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok()),
    })
}
