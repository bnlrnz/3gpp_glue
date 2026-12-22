//! Read-only access to the canonical SCAS SQLite database.
//!
//! [`ScasDb`] stores only a path and opens short-lived read-only connections
//! through [`glue_core::db::open_read_only`]. The canonical database is never
//! written or migrated here. Schema capabilities are detected through
//! `sqlite_master` and `PRAGMA table_info`, so old databases without AIS tables
//! or with partial AIS schemas (missing `ingested_at`, `token_start`,
//! `field_ratios` or `sha256`) remain usable.
//!
//! Error policy:
//! - Connection problems (missing, unreadable or garbage files) return a typed
//!   [`ScasError`].
//! - Core table queries (`doc`, `test`, `test_to_doc`) return
//!   [`ScasError::Shape`] when a required core table is missing. The status
//!   snapshot converts this into a degraded health response.
//! - AIS queries return `Ok(empty)` / `None` when AIS tables or columns are
//!   missing, mirroring the legacy browser's swallowed SQLite errors.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use glue_core::db::{open_read_only, DbError};
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use thiserror::Error;

use crate::helpers::doc_number_key;
use crate::model::{AisDoc, AisField, AisLink, AisRefinement, AisSpan, Doc, DocFamily, ScasTest};

const DOC_TABLE: &str = "doc";
const TEST_TABLE: &str = "test";
const TEST_TO_DOC_TABLE: &str = "test_to_doc";
const AIS_DOC_TABLE: &str = "ais_doc";
const AIS_REFINEMENT_TABLE: &str = "ais_refinement";
const AIS_FIELD_TABLE: &str = "ais_refinement_field";
const AIS_SPAN_TABLE: &str = "ais_refinement_span";
const AIS_LINK_TABLE: &str = "ais_refinement_link";

const DOC_COLUMNS: [&str; 6] = [
    "doc_id",
    "doc_number",
    "nf_name",
    "release",
    "mid_v",
    "min_v",
];

const TEST_COLUMNS: [&str; 13] = [
    "test_id",
    "section_nr",
    "section_title",
    "threat_refs",
    "test_name",
    "req_name",
    "req_ref",
    "req_desc",
    "purpose",
    "pre_conditions",
    "exec_steps",
    "exp_results",
    "evidence_form",
];

/// Errors returned by the SCAS read-only database layer.
#[derive(Debug, Error)]
pub enum ScasError {
    #[error("SCAS database not found: {0}")]
    NotFound(PathBuf),

    #[error("SCAS database unreadable: {0}")]
    Unreadable(String),

    #[error("SCAS database I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SCAS SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("unexpected SCAS database shape: {0}")]
    Shape(String),
}

impl From<DbError> for ScasError {
    fn from(error: DbError) -> Self {
        match error {
            DbError::Open { path, source } | DbError::OpenReadOnly { path, source } => {
                Self::Unreadable(format!("{}: {source}", path.display()))
            }
            DbError::Sqlite(source) => Self::Sqlite(source),
            DbError::WalNotEnabled { path, mode } => Self::Unreadable(format!(
                "{}: unexpected journal mode {mode}",
                path.display()
            )),
        }
    }
}

/// Schema capabilities detected from an existing SCAS database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub has_doc: bool,
    pub has_test: bool,
    pub has_test_to_doc: bool,
    pub has_ais_doc: bool,
    pub has_ais_refinement: bool,
    pub has_ais_refinement_field: bool,
    pub has_ais_refinement_span: bool,
    pub has_ais_refinement_link: bool,
    pub has_ais_doc_ingested_at: bool,
    pub has_ais_span_token_start: bool,
    pub has_field_ratios: bool,
    pub has_ais_doc_sha256: bool,
    pub has_ais_refinement_sha256: bool,
    pub has_ais_refinement_field_sha256: bool,
    pub has_ais_refinement_span_sha256: bool,
    pub has_ais_refinement_link_sha256: bool,
    /// True when at least one AIS table exists and every existing AIS table
    /// exposes a `sha256` column.
    pub has_sha256_columns: bool,
}

impl Capabilities {
    /// Detect table and column capabilities without modifying the database.
    pub fn detect(conn: &Connection) -> rusqlite::Result<Self> {
        let has_doc = table_exists(conn, DOC_TABLE)?;
        let has_test = table_exists(conn, TEST_TABLE)?;
        let has_test_to_doc = table_exists(conn, TEST_TO_DOC_TABLE)?;

        let has_ais_doc = table_exists(conn, AIS_DOC_TABLE)?;
        let has_ais_refinement = table_exists(conn, AIS_REFINEMENT_TABLE)?;
        let has_ais_refinement_field = table_exists(conn, AIS_FIELD_TABLE)?;
        let has_ais_refinement_span = table_exists(conn, AIS_SPAN_TABLE)?;
        let has_ais_refinement_link = table_exists(conn, AIS_LINK_TABLE)?;

        let ais_doc_cols = columns_if_exists(conn, AIS_DOC_TABLE, has_ais_doc)?;
        let refinement_cols = columns_if_exists(conn, AIS_REFINEMENT_TABLE, has_ais_refinement)?;
        let field_cols = columns_if_exists(conn, AIS_FIELD_TABLE, has_ais_refinement_field)?;
        let span_cols = columns_if_exists(conn, AIS_SPAN_TABLE, has_ais_refinement_span)?;
        let link_cols = columns_if_exists(conn, AIS_LINK_TABLE, has_ais_refinement_link)?;

        let has_ais_doc_ingested_at = has_ais_doc && ais_doc_cols.has("ingested_at");
        let has_ais_span_token_start = has_ais_refinement_span && span_cols.has("token_start");
        let has_field_ratios = has_ais_refinement_link && link_cols.has("field_ratios");

        let has_ais_doc_sha256 = has_ais_doc && ais_doc_cols.has("sha256");
        let has_ais_refinement_sha256 = has_ais_refinement && refinement_cols.has("sha256");
        let has_ais_refinement_field_sha256 = has_ais_refinement_field && field_cols.has("sha256");
        let has_ais_refinement_span_sha256 = has_ais_refinement_span && span_cols.has("sha256");
        let has_ais_refinement_link_sha256 = has_ais_refinement_link && link_cols.has("sha256");

        let sha_tables = [
            (has_ais_doc, has_ais_doc_sha256),
            (has_ais_refinement, has_ais_refinement_sha256),
            (has_ais_refinement_field, has_ais_refinement_field_sha256),
            (has_ais_refinement_span, has_ais_refinement_span_sha256),
            (has_ais_refinement_link, has_ais_refinement_link_sha256),
        ];
        let any_ais_table = sha_tables.iter().any(|(exists, _)| *exists);
        let all_sha = sha_tables
            .iter()
            .all(|(exists, has_sha)| !*exists || *has_sha);
        let has_sha256_columns = any_ais_table && all_sha;

        Ok(Self {
            has_doc,
            has_test,
            has_test_to_doc,
            has_ais_doc,
            has_ais_refinement,
            has_ais_refinement_field,
            has_ais_refinement_span,
            has_ais_refinement_link,
            has_ais_doc_ingested_at,
            has_ais_span_token_start,
            has_field_ratios,
            has_ais_doc_sha256,
            has_ais_refinement_sha256,
            has_ais_refinement_field_sha256,
            has_ais_refinement_span_sha256,
            has_ais_refinement_link_sha256,
            has_sha256_columns,
        })
    }

    /// True when all canonical SCAS core tables exist.
    pub fn has_core_tables(&self) -> bool {
        self.has_doc && self.has_test && self.has_test_to_doc
    }

    /// True when at least one optional AIS table exists.
    pub fn has_any_ais_tables(&self) -> bool {
        self.has_ais_doc
            || self.has_ais_refinement
            || self.has_ais_refinement_field
            || self.has_ais_refinement_span
            || self.has_ais_refinement_link
    }
}

/// Handle to the canonical SCAS SQLite database.
///
/// Connections are short-lived and opened read-only for every operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScasDb {
    path: PathBuf,
}

impl ScasDb {
    /// Create a handle without touching the filesystem.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Path to the SCAS database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Create a handle and validate that the database is readable SQLite.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, ScasError> {
        let db = Self::new(path);
        db.validate()?;
        Ok(db)
    }

    /// Validate that the database exists and is readable SQLite.
    pub fn validate(&self) -> Result<(), ScasError> {
        self.connect_read_only().map(|_| ())
    }

    /// Open a read-only connection to this database.
    ///
    /// SQLite itself rejects writes on the returned connection. Garbage or
    /// non-SQLite files fail here as [`ScasError::Unreadable`].
    pub fn connect_read_only(&self) -> Result<Connection, ScasError> {
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ScasError::NotFound(self.path.clone()));
            }
            Err(error) => {
                return Err(ScasError::Unreadable(format!(
                    "{}: {error}",
                    self.path.display()
                )));
            }
        };
        if !metadata.is_file() {
            return Err(ScasError::Unreadable(format!(
                "{}: not a regular file",
                self.path.display()
            )));
        }

        let conn = open_read_only(&self.path)?;
        // Force SQLite to read the header so garbage files report Unreadable
        // instead of failing later with a generic SQLite error.
        conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))
            .map_err(|error| ScasError::Unreadable(format!("{}: {error}", self.path.display())))?;
        Ok(conn)
    }

    /// Detect which SCAS/AIS tables and optional columns exist.
    pub fn capabilities(&self) -> Result<Capabilities, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(Capabilities::detect(&conn)?)
    }

    /// All documents ordered by `doc_id`.
    pub fn documents(&self) -> Result<Vec<Doc>, ScasError> {
        let conn = self.connect_read_only()?;
        documents_on(&conn)
    }

    /// Look up a single document by exact `doc_id`.
    pub fn document(&self, doc_id: &str) -> Result<Option<Doc>, ScasError> {
        let conn = self.connect_read_only()?;
        let cols = require_table_columns(&conn, DOC_TABLE)?;
        if !cols.has("doc_id") {
            return Err(ScasError::Shape(format!(
                "{DOC_TABLE} table missing column: doc_id"
            )));
        }
        let sql = format!(
            "SELECT {} FROM {DOC_TABLE} WHERE {} = ?1 LIMIT 1",
            select_list(&cols, &DOC_COLUMNS),
            cols.expr("doc_id")
        );
        Ok(conn.query_row(&sql, [doc_id], map_doc).optional()?)
    }

    /// All documents for an exact `doc_number`, ordered by `doc_id`.
    pub fn documents_by_number(&self, doc_number: &str) -> Result<Vec<Doc>, ScasError> {
        let conn = self.connect_read_only()?;
        require_table(&conn, DOC_TABLE)?;
        let cols = table_columns(&conn, DOC_TABLE)?;
        if !cols.has("doc_number") {
            return Err(ScasError::Shape(format!(
                "{DOC_TABLE} table missing column: doc_number"
            )));
        }
        let sql = format!(
            "SELECT {} FROM {DOC_TABLE} WHERE {} = ?1 ORDER BY 1",
            select_list(&cols, &DOC_COLUMNS),
            cols.expr("doc_number")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([doc_number], map_doc)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Distinct `(doc_number, nf_name)` families in the `doc` table.
    pub fn families(&self) -> Result<Vec<DocFamily>, ScasError> {
        let conn = self.connect_read_only()?;
        require_table(&conn, DOC_TABLE)?;
        let cols = table_columns(&conn, DOC_TABLE)?;
        let sql = format!(
            "SELECT DISTINCT {}, {} FROM {DOC_TABLE} ORDER BY 1, 2",
            cols.expr("doc_number"),
            cols.expr("nf_name")
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(DocFamily {
                doc_number: opt_string(row, 0)?,
                nf_name: opt_string(row, 1)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Tests linked to `doc_id`, ordered by `section_nr` then `test_id`.
    pub fn tests_for_doc(&self, doc_id: &str) -> Result<Vec<ScasTest>, ScasError> {
        let conn = self.connect_read_only()?;
        tests_for_doc_on(&conn, doc_id)
    }

    /// Tests linked to each document id, in the supplied order.
    pub fn tests_for_docs<I, S>(&self, doc_ids: I) -> Result<Vec<ScasTest>, ScasError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let conn = self.connect_read_only()?;
        let mut out = Vec::new();
        for doc_id in doc_ids {
            out.extend(tests_for_doc_on(&conn, doc_id.as_ref())?);
        }
        Ok(out)
    }

    /// Number of linked tests for every document (documents with no tests map
    /// to zero), matching the legacy `LEFT JOIN` count query.
    pub fn test_count_by_doc(&self) -> Result<BTreeMap<String, usize>, ScasError> {
        let conn = self.connect_read_only()?;
        require_table(&conn, DOC_TABLE)?;
        require_table(&conn, TEST_TO_DOC_TABLE)?;
        let doc_cols = table_columns(&conn, DOC_TABLE)?;
        let link_cols = table_columns(&conn, TEST_TO_DOC_TABLE)?;
        if !doc_cols.has("doc_id") || !link_cols.has("doc_id") || !link_cols.has("test_id") {
            return Err(ScasError::Shape(
                "doc/test_to_doc missing join columns".to_owned(),
            ));
        }
        let doc_id = doc_cols.qualified_expr("d", "doc_id");
        let link_doc_id = link_cols.qualified_expr("td", "doc_id");
        let link_test_id = link_cols.qualified_expr("td", "test_id");
        let sql = format!(
            "SELECT {doc_id}, COUNT({link_test_id}) FROM {DOC_TABLE} d \
             LEFT JOIN {TEST_TO_DOC_TABLE} td ON {link_doc_id} = {doc_id} \
             GROUP BY {doc_id} ORDER BY {doc_id}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            let key = opt_string(row, 0)?.unwrap_or_default();
            let count: i64 = row.get(1)?;
            Ok((key, usize::try_from(count.max(0)).unwrap_or(0)))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, count) = row?;
            out.insert(key, count);
        }
        Ok(out)
    }

    /// Count of rows in the `doc` table.
    pub fn document_count(&self) -> Result<u64, ScasError> {
        self.require_count(DOC_TABLE)
    }

    /// Count of rows in the `test` table.
    pub fn test_count(&self) -> Result<u64, ScasError> {
        self.require_count(TEST_TABLE)
    }

    /// Count of rows in the `test_to_doc` table.
    pub fn link_count(&self) -> Result<u64, ScasError> {
        self.require_count(TEST_TO_DOC_TABLE)
    }

    /// Count of all `ais_refinement` rows across every AIS version.
    ///
    /// Returns `0` when the optional table is absent.
    pub fn ais_refinement_count(&self) -> Result<u64, ScasError> {
        let conn = self.connect_read_only()?;
        if !table_exists(&conn, AIS_REFINEMENT_TABLE)? {
            return Ok(0);
        }
        Ok(count_table(&conn, AIS_REFINEMENT_TABLE)?)
    }

    fn require_count(&self, table: &str) -> Result<u64, ScasError> {
        let conn = self.connect_read_only()?;
        if !table_exists(&conn, table)? {
            return Err(ScasError::Shape(format!("missing table: {table}")));
        }
        Ok(count_table(&conn, table)?)
    }

    /// Latest ingested AIS `(ais_version, sha256)`.
    ///
    /// Matches legacy selection rules: if `ais_doc` exists order by
    /// `ingested_at DESC, ais_version DESC` when the column exists (otherwise
    /// `ais_version DESC`); if `ais_doc` is absent but `ais_refinement` exists
    /// fall back to `ais_refinement` ordered by `ais_version DESC`. Missing
    /// tables or SQLite errors return `None`.
    pub fn latest_ais_version(&self) -> Option<(String, Option<String>)> {
        let conn = self.connect_read_only().ok()?;
        latest_ais_version_on(&conn)
    }

    /// AIS refinements filtered to an explicit `(version, sha256)` or to the
    /// latest AIS version when `version` is `None`.
    ///
    /// The `sha256` filter is applied only when supplied and the table has a
    /// `sha256` column. Missing AIS tables return an empty list.
    pub fn ais_refinements(
        &self,
        version: Option<(&str, Option<&str>)>,
    ) -> Result<Vec<AisRefinement>, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(ais_refinements_on(&conn, version))
    }

    /// AIS refinements for a document number using the legacy dot/space
    /// stripped key match.
    pub fn ais_refinements_for_doc_number(
        &self,
        doc_number: &str,
    ) -> Result<Vec<AisRefinement>, ScasError> {
        let conn = self.connect_read_only()?;
        let wanted = doc_number_key(doc_number);
        let mut refinements = ais_refinements_on(&conn, None);
        refinements.retain(|refinement| doc_number_key(refinement.doc_number()) == wanted);
        Ok(refinements)
    }

    /// Fields for `refinement_id`, filtered by explicit or latest AIS version.
    pub fn ais_fields(
        &self,
        refinement_id: &str,
        version: Option<(&str, Option<&str>)>,
    ) -> Result<Vec<AisField>, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(ais_fields_on(&conn, refinement_id, version))
    }

    /// Spans for `refinement_id`, filtered by explicit or latest AIS version,
    /// ordered by `seq_no, token_start` when those columns exist.
    pub fn ais_spans(
        &self,
        refinement_id: &str,
        version: Option<(&str, Option<&str>)>,
    ) -> Result<Vec<AisSpan>, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(ais_spans_on(&conn, refinement_id, version))
    }

    /// Links for an explicit or latest AIS version.
    pub fn ais_links_for_version(
        &self,
        version: Option<(&str, Option<&str>)>,
    ) -> Result<Vec<AisLink>, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(ais_links_on(&conn, version))
    }

    /// All rows in `ais_doc` (latest first when `ingested_at` exists).
    pub fn ais_docs(&self) -> Result<Vec<AisDoc>, ScasError> {
        let conn = self.connect_read_only()?;
        Ok(ais_docs_on(&conn))
    }
}

/// Quote a SQLite identifier from a trusted column/table name.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[derive(Debug, Clone, Default)]
struct TableColumns {
    by_lower: BTreeMap<String, String>,
}

impl TableColumns {
    fn has(&self, name: &str) -> bool {
        self.by_lower.contains_key(&name.to_ascii_lowercase())
    }

    fn actual(&self, name: &str) -> Option<&str> {
        self.by_lower
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn expr(&self, name: &str) -> String {
        match self.actual(name) {
            Some(column) => quote_ident(column),
            None => "NULL".to_owned(),
        }
    }

    fn qualified_expr(&self, alias: &str, name: &str) -> String {
        match self.actual(name) {
            Some(column) => format!("{alias}.{}", quote_ident(column)),
            None => "NULL".to_owned(),
        }
    }
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND lower(name) = lower(?1) LIMIT 1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn count_table(conn: &Connection, table: &str) -> rusqlite::Result<u64> {
    let sql = format!("SELECT COUNT(*) FROM {}", quote_ident(table));
    let count: i64 = conn.query_row(&sql, [], |row| row.get(0))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<TableColumns> {
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut by_lower = BTreeMap::new();
    for row in rows {
        let name = row?;
        by_lower.insert(name.to_ascii_lowercase(), name);
    }
    Ok(TableColumns { by_lower })
}

fn columns_if_exists(
    conn: &Connection,
    table: &str,
    exists: bool,
) -> rusqlite::Result<TableColumns> {
    if exists {
        table_columns(conn, table)
    } else {
        Ok(TableColumns::default())
    }
}

fn require_table(conn: &Connection, table: &str) -> Result<(), ScasError> {
    if !table_exists(conn, table)? {
        return Err(ScasError::Shape(format!("missing table: {table}")));
    }
    Ok(())
}

fn require_table_columns(conn: &Connection, table: &str) -> Result<TableColumns, ScasError> {
    require_table(conn, table)?;
    Ok(table_columns(conn, table)?)
}

fn select_list(cols: &TableColumns, names: &[&str]) -> String {
    names
        .iter()
        .map(|name| cols.expr(name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn where_clause(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

fn opt_string(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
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

fn opt_i64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<i64>> {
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

fn opt_f64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Null | ValueRef::Blob(_) => None,
        ValueRef::Real(number) => Some(number),
        ValueRef::Integer(number) => Some(number as f64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.trim().parse::<f64>().ok()),
    })
}

fn map_doc(row: &Row<'_>) -> rusqlite::Result<Doc> {
    Ok(Doc {
        doc_id: opt_string(row, 0)?,
        doc_number: opt_string(row, 1)?,
        nf_name: opt_string(row, 2)?,
        release: opt_i64(row, 3)?,
        mid_v: opt_i64(row, 4)?,
        min_v: opt_i64(row, 5)?,
    })
}

fn map_test(row: &Row<'_>) -> rusqlite::Result<ScasTest> {
    Ok(ScasTest {
        test_id: opt_string(row, 0)?,
        section_nr: opt_string(row, 1)?,
        section_title: opt_string(row, 2)?,
        threat_refs: opt_string(row, 3)?,
        test_name: opt_string(row, 4)?,
        req_name: opt_string(row, 5)?,
        req_ref: opt_string(row, 6)?,
        req_desc: opt_string(row, 7)?,
        purpose: opt_string(row, 8)?,
        pre_conditions: opt_string(row, 9)?,
        exec_steps: opt_string(row, 10)?,
        exp_results: opt_string(row, 11)?,
        evidence_form: opt_string(row, 12)?,
    })
}

fn documents_on(conn: &Connection) -> Result<Vec<Doc>, ScasError> {
    require_table(conn, DOC_TABLE)?;
    let cols = table_columns(conn, DOC_TABLE)?;
    let sql = format!(
        "SELECT {} FROM {DOC_TABLE} ORDER BY 1",
        select_list(&cols, &DOC_COLUMNS)
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], map_doc)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn tests_for_doc_on(conn: &Connection, doc_id: &str) -> Result<Vec<ScasTest>, ScasError> {
    require_table(conn, TEST_TABLE)?;
    require_table(conn, TEST_TO_DOC_TABLE)?;
    let test_cols = table_columns(conn, TEST_TABLE)?;
    let link_cols = table_columns(conn, TEST_TO_DOC_TABLE)?;
    if !test_cols.has("test_id") || !link_cols.has("test_id") || !link_cols.has("doc_id") {
        return Err(ScasError::Shape(
            "test/test_to_doc missing join columns".to_owned(),
        ));
    }
    let select = TEST_COLUMNS
        .iter()
        .map(|name| test_cols.qualified_expr("t", name))
        .collect::<Vec<_>>()
        .join(", ");
    let test_id = test_cols.qualified_expr("t", "test_id");
    let link_test_id = link_cols.qualified_expr("td", "test_id");
    let link_doc_id = link_cols.qualified_expr("td", "doc_id");
    let order_section = test_cols.qualified_expr("t", "section_nr");
    let order_id = test_cols.qualified_expr("t", "test_id");
    let sql = format!(
        "SELECT {select} FROM {TEST_TABLE} t \
         INNER JOIN {TEST_TO_DOC_TABLE} td ON {link_test_id} = {test_id} \
         WHERE {link_doc_id} = ?1 \
         ORDER BY {order_section}, {order_id}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([doc_id], map_test)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn latest_ais_version_on(conn: &Connection) -> Option<(String, Option<String>)> {
    if table_exists(conn, AIS_DOC_TABLE).unwrap_or(false) {
        return latest_ais_doc_on(conn).ok().flatten();
    }
    if table_exists(conn, AIS_REFINEMENT_TABLE).unwrap_or(false) {
        return latest_ais_refinement_on(conn).ok().flatten();
    }
    None
}

fn latest_ais_doc_on(conn: &Connection) -> rusqlite::Result<Option<(String, Option<String>)>> {
    let cols = table_columns(conn, AIS_DOC_TABLE)?;
    if !cols.has("ais_version") {
        return Ok(None);
    }
    let version_expr = cols.expr("ais_version");
    let sha_expr = cols.expr("sha256");
    let order = if cols.has("ingested_at") {
        format!(
            " ORDER BY {} DESC, {version_expr} DESC LIMIT 1",
            cols.expr("ingested_at")
        )
    } else {
        format!(" ORDER BY {version_expr} DESC LIMIT 1")
    };
    let sql = format!("SELECT {version_expr}, {sha_expr} FROM {AIS_DOC_TABLE}{order}");
    query_latest_version(conn, &sql)
}

fn latest_ais_refinement_on(
    conn: &Connection,
) -> rusqlite::Result<Option<(String, Option<String>)>> {
    let cols = table_columns(conn, AIS_REFINEMENT_TABLE)?;
    if !cols.has("ais_version") {
        return Ok(None);
    }
    let version_expr = cols.expr("ais_version");
    let sha_expr = cols.expr("sha256");
    let sql = format!(
        "SELECT {version_expr}, {sha_expr} FROM {AIS_REFINEMENT_TABLE} \
         ORDER BY {version_expr} DESC LIMIT 1"
    );
    query_latest_version(conn, &sql)
}

fn query_latest_version(
    conn: &Connection,
    sql: &str,
) -> rusqlite::Result<Option<(String, Option<String>)>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(row) => {
            let version = opt_string(row, 0)?;
            let sha = opt_string(row, 1)?;
            Ok(version.map(|version| (version, sha)))
        }
        None => Ok(None),
    }
}

fn resolve_version_filter(
    conn: &Connection,
    filter: Option<(&str, Option<&str>)>,
) -> (Option<String>, Option<String>) {
    match filter {
        Some((version, sha)) => (Some(version.to_owned()), sha.map(str::to_owned)),
        None => match latest_ais_version_on(conn) {
            Some((version, sha)) => (Some(version), sha),
            None => (None, None),
        },
    }
}

fn apply_ais_version_filter(
    conn: &Connection,
    cols: &TableColumns,
    filter: Option<(&str, Option<&str>)>,
    conditions: &mut Vec<String>,
    params: &mut Vec<Value>,
) {
    let (version, sha) = resolve_version_filter(conn, filter);
    if let Some(version) = version {
        conditions.push(format!("{} = ?", cols.expr("ais_version")));
        params.push(Value::Text(version));
        if let Some(sha) = sha {
            if cols.has("sha256") {
                conditions.push(format!("{} = ?", cols.expr("sha256")));
                params.push(Value::Text(sha));
            }
        }
    }
}

fn collect_rows<T, F>(conn: &Connection, sql: &str, params: &[Value], map: F) -> Vec<T>
where
    F: Fn(&Row<'_>) -> rusqlite::Result<T>,
{
    let run = || -> rusqlite::Result<Vec<T>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), &map)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    };
    run().unwrap_or_default()
}

fn ais_refinements_on(
    conn: &Connection,
    filter: Option<(&str, Option<&str>)>,
) -> Vec<AisRefinement> {
    if !table_exists(conn, AIS_REFINEMENT_TABLE).unwrap_or(false) {
        return Vec::new();
    }
    let cols = match table_columns(conn, AIS_REFINEMENT_TABLE) {
        Ok(cols) => cols,
        Err(_) => return Vec::new(),
    };
    let select = select_list(
        &cols,
        &[
            "ais_version",
            "sha256",
            "refinement_id",
            "doc_number",
            "section_nr",
            "occurrence",
            "section_title",
            "valid_as_of",
            "test_name",
        ],
    );
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    apply_ais_version_filter(conn, &cols, filter, &mut conditions, &mut params);
    let mut sql = format!(
        "SELECT {select} FROM {AIS_REFINEMENT_TABLE}{}",
        where_clause(&conditions)
    );
    if cols.has("refinement_id") {
        sql.push_str(&format!(" ORDER BY {}", cols.expr("refinement_id")));
    }
    collect_rows(conn, &sql, &params, |row| {
        Ok(AisRefinement {
            ais_version: opt_string(row, 0)?,
            sha256: opt_string(row, 1)?,
            refinement_id: opt_string(row, 2)?,
            doc_number: opt_string(row, 3)?,
            section_nr: opt_string(row, 4)?,
            occurrence: opt_i64(row, 5)?,
            section_title: opt_string(row, 6)?,
            valid_as_of: opt_string(row, 7)?,
            test_name: opt_string(row, 8)?,
        })
    })
}

fn ais_fields_on(
    conn: &Connection,
    refinement_id: &str,
    filter: Option<(&str, Option<&str>)>,
) -> Vec<AisField> {
    if !table_exists(conn, AIS_FIELD_TABLE).unwrap_or(false) {
        return Vec::new();
    }
    let cols = match table_columns(conn, AIS_FIELD_TABLE) {
        Ok(cols) => cols,
        Err(_) => return Vec::new(),
    };
    if !cols.has("refinement_id") {
        return Vec::new();
    }
    let select = select_list(
        &cols,
        &[
            "refinement_id",
            "field",
            "baseline_text",
            "refined_text",
            "plain_text",
        ],
    );
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    conditions.push(format!("{} = ?", cols.expr("refinement_id")));
    params.push(Value::Text(refinement_id.to_owned()));
    apply_ais_version_filter(conn, &cols, filter, &mut conditions, &mut params);
    let mut sql = format!(
        "SELECT {select} FROM {AIS_FIELD_TABLE}{}",
        where_clause(&conditions)
    );
    if cols.has("field") {
        sql.push_str(&format!(" ORDER BY {}", cols.expr("field")));
    }
    collect_rows(conn, &sql, &params, |row| {
        Ok(AisField {
            refinement_id: opt_string(row, 0)?,
            field: opt_string(row, 1)?,
            baseline_text: opt_string(row, 2)?,
            refined_text: opt_string(row, 3)?,
            plain_text: opt_string(row, 4)?,
        })
    })
}

fn ais_spans_on(
    conn: &Connection,
    refinement_id: &str,
    filter: Option<(&str, Option<&str>)>,
) -> Vec<AisSpan> {
    if !table_exists(conn, AIS_SPAN_TABLE).unwrap_or(false) {
        return Vec::new();
    }
    let cols = match table_columns(conn, AIS_SPAN_TABLE) {
        Ok(cols) => cols,
        Err(_) => return Vec::new(),
    };
    if !cols.has("refinement_id") {
        return Vec::new();
    }
    let select = select_list(
        &cols,
        &[
            "refinement_id",
            "field",
            "kind",
            "text",
            "baseline_start",
            "baseline_end",
            "seq_no",
            "token_start",
        ],
    );
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    conditions.push(format!("{} = ?", cols.expr("refinement_id")));
    params.push(Value::Text(refinement_id.to_owned()));
    apply_ais_version_filter(conn, &cols, filter, &mut conditions, &mut params);
    let mut sql = format!(
        "SELECT {select} FROM {AIS_SPAN_TABLE}{}",
        where_clause(&conditions)
    );
    let mut order = Vec::new();
    if cols.has("seq_no") {
        order.push(cols.expr("seq_no"));
    }
    if cols.has("token_start") {
        order.push(cols.expr("token_start"));
    }
    if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }
    collect_rows(conn, &sql, &params, |row| {
        Ok(AisSpan {
            refinement_id: opt_string(row, 0)?,
            field: opt_string(row, 1)?,
            kind: opt_string(row, 2)?,
            text: opt_string(row, 3)?,
            baseline_start: opt_i64(row, 4)?,
            baseline_end: opt_i64(row, 5)?,
            seq_no: opt_i64(row, 6)?,
            token_start: opt_i64(row, 7)?,
        })
    })
}

fn ais_links_on(conn: &Connection, filter: Option<(&str, Option<&str>)>) -> Vec<AisLink> {
    if !table_exists(conn, AIS_LINK_TABLE).unwrap_or(false) {
        return Vec::new();
    }
    let cols = match table_columns(conn, AIS_LINK_TABLE) {
        Ok(cols) => cols,
        Err(_) => return Vec::new(),
    };
    let select = select_list(
        &cols,
        &[
            "refinement_id",
            "doc_id",
            "test_id",
            "match_method",
            "match_ratio",
            "field_ratios",
        ],
    );
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    apply_ais_version_filter(conn, &cols, filter, &mut conditions, &mut params);
    let mut sql = format!(
        "SELECT {select} FROM {AIS_LINK_TABLE}{}",
        where_clause(&conditions)
    );
    if cols.has("refinement_id") {
        sql.push_str(&format!(" ORDER BY {}", cols.expr("refinement_id")));
    }
    collect_rows(conn, &sql, &params, |row| {
        Ok(AisLink {
            refinement_id: opt_string(row, 0)?,
            doc_id: opt_string(row, 1)?,
            test_id: opt_string(row, 2)?,
            match_method: opt_string(row, 3)?,
            match_ratio: opt_f64(row, 4)?,
            field_ratios: opt_string(row, 5)?,
        })
    })
}

fn ais_docs_on(conn: &Connection) -> Vec<AisDoc> {
    if !table_exists(conn, AIS_DOC_TABLE).unwrap_or(false) {
        return Vec::new();
    }
    let cols = match table_columns(conn, AIS_DOC_TABLE) {
        Ok(cols) => cols,
        Err(_) => return Vec::new(),
    };
    let select = select_list(
        &cols,
        &[
            "ais_version",
            "ais_date",
            "source_file",
            "sha256",
            "ingested_at",
        ],
    );
    let mut sql = format!("SELECT {select} FROM {AIS_DOC_TABLE}");
    match (cols.has("ingested_at"), cols.has("ais_version")) {
        (true, true) => sql.push_str(&format!(
            " ORDER BY {} DESC, {} DESC",
            cols.expr("ingested_at"),
            cols.expr("ais_version")
        )),
        (true, false) => sql.push_str(&format!(" ORDER BY {} DESC", cols.expr("ingested_at"))),
        (false, true) => {
            sql.push_str(&format!(" ORDER BY {} DESC", cols.expr("ais_version")));
        }
        (false, false) => {}
    }
    collect_rows(conn, &sql, &[], |row| {
        Ok(AisDoc {
            ais_version: opt_string(row, 0)?,
            ais_date: opt_string(row, 1)?,
            source_file: opt_string(row, 2)?,
            sha256: opt_string(row, 3)?,
            ingested_at: opt_string(row, 4)?,
        })
    })
}
