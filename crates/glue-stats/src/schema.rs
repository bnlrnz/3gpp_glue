//! Canonical Stats SQLite schema, embedded migration and required-table
//! helpers (P4-02).
//!
//! [`STATS_SCHEMA_SQL`] is the documented legacy schema from
//! `gpp_stats/db.py` (`snapshot`, `fetch_log`, `meeting`, `person`, `org`,
//! `org_alias`, `org_ownership`, `attendance` and the four indexes). Every
//! statement uses `IF NOT EXISTS`, so the migration is safe on:
//!
//! - a new database, which gets all tables, indexes and a recorded
//!   `schema_migrations` row; and
//! - an existing legacy database that already has the tables but no
//!   `schema_migrations` table, whose rows are preserved untouched.
//!
//! [`ensure_stats_schema`] applies [`STATS_DB_MIGRATIONS`] through
//! [`glue_core::db::run_migrations`] (version 1 is the full canonical schema)
//! and enables `PRAGMA foreign_keys = ON` for the supplied connection.
//!
//! Choice of migration integration: using the shared glue-core migration
//! runner records `(1, "stats_canonical_schema", applied_at)` in
//! `schema_migrations`, matching the other role databases and giving future
//! Stats schema versions a normal additive migration path. The legacy tables
//! themselves stay byte-for-byte compatible with `gpp_stats/db.py`.

use std::collections::BTreeSet;

use glue_core::db::{run_migrations, Migration, MigrationError};
use rusqlite::Connection;

/// Exact documented legacy Stats schema (`gpp_stats/db.py::SCHEMA`).
pub const STATS_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS snapshot (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,
  key         TEXT NOT NULL,
  fetched_at  TEXT NOT NULL,
  sha256      TEXT NOT NULL,
  body        TEXT NOT NULL,
  UNIQUE(kind, key, sha256)
);

CREATE TABLE IF NOT EXISTS fetch_log (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,
  key         TEXT NOT NULL,
  status      TEXT NOT NULL,
  fetched_at  TEXT NOT NULL,
  note        TEXT
);

CREATE TABLE IF NOT EXISTS meeting (
  meeting_id  INTEGER PRIMARY KEY,
  tb_id       INTEGER,
  tb          TEXT,
  group_code  TEXT,
  type        TEXT,
  title       TEXT,
  short_title TEXT,
  start_date  TEXT,
  end_date    TEXT,
  location    TEXT,
  online      INTEGER,
  doc_count   INTEGER,
  cancelled   INTEGER DEFAULT 0,
  truncated   INTEGER DEFAULT 0,
  f2f_reported INTEGER,
  weight      REAL DEFAULT 1.0
);

CREATE TABLE IF NOT EXISTS person (
  person_id   INTEGER PRIMARY KEY,
  display     TEXT,
  first_seen  TEXT,
  last_seen   TEXT
);

CREATE TABLE IF NOT EXISTS org (
  org_id         INTEGER PRIMARY KEY,
  canonical_name TEXT NOT NULL,
  kind           TEXT
);

CREATE TABLE IF NOT EXISTS org_alias (
  alias_id      INTEGER PRIMARY KEY,
  raw_name_norm TEXT NOT NULL,
  org_id        INTEGER NOT NULL REFERENCES org(org_id),
  seen_count    INTEGER DEFAULT 0,
  source        TEXT
);

CREATE TABLE IF NOT EXISTS org_ownership (
  id                   INTEGER PRIMARY KEY,
  org_id               INTEGER NOT NULL REFERENCES org(org_id),
  version              INTEGER NOT NULL,
  ultimate_org_id      INTEGER,
  registration_country TEXT,
  owner_country        TEXT,
  worker_country       TEXT,
  method               TEXT NOT NULL,
  confidence           REAL NOT NULL,
  evidence_url         TEXT,
  decided_at           TEXT NOT NULL,
  decided_by           TEXT,
  UNIQUE(org_id, version)
);

CREATE TABLE IF NOT EXISTS attendance (
  participant_id      INTEGER PRIMARY KEY,
  person_id           INTEGER NOT NULL,
  meeting_id          INTEGER NOT NULL,
  hiring_org_id       INTEGER NOT NULL,
  representing_org_id INTEGER,
  role_raw            TEXT,
  role_class          TEXT,
  presence_type       INTEGER,
  presence_confirmed  INTEGER,
  registered_at       TEXT,
  confirmed_at        TEXT,
  registration_country TEXT,
  legacy_owner_country TEXT,
  resolution_version  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_att_meeting ON attendance(meeting_id);
CREATE INDEX IF NOT EXISTS idx_att_person ON attendance(person_id);
CREATE INDEX IF NOT EXISTS idx_att_org ON attendance(hiring_org_id);
CREATE INDEX IF NOT EXISTS idx_own_org_version ON org_ownership(org_id, version);
";

/// Embedded Stats database migrations (version 1 is the canonical schema).
pub const STATS_DB_MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "stats_canonical_schema",
    sql: STATS_SCHEMA_SQL,
}];

/// Returns the embedded Stats database migrations.
pub fn stats_migrations() -> &'static [Migration] {
    STATS_DB_MIGRATIONS
}

/// Tables that a canonical Stats database must contain, sorted by name.
///
/// The legacy graph tables are not part of `gpp_stats/db.py` and are added by
/// later migrations when graph analytics persist data.
pub const REQUIRED_TABLES: &[&str] = &[
    "attendance",
    "fetch_log",
    "meeting",
    "org",
    "org_alias",
    "org_ownership",
    "person",
    "snapshot",
];

/// Applies the canonical Stats schema migration idempotently.
///
/// Safe on new databases and on existing legacy databases that already have
/// the tables but no `schema_migrations` table: all schema statements use
/// `CREATE ... IF NOT EXISTS`, existing rows are preserved and migration
/// version 1 is recorded. Foreign keys are enabled on the connection.
pub fn ensure_stats_schema(conn: &mut Connection) -> Result<(), MigrationError> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    run_migrations(conn, STATS_DB_MIGRATIONS)
}

/// All table names currently present in `sqlite_master`.
pub fn table_names(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut statement = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = BTreeSet::new();
    for row in rows {
        tables.insert(row?);
    }
    Ok(tables)
}

/// Required Stats tables missing from `conn`, sorted by name.
pub fn missing_required_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let tables = table_names(conn)?;
    Ok(REQUIRED_TABLES
        .iter()
        .filter(|table| !tables.contains(**table))
        .map(|table| (*table).to_owned())
        .collect())
}

/// True when every table in [`REQUIRED_TABLES`] exists in `conn`.
pub fn has_required_tables(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(missing_required_tables(conn)?.is_empty())
}
