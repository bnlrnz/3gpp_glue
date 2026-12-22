//! Mirko session mail consumer/ingest (S6-19).
//!
//! This module consumes normalized [`ParsedMailMessage`] values from the
//! local mailbox reader ([`crate::mail::source`], S6-18) and writes the
//! session-owned mail rows into a portable meeting folder. It never talks to
//! the network and never modifies the source mailbox.
//!
//! # Tag scoping
//!
//! Subjects are parsed with the session policy via
//! [`crate::ingest::mail_subject::parse_subject`]. A message is accepted only
//! when its detected subject tags match the policy's [`crate::policy::IdentityPolicy`]
//! (`FirstDetected` compatibility by default; later `AnyDetected` works
//! without changing this ingest path). Untagged and foreign messages are
//! skipped and never stored in the session. The session `email.meeting_id`
//! column stores the first detected canonical tag (legacy compatibility);
//! every detected canonical tag is additionally stored in the `email.inference`
//! JSON under `meeting_tags`.
//!
//! Existing rows for tags the policy no longer accepts are pruned on every
//! ingest run. Pruning deletes the foreign emails, their mentions and FTS
//! rows, orphan threads, and provisional TDocs discovered only by email. It
//! preserves user/tracked rows, artifacts, assertions, conflicts, notes, node
//! status, hidden flags and any TDoc that is not an email-discovered
//! provisional row. See [`MailIngestor::prune_foreign`].
//!
//! # Stored copies, threading, mentions and FTS
//!
//! * Raw MIME bytes and the decoded plain-text body are stored in the meeting
//!   folder's content-addressed [`BlobStore`]; `email.raw_blob_hash` and
//!   `email.body_blob_hash` reference them and `blob` metadata rows are
//!   inserted with `INSERT OR IGNORE`.
//! * Duplicate `Message-ID`s are skipped before parsing/storing (including the
//!   deterministic `mirko-{sha256}@local` fallback for messages without a
//!   Message-ID).
//! * Threading follows legacy resolution: first existing email referenced by
//!   the combined `References`/`In-Reply-To` list (`thread_references` from
//!   S6-18), then an existing thread with the same normalized subject, else a
//!   new thread anchored at the message id.
//! * Subject TDoc mentions come from
//!   [`crate::ingest::mail_subject::SubjectInfo::tdocs`] with scope `subject`
//!   and confidence `0.9`. Body TDoc mentions are found with the policy's
//!   `TextContext::Mail` rules (full forms only; bare numeric forms and
//!   other-family/wrong-width tokens never match), exclude TDocs already
//!   mentioned in the subject, and use scope `body` and confidence `0.5`.
//! * Unknown mentioned TDocs get a minimal provisional `tdoc` row
//!   (`is_provisional = 1`, `is_tracked = 0`, `state_source = 'email'`,
//!   `raw_meta = {"discovered_by":"email"}`); existing rows are never
//!   overwritten or re-flagged.
//! * `email_fts(message_id, body)` receives `subject + "\n" + body`, matching
//!   legacy search; duplicate Message-IDs are skipped so re-ingest does not
//!   duplicate FTS rows.
//!
//! # Incremental source cursors
//!
//! [`MailIngestor::ingest_source`] scans mbox, EML-tree or Thunderbird
//! sources with S6-18 cursors and persists the serialized [`MailSourceState`]
//! in `meeting_meta` under the legacy-compatible keys:
//!
//! * `mail.mbox.state` — [`MailSourceState::Mbox`]
//! * `mail.eml.state` — [`MailSourceState::Eml`]
//! * `mail.thunderbird.state` — [`MailSourceState::Thunderbird`] (new key; the
//!   legacy config only had mbox/eml)
//!
//! State values are JSON serialized [`MailSourceState`] documents. Malformed
//! or mismatched stored state is treated as empty (a warning is reported) and
//! `Message-ID` dedup prevents duplicate session rows after a reset. Blobs are
//! written before the database transaction commits; email rows, mentions,
//! FTS rows and the new source cursor are all written in one transaction, so
//! the cursor advances atomically with the session rows (at-least-once replay
//! after a crash).

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::blobs::{BlobError, BlobStore};
use crate::config::{ConfigError, MailSettings};
use crate::db::{MirkoDb, MirkoDbError};
use crate::folder::{MeetingFolder, MeetingFolderError};
use crate::ingest::mail_subject::parse_subject;
use crate::mail::source::{
    scan_source, EmlTreeState, MailScanOptions, MailSourceError, MailSourceKind, MailSourceState,
    MailboxState, ParsedMailMessage,
};
use crate::policy::{SessionPolicy, TextContext};

/// Legacy-compatible `meeting_meta` key for the mbox source cursor.
pub const MBOX_STATE_KEY: &str = "mail.mbox.state";
/// Legacy-compatible `meeting_meta` key for the EML tree source cursor.
pub const EML_STATE_KEY: &str = "mail.eml.state";
/// `meeting_meta` key for the Thunderbird (mbox + `.sbd`) source cursor.
pub const THUNDERBIRD_STATE_KEY: &str = "mail.thunderbird.state";

/// Legacy subject mention confidence.
pub const SUBJECT_MENTION_CONFIDENCE: f64 = 0.9;
/// Legacy body mention confidence.
pub const BODY_MENTION_CONFIDENCE: f64 = 0.5;

const PRUNE_TDOC_SQL: &str = "
DELETE FROM tdoc
WHERE is_provisional = 1
  AND is_tracked = 0
  AND (
      COALESCE(source, '') = 'email'
      OR COALESCE(state_source, '') = 'email'
  )
  AND NOT EXISTS (
      SELECT 1 FROM email_mention m WHERE m.tdoc_number = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM artifact a WHERE a.tdoc_number = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM tracked_tdoc tt WHERE tt.tdoc_number = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM assertion x
      WHERE (x.subject_kind = 'tdoc' AND x.subject_ref = tdoc.tdoc_number)
         OR (x.object_kind = 'tdoc' AND x.object_ref = tdoc.tdoc_number)
  )
  AND NOT EXISTS (
      SELECT 1 FROM conflict c WHERE c.subject_ref = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM note n
      WHERE n.target_kind = 'tdoc' AND n.target_ref = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM node_status ns
      WHERE ns.target_kind = 'tdoc' AND ns.target_ref = tdoc.tdoc_number
  )
  AND NOT EXISTS (
      SELECT 1 FROM hidden_node hn
      WHERE hn.target_kind = 'tdoc' AND hn.target_ref = tdoc.tdoc_number
  )
";

type MailClock = Arc<dyn Fn() -> String + Send + Sync>;

fn default_clock() -> MailClock {
    Arc::new(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        match chrono::DateTime::<Utc>::from_timestamp(seconds, now.subsec_nanos()) {
            Some(moment) => moment.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            None => "1970-01-01T00:00:00.000000Z".to_owned(),
        }
    })
}

/// Typed errors from session mail ingest and source scanning.
#[derive(Debug, Error)]
pub enum MailIngestError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Folder(#[from] MeetingFolderError),

    #[error(transparent)]
    Db(#[from] MirkoDbError),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Blob(#[from] BlobError),

    #[error(transparent)]
    Source(#[from] MailSourceError),

    #[error("mail.{field} is required for a {kind} source")]
    MissingMailPath { kind: String, field: &'static str },

    #[error("unsupported mail kind: {0}")]
    UnsupportedMailKind(String),

    #[error("failed to encode/decode mail state JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Summary of rows removed by a foreign-mail prune.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PruneSummary {
    pub emails: usize,
    pub mentions: usize,
    pub fts_rows: usize,
    pub threads: usize,
    pub tdocs: usize,
}

/// Outcome of an ingest call, mirroring legacy `MailIngestResult` plus prune
/// counts and scan warnings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MailIngestResult {
    /// Source kind of the ingested messages/source, when known.
    pub kind: Option<MailSourceKind>,
    /// Configured/scanned source path, when known.
    pub path: Option<String>,
    /// Messages offered to message processing.
    pub examined: usize,
    /// Newly stored session emails.
    pub new_messages: usize,
    /// Duplicates, untagged messages and foreign-tag messages not stored.
    /// For an unchanged incremental source scan this matches legacy behavior
    /// and reports the current session email count.
    pub skipped: usize,
    /// Mention rows created for newly stored emails.
    pub mentions: usize,
    /// Newly created provisional TDoc numbers, in first-seen order.
    pub provisional: Vec<String>,
    /// New threads created.
    pub threads_created: usize,
    /// Scan errors (per-file errors do not abort other files) and message
    /// errors. Internal blob/database errors are returned as typed `Err`.
    pub errors: Vec<String>,
    /// Non-fatal scan/state warnings.
    pub warnings: Vec<String>,
    /// Rows removed by the foreign-mail prune run at the start of ingest.
    pub pruned: PruneSummary,
}

/// Session mail ingestor over a portable meeting folder.
///
/// Construct with [`MailIngestor::new`] from a [`MeetingFolder`] (which also
/// captures the folder's configured `mail` source for [`MailIngestor::ingest`])
/// or with [`MailIngestor::from_parts`] from a [`MirkoDb`], [`BlobStore`] and
/// [`SessionPolicy`]. The ingest path stores portable body/raw blob copies in
/// the supplied blob store only; it does not touch any central mail store.
#[derive(Clone)]
pub struct MailIngestor {
    db: MirkoDb,
    blobs: BlobStore,
    policy: SessionPolicy,
    mail: Option<MailSettings>,
    clock: MailClock,
}

impl MailIngestor {
    /// Build an ingestor from an existing meeting folder's database, blob
    /// store, effective session policy and optional configured mail source.
    pub fn new(folder: &MeetingFolder) -> Result<Self, MailIngestError> {
        let db = folder.open_db()?;
        let blobs = BlobStore::new(folder.blobs_dir());
        let policy = folder.policy()?;
        let mail = folder.config().mail.clone();
        Ok(Self {
            db,
            blobs,
            policy,
            mail,
            clock: default_clock(),
        })
    }

    /// Build an ingestor over explicit components (without a configured mail
    /// source; callers drive it with [`Self::ingest_source`] or
    /// [`Self::ingest_messages`]).
    pub fn from_parts(db: MirkoDb, blobs: BlobStore, policy: SessionPolicy) -> Self {
        Self {
            db,
            blobs,
            policy,
            mail: None,
            clock: default_clock(),
        }
    }

    /// Replace the configured mail source used by [`Self::ingest`].
    pub fn with_mail_settings(mut self, mail: Option<MailSettings>) -> Self {
        self.mail = mail;
        self
    }

    /// Provide a deterministic clock for `ingested_at` and provisional TDoc
    /// timestamps. The closure returns a legacy-shaped UTC timestamp string.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    pub fn db(&self) -> &MirkoDb {
        &self.db
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    pub fn policy(&self) -> &SessionPolicy {
        &self.policy
    }

    pub fn mail_settings(&self) -> Option<&MailSettings> {
        self.mail.as_ref()
    }

    /// Ingest using the configured `mail` section of the meeting folder.
    ///
    /// Returns an empty result when no mail source is configured (legacy
    /// behavior). `mbox` and `eml` kinds are supported by legacy config;
    /// Thunderbird folders use [`Self::ingest_source`] with
    /// [`MailSourceKind::Thunderbird`].
    pub fn ingest(&self) -> Result<MailIngestResult, MailIngestError> {
        let Some(mail) = &self.mail else {
            return Ok(MailIngestResult::default());
        };
        let options = MailScanOptions::default();
        match mail.kind.as_str() {
            "mbox" => {
                let path =
                    mail.path
                        .as_deref()
                        .ok_or_else(|| MailIngestError::MissingMailPath {
                            kind: "mbox".to_owned(),
                            field: "path",
                        })?;
                self.ingest_source(MailSourceKind::Mbox, Path::new(path), &options)
            }
            "eml" => {
                let path =
                    mail.eml_dir
                        .as_deref()
                        .ok_or_else(|| MailIngestError::MissingMailPath {
                            kind: "eml".to_owned(),
                            field: "eml_dir",
                        })?;
                self.ingest_source(MailSourceKind::Eml, Path::new(path), &options)
            }
            other => Err(MailIngestError::UnsupportedMailKind(other.to_owned())),
        }
    }

    /// Scan a local mailbox source using its persisted S6-18 cursor state,
    /// ingest accepted messages, prune foreign rows and persist the new cursor
    /// in one database transaction.
    ///
    /// State is stored in `meeting_meta` under
    /// [`source_state_key(kind)`](source_state_key). Blob files are published
    /// before the transaction commits; rows and cursor commit together.
    pub fn ingest_source(
        &self,
        kind: MailSourceKind,
        path: &Path,
        options: &MailScanOptions,
    ) -> Result<MailIngestResult, MailIngestError> {
        let state_key = source_state_key(kind);
        let mut connection = self.db.connect()?;
        let (state, mut warnings) = load_source_state(&connection, state_key, kind)?;
        let outcome = scan_source(kind, path, &state, options)?;
        warnings.extend(outcome.warnings.iter().cloned());
        let errors = outcome.errors.clone();

        let observed_at = (self.clock)();
        let tx = connection.transaction()?;
        let pruned = self.prune_foreign_conn(&tx)?;
        let processed = if outcome.messages.is_empty() {
            // Legacy behavior: when an incremental scan selects no messages,
            // `skipped` reports the current session email count.
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM email", [], |row| row.get(0))?;
            ProcessOutcome {
                skipped: usize::try_from(count).unwrap_or(0),
                ..ProcessOutcome::default()
            }
        } else {
            self.process_messages_conn(&tx, &outcome.messages, &observed_at)?
        };
        write_source_state(&tx, state_key, &outcome.new_state)?;
        tx.commit()?;

        let mut provisional = Vec::new();
        for tdoc in processed.provisional {
            if !provisional.contains(&tdoc) {
                provisional.push(tdoc);
            }
        }
        Ok(MailIngestResult {
            kind: Some(outcome.source_kind),
            path: Some(outcome.source_path),
            examined: processed.examined,
            new_messages: processed.new_messages,
            skipped: processed.skipped,
            mentions: processed.mentions,
            provisional,
            threads_created: processed.threads_created,
            errors,
            warnings,
            pruned,
        })
    }

    /// Ingest an in-memory batch of already parsed messages (for example from
    /// a central mail store or a caller-driven S6-18 scan).
    ///
    /// Foreign rows for the current policy are pruned first. The source kind
    /// and path in the result come from the first message, when present.
    pub fn ingest_messages(
        &self,
        messages: &[ParsedMailMessage],
    ) -> Result<MailIngestResult, MailIngestError> {
        let mut connection = self.db.connect()?;
        let observed_at = (self.clock)();
        let tx = connection.transaction()?;
        let pruned = self.prune_foreign_conn(&tx)?;
        let processed = if messages.is_empty() {
            ProcessOutcome::default()
        } else {
            self.process_messages_conn(&tx, messages, &observed_at)?
        };
        tx.commit()?;

        let mut provisional = Vec::new();
        for tdoc in processed.provisional {
            if !provisional.contains(&tdoc) {
                provisional.push(tdoc);
            }
        }
        Ok(MailIngestResult {
            kind: messages.first().map(|message| message.source_kind),
            path: messages.first().map(|message| message.source_path.clone()),
            examined: processed.examined,
            new_messages: processed.new_messages,
            skipped: processed.skipped,
            mentions: processed.mentions,
            provisional,
            threads_created: processed.threads_created,
            errors: Vec::new(),
            warnings: Vec::new(),
            pruned,
        })
    }

    /// Convenience wrapper for a single parsed message.
    pub fn ingest_message(
        &self,
        message: &ParsedMailMessage,
    ) -> Result<MailIngestResult, MailIngestError> {
        self.ingest_messages(std::slice::from_ref(message))
    }

    /// Prune session mail rows that are foreign under the current policy.
    ///
    /// Deletes foreign emails, their mentions and FTS rows, orphan threads,
    /// and provisional TDocs discovered only by email that are not referenced
    /// by any preserved user/tracked/artifact/assertion/conflict/note/status/
    /// hidden row.
    pub fn prune_foreign(&self) -> Result<PruneSummary, MailIngestError> {
        let mut connection = self.db.connect()?;
        let tx = connection.transaction()?;
        let summary = self.prune_foreign_conn(&tx)?;
        tx.commit()?;
        Ok(summary)
    }

    fn process_messages_conn(
        &self,
        conn: &Connection,
        messages: &[ParsedMailMessage],
        observed_at: &str,
    ) -> Result<ProcessOutcome, MailIngestError> {
        let mut outcome = ProcessOutcome::default();
        for message in messages {
            outcome.examined += 1;
            match self.ingest_one(conn, message, observed_at)? {
                None => outcome.skipped += 1,
                Some(single) => {
                    outcome.new_messages += 1;
                    outcome.mentions += single.mentions;
                    outcome.threads_created += usize::from(single.thread_created);
                    for tdoc in single.provisional {
                        if !outcome.provisional.contains(&tdoc) {
                            outcome.provisional.push(tdoc);
                        }
                    }
                }
            }
        }
        Ok(outcome)
    }

    fn ingest_one(
        &self,
        conn: &Connection,
        message: &ParsedMailMessage,
        observed_at: &str,
    ) -> Result<Option<SingleOutcome>, MailIngestError> {
        let message_id = message.effective_message_id();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM email WHERE message_id = ?1",
                [message_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Ok(None);
        }

        let subject = message.subject.clone();
        let parsed = parse_subject(&subject, &self.policy);
        if !parsed.matches_policy(&self.policy.identity) {
            return Ok(None);
        }

        let body = message.body.as_str();
        let normalized_subject = if parsed.normalized_subject.is_empty() {
            message_id.clone()
        } else {
            parsed.normalized_subject.clone()
        };
        let references = message.thread_references.clone();

        let agenda_item = parsed.agenda_item().map(str::to_owned);
        let meeting_id = parsed
            .meeting_id
            .clone()
            .unwrap_or_else(|| self.policy.identity.meeting_id.clone());
        let detected_tags = parsed.detected_tag_canonicals();

        let mut mentions: Vec<(String, &'static str, f64)> = Vec::new();
        for tdoc in &parsed.tdocs {
            mentions.push((tdoc.clone(), "subject", SUBJECT_MENTION_CONFIDENCE));
        }
        let mut seen_body: Vec<String> = parsed.tdocs.clone();
        for found in self
            .policy
            .tdoc
            .matches_for_context(body, TextContext::Mail)
        {
            if seen_body.contains(&found.canonical) {
                continue;
            }
            seen_body.push(found.canonical.clone());
            mentions.push((found.canonical, "body", BODY_MENTION_CONFIDENCE));
        }

        let inference = json!({
            "meeting_id": &parsed.inference.meeting_id,
            "agenda_items": &parsed.inference.agenda_items,
            "tdocs": &parsed.inference.tdocs,
            "working_rev": &parsed.inference.working_rev,
            "source_hints": &parsed.inference.source_hints,
            "hint_kind": &parsed.inference.hint_kind,
            "references": &references,
            "message_id": &message_id,
            "meeting_tags": &detected_tags,
        });
        let inference_json = serde_json::to_string(&inference)?;

        // Publish content-addressed blob files before mutating the database.
        let raw_blob = self.blobs.add_bytes(&message.raw)?;
        let body_blob = self.blobs.add_bytes(message.body.as_bytes())?;

        let (thread_id, thread_created) =
            resolve_thread(conn, &message_id, &references, &normalized_subject)?;

        for blob in [&raw_blob, &body_blob] {
            conn.execute(
                "INSERT OR IGNORE INTO blob(hash, size) VALUES (?1, ?2)",
                params![blob.hash.as_str(), blob.size as i64],
            )?;
        }

        conn.execute(
            "INSERT INTO email(message_id, thread_id, subject, from_addr, to_addrs, cc_addrs, date_utc, agenda_item, meeting_id, body_blob_hash, raw_blob_hash, ingested_at, inference) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                message_id.as_str(),
                thread_id,
                subject.as_str(),
                message.from.as_str(),
                message.to.as_str(),
                message.cc.as_str(),
                message.date_utc.as_deref(),
                agenda_item.as_deref(),
                meeting_id.as_str(),
                body_blob.hash.as_str(),
                raw_blob.hash.as_str(),
                observed_at,
                inference_json.as_str(),
            ],
        )?;
        let email_id = conn.last_insert_rowid();

        let fts_body = format!("{subject}\n{body}");
        conn.execute(
            "INSERT INTO email_fts(message_id, body) VALUES (?1, ?2)",
            params![message_id.as_str(), fts_body.as_str()],
        )?;

        let mut provisional = Vec::new();
        for (tdoc, scope, confidence) in &mentions {
            if ensure_tdoc(conn, tdoc, observed_at)? && !provisional.contains(tdoc) {
                provisional.push(tdoc.clone());
            }
            conn.execute(
                "INSERT OR IGNORE INTO email_mention(email_id, tdoc_number, scope, confidence) VALUES (?1, ?2, ?3, ?4)",
                params![email_id, tdoc.as_str(), scope, confidence],
            )?;
        }

        Ok(Some(SingleOutcome {
            mentions: mentions.len(),
            thread_created,
            provisional,
        }))
    }

    fn prune_foreign_conn(&self, conn: &Connection) -> Result<PruneSummary, MailIngestError> {
        let mut statement = conn.prepare("SELECT id, meeting_id, inference FROM email")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut foreign = Vec::new();
        for row in rows {
            let (id, meeting_id, inference) = row?;
            if self.email_is_foreign(meeting_id.as_deref(), inference.as_deref()) {
                foreign.push(id);
            }
        }
        drop(statement);

        let mut summary = PruneSummary::default();
        if !foreign.is_empty() {
            conn.execute_batch(
                "DROP TABLE IF EXISTS temp.foreign_email;
                 CREATE TEMP TABLE foreign_email(id INTEGER PRIMARY KEY);",
            )?;
            let insert_result = (|| -> Result<(), rusqlite::Error> {
                let mut insert = conn.prepare("INSERT INTO temp.foreign_email(id) VALUES (?1)")?;
                for id in &foreign {
                    insert.execute([*id])?;
                }
                Ok(())
            })();
            if let Err(error) = insert_result {
                let _ = conn.execute_batch("DROP TABLE IF EXISTS temp.foreign_email");
                return Err(error.into());
            }

            conn.execute(
                "DELETE FROM email_mention WHERE email_id IN (SELECT id FROM temp.foreign_email)",
                [],
            )?;
            summary.mentions = usize::try_from(conn.changes()).unwrap_or(0);

            conn.execute(
                "DELETE FROM email_fts WHERE message_id IN (SELECT message_id FROM email WHERE id IN (SELECT id FROM temp.foreign_email))",
                [],
            )?;
            summary.fts_rows = usize::try_from(conn.changes()).unwrap_or(0);

            conn.execute(
                "DELETE FROM email WHERE id IN (SELECT id FROM temp.foreign_email)",
                [],
            )?;
            summary.emails = usize::try_from(conn.changes()).unwrap_or(0);

            conn.execute_batch("DROP TABLE IF EXISTS temp.foreign_email")?;
        }

        conn.execute(
            "DELETE FROM thread WHERE id NOT IN (SELECT thread_id FROM email WHERE thread_id IS NOT NULL)",
            [],
        )?;
        summary.threads = usize::try_from(conn.changes()).unwrap_or(0);

        conn.execute(PRUNE_TDOC_SQL, [])?;
        summary.tdocs = usize::try_from(conn.changes()).unwrap_or(0);

        Ok(summary)
    }

    fn email_is_foreign(&self, meeting_id: Option<&str>, inference: Option<&str>) -> bool {
        let mut tags: Vec<String> = Vec::new();
        if let Some(raw) = inference {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                if let Some(array) = value.get("meeting_tags").and_then(|v| v.as_array()) {
                    for item in array {
                        if let Some(tag) = item.as_str() {
                            if !tag.trim().is_empty() {
                                tags.push(tag.to_owned());
                            }
                        }
                    }
                }
            }
        }
        if tags.is_empty() {
            if let Some(tag) = meeting_id {
                if !tag.trim().is_empty() {
                    tags.push(tag.to_owned());
                }
            }
        }
        !self.policy.identity.accepts_detected(&tags)
    }
}

#[derive(Default)]
struct ProcessOutcome {
    examined: usize,
    new_messages: usize,
    skipped: usize,
    mentions: usize,
    provisional: Vec<String>,
    threads_created: usize,
}

struct SingleOutcome {
    mentions: usize,
    thread_created: bool,
    provisional: Vec<String>,
}

/// Persisted `meeting_meta` key for a source kind.
pub fn source_state_key(kind: MailSourceKind) -> &'static str {
    match kind {
        MailSourceKind::Mbox => MBOX_STATE_KEY,
        MailSourceKind::Eml => EML_STATE_KEY,
        MailSourceKind::Thunderbird => THUNDERBIRD_STATE_KEY,
    }
}

fn default_source_state(kind: MailSourceKind) -> MailSourceState {
    match kind {
        MailSourceKind::Mbox => MailSourceState::Mbox(MailboxState::default()),
        MailSourceKind::Thunderbird => MailSourceState::Thunderbird(MailboxState::default()),
        MailSourceKind::Eml => MailSourceState::Eml(EmlTreeState::default()),
    }
}

fn state_kind(state: &MailSourceState) -> MailSourceKind {
    match state {
        MailSourceState::Mbox(_) => MailSourceKind::Mbox,
        MailSourceState::Eml(_) => MailSourceKind::Eml,
        MailSourceState::Thunderbird(_) => MailSourceKind::Thunderbird,
    }
}

fn load_source_state(
    conn: &Connection,
    key: &str,
    kind: MailSourceKind,
) -> Result<(MailSourceState, Vec<String>), MailIngestError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM meeting_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok((default_source_state(kind), Vec::new()));
    };
    match serde_json::from_str::<MailSourceState>(&raw) {
        Ok(state) if state_kind(&state) == kind => Ok((state, Vec::new())),
        Ok(_) => Ok((
            default_source_state(kind),
            vec![format!(
                "stored state at {key} is for a different source kind; resetting cursors"
            )],
        )),
        Err(error) => Ok((
            default_source_state(kind),
            vec![format!(
                "stored state at {key} is malformed ({error}); resetting cursors"
            )],
        )),
    }
}

fn write_source_state(
    conn: &Connection,
    key: &str,
    state: &MailSourceState,
) -> Result<(), MailIngestError> {
    let encoded = serde_json::to_string(state)?;
    conn.execute(
        "INSERT INTO meeting_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, encoded],
    )?;
    Ok(())
}

fn resolve_thread(
    conn: &Connection,
    message_id: &str,
    references: &[String],
    normalized_subject: &str,
) -> Result<(i64, bool), rusqlite::Error> {
    for reference in references {
        let thread: Option<Option<i64>> = conn
            .query_row(
                "SELECT thread_id FROM email WHERE message_id = ?1",
                [reference.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(Some(thread_id)) = thread {
            return Ok((thread_id, false));
        }
    }

    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM thread WHERE normalized_subject = ?1 ORDER BY id LIMIT 1",
            [normalized_subject],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(thread_id) = existing {
        return Ok((thread_id, false));
    }

    conn.execute(
        "INSERT INTO thread(root_message_id, normalized_subject) VALUES (?1, ?2)",
        params![message_id, normalized_subject],
    )?;
    Ok((conn.last_insert_rowid(), true))
}

/// Create a minimal provisional TDoc row when `tdoc_number` does not exist.
/// Existing rows are never modified; returns `true` when a new row was
/// inserted.
fn ensure_tdoc(
    conn: &Connection,
    tdoc_number: &str,
    observed_at: &str,
) -> Result<bool, MailIngestError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tdoc WHERE tdoc_number = ?1",
            [tdoc_number],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_some() {
        return Ok(false);
    }
    let raw_meta = json!({"discovered_by": "email"}).to_string();
    conn.execute(
        "INSERT INTO tdoc(tdoc_number, state_source, first_seen_at, last_seen_at, is_tracked, is_provisional, raw_meta) VALUES (?1, 'email', ?2, ?2, 0, 1, ?3)",
        params![tdoc_number, observed_at, raw_meta],
    )?;
    Ok(true)
}
