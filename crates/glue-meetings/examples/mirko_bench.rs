//! Phase 6 Mirko single-session benchmark (`S6-35`, `B` optional evidence).
//!
//! Run offline in release mode:
//!
//! `cargo run --release -p glue-meetings --example mirko_bench`
//!
//! Builds a deterministic synthetic single-meeting dataset in a temporary
//! directory from synthetic fixtures plus an in-code fictional mbox corpus,
//! then exercises a representative session workflow: full sync + ingest cycle,
//! idempotent second cycle, lazy-draft fetch, all-TDocs Markdown export,
//! finalize/mirror, lineage filter + layout and repository reads/status. No
//! network, external process, real meeting data or private mailbox is used;
//! the temporary directory is removed on exit. RSS values are read from
//! `/proc/self/status` (`VmRSS`/`VmHWM`) and `peak_rss_mib` is the process
//! high-water mark.

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_meetings::config::MailSettings;
use glue_meetings::export::{ExportOptions, FinalizeOptions};
use glue_meetings::folder::MeetingFolder;
use glue_meetings::lineage::filter::{visible_lineage, LineageFilters};
use glue_meetings::lineage::layout::layout_lineage;
use glue_meetings::repository::lineage::{lineage, LineageQuery};
use glue_meetings::repository::tdocs::{
    get_tdoc, list_mail, list_tdocs, search_mail, timeline, MailListQuery, TdocListQuery,
};
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::sync::FetchOptions;
use glue_meetings::transport::LocalMeetingTransport;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::tempdir;

const AGENDA_FILENAME: &str = "AgendaWithTdocAllocation_2026-10-16_14h37.htm";
const EXCEL_FILENAME: &str = "S3-26_meeting_allocation.xlsx";
const DRAFT_S3_269001: &str = "Inbox/Drafts/draft_S3-269001-r1.docx";
const MAIL_MESSAGES: usize = 200;
const LINEAGE_ITERATIONS: usize = 20;
const READ_ITERATIONS: usize = 100;
const STATUS_ITERATIONS: usize = 50;
const SESSION_TARGET_MIB: f64 = 75.0;
const HEAVY_TARGET_MIB: f64 = 300.0;

type BenchResult<T> = Result<T, Box<dyn Error>>;

fn main() -> BenchResult<()> {
    let temp = tempdir()?;
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mirko");
    let source_root = temp.path().join("source");
    let mbox_path = temp.path().join("synthetic-bench.mbox");
    write_source_tree(&fixtures, &source_root)?;
    write_synthetic_mbox(&mbox_path, MAIL_MESSAGES)?;

    let config_text = fs::read_to_string(fixtures.join("configs/minimal.json"))?;
    let config: Value = serde_json::from_str(&config_text)?;
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), config)?;
    let endpoint_id = folder.config().source.endpoint_id();
    let transport = Arc::new(LocalMeetingTransport::new(&source_root, endpoint_id)?);
    let runtime = SessionRuntime::from_folder_with_transport(folder, transport)?
        .with_now(fixed_now())
        .with_mail_settings(Some(MailSettings {
            kind: "mbox".to_owned(),
            path: Some(mbox_path.to_string_lossy().into_owned()),
            eml_dir: None,
        }));

    let agenda_bytes = fs::read(fixtures.join("agenda/agenda_synthetic.htm"))
        .expect("read synthetic agenda fixture");
    let excel_bytes = fs::read(fixtures.join("agenda/allocation_synthetic.xlsx"))
        .expect("read synthetic allocation workbook fixture");
    println!(
        "dataset=synthetic_mirko_bench agenda_bytes={} excel_bytes={} mbox_messages={} drafts=2 lazy_drafts=true",
        agenda_bytes.len(),
        excel_bytes.len(),
        MAIL_MESSAGES
    );

    let (baseline_rss, baseline_peak) = rss_mib()?;
    println!(
        "operation=baseline elapsed_ms=0.00 peak_rss_mib={baseline_peak:.2} rss_current_mib={baseline_rss:.2} session_target_mib={SESSION_TARGET_MIB:.0}"
    );

    let started = Instant::now();
    let cycle = runtime.sync_cycle()?;
    let elapsed = started.elapsed();
    if cycle.outcome.status != "ok" {
        return Err(std::io::Error::other(format!(
            "sync cycle degraded: {:?}",
            cycle.outcome.errors
        ))
        .into());
    }
    let counts = dataset_counts(&runtime)?;
    report_operation(
        "sync_cycle",
        elapsed,
        &format!(
            "fetched={} deferred={} excel={} agenda={} drafts_attached={} mail_new={} tdocs={} emails={} artifacts={} blobs={}",
            cycle.outcome.fetched,
            cycle.outcome.deferred,
            cycle.outcome.excel.as_deref().unwrap_or("none"),
            cycle.outcome.agenda.as_deref().unwrap_or("none"),
            cycle
                .outcome
                .drafts
                .as_ref()
                .map(|result| result.attached)
                .unwrap_or(0),
            cycle
                .outcome
                .mail
                .as_ref()
                .map(|result| result.new_messages)
                .unwrap_or(0),
            counts.0,
            counts.1,
            counts.2,
            counts.3
        ),
    )?;

    let started = Instant::now();
    let second = runtime.sync_now()?;
    let elapsed = started.elapsed();
    if second.outcome.status != "ok" {
        return Err(std::io::Error::other(format!(
            "second sync cycle degraded: {:?}",
            second.outcome.errors
        ))
        .into());
    }
    report_operation(
        "sync_now_idempotent",
        elapsed,
        &format!(
            "fetched={} deferred={} excel={} agenda={} mail_new={}",
            second.outcome.fetched,
            second.outcome.deferred,
            second.outcome.excel.as_deref().unwrap_or("none"),
            second.outcome.agenda.as_deref().unwrap_or("none"),
            second
                .outcome
                .mail
                .as_ref()
                .map(|result| result.new_messages)
                .unwrap_or(0)
        ),
    )?;

    let started = Instant::now();
    let fetched = runtime.fetch_tdoc(
        "S3-269001",
        &FetchOptions::default().with_include_lineage(false),
    )?;
    let elapsed = started.elapsed();
    if !fetched
        .outcome
        .fetched
        .iter()
        .any(|path| path == DRAFT_S3_269001)
    {
        return Err(std::io::Error::other(format!(
            "expected lazy draft fetch for {DRAFT_S3_269001}, got {:?}",
            fetched.outcome.fetched
        ))
        .into());
    }
    report_operation(
        "fetch_tdoc_draft",
        elapsed,
        &format!("fetched={}", fetched.outcome.fetched.len()),
    )?;

    let started = Instant::now();
    let exported = runtime.export_markdown(
        &ExportOptions {
            tracked_only: false,
            include_mail: true,
            ..ExportOptions::default()
        },
        Some(fixed_now()),
    )?;
    let elapsed = started.elapsed();
    report_operation(
        "export_markdown_all_mail",
        elapsed,
        &format!(
            "bytes={} relative_path={}",
            exported.outcome.markdown.len(),
            exported.outcome.relative_path
        ),
    )?;

    let started = Instant::now();
    let finalized = runtime.finalize(
        &FinalizeOptions {
            include_mail: true,
            mirror: true,
        },
        Some(fixed_now()),
    )?;
    let elapsed = started.elapsed();
    report_operation(
        "finalize_with_mirror",
        elapsed,
        &format!(
            "export_path={} mirror_links={}",
            finalized.outcome.export_path, finalized.outcome.mirror_links
        ),
    )?;

    let started = Instant::now();
    let mut visible_nodes = 0usize;
    let mut visible_edges = 0usize;
    {
        let conn = runtime.db().connect_read_only()?;
        let query = LineageQuery {
            tracked_only: false,
            include_inactive: true,
            include_drafts: true,
        };
        let filters = LineageFilters::default();
        for _ in 0..LINEAGE_ITERATIONS {
            let graph = lineage(&conn, &query)?;
            let visible = visible_lineage(&graph, &filters);
            let layout = layout_lineage(&visible);
            visible_nodes = layout.nodes.len();
            visible_edges = layout.edges.len();
        }
    }
    let elapsed = started.elapsed();
    report_operation(
        "lineage_filter_layout",
        elapsed,
        &format!(
            "iterations={LINEAGE_ITERATIONS} avg_ms={:.3} layout_nodes={visible_nodes} layout_edges={visible_edges}",
            elapsed.as_secs_f64() * 1000.0 / LINEAGE_ITERATIONS as f64
        ),
    )?;

    let started = Instant::now();
    let mut read_rows = 0usize;
    {
        let conn = runtime.db().connect_read_only()?;
        for _ in 0..READ_ITERATIONS {
            read_rows += list_tdocs(&conn, &TdocListQuery::default())?.len();
            let detail = get_tdoc(&conn, "S3-269001")?;
            read_rows += detail.notes.len() + detail.artifacts.len();
            read_rows += timeline(&conn, "S3-269001")?.len();
            read_rows += list_mail(&conn, &MailListQuery::default())?.len();
            read_rows += search_mail(&conn, "synthetic", 20)?.len();
        }
    }
    let elapsed = started.elapsed();
    report_operation(
        "repository_reads",
        elapsed,
        &format!(
            "iterations={READ_ITERATIONS} avg_ms={:.3} rows_aggregate={read_rows}",
            elapsed.as_secs_f64() * 1000.0 / READ_ITERATIONS as f64
        ),
    )?;

    let started = Instant::now();
    let mut status_health = String::new();
    for _ in 0..STATUS_ITERATIONS {
        let status = runtime.status();
        status_health = format!("{}/ok={}", status.status, status.health.ok);
        let _ = runtime.health();
    }
    let elapsed = started.elapsed();
    report_operation(
        "runtime_status",
        elapsed,
        &format!(
            "iterations={STATUS_ITERATIONS} avg_ms={:.3} health={status_health}",
            elapsed.as_secs_f64() * 1000.0 / STATUS_ITERATIONS as f64
        ),
    )?;

    let (final_rss, final_peak) = rss_mib()?;
    let session_ok = final_peak <= SESSION_TARGET_MIB;
    let heavy_ok = final_peak <= HEAVY_TARGET_MIB;
    println!(
        "rss_target_session_mib={SESSION_TARGET_MIB:.0} rss_target_heavy_mib={HEAVY_TARGET_MIB:.0} baseline_peak_rss_mib={baseline_peak:.2} final_rss_mib={final_rss:.2} final_peak_rss_mib={final_peak:.2} session_within_target={session_ok} heavy_within_target={heavy_ok} operations={} benchmark_ok=true",
        runtime.list_operations(1000)?.len()
    );
    if !session_ok {
        eprintln!(
            "warning: final peak RSS {final_peak:.2} MiB exceeds the {SESSION_TARGET_MIB:.0} MiB Mirko session idle target"
        );
    }
    if !heavy_ok {
        eprintln!(
            "warning: final peak RSS {final_peak:.2} MiB exceeds the {HEAVY_TARGET_MIB:.0} MiB heavy-operation target"
        );
    }
    Ok(())
}

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T12:00:00Z")
        .expect("valid fixed benchmark timestamp")
        .with_timezone(&Utc)
}

fn fixed_mtime() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-16T10:00:05Z")
        .expect("valid fixed fixture mtime")
        .with_timezone(&Utc)
}

fn set_mtime(path: &Path, moment: DateTime<Utc>) {
    let seconds = u64::try_from(moment.timestamp()).expect("positive timestamp");
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set file mtime");
}

fn write_file(path: &Path, bytes: &[u8], moment: DateTime<Utc>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write synthetic source file");
    set_mtime(path, moment);
}

fn write_source_tree(fixtures: &Path, source_root: &Path) -> BenchResult<()> {
    let moment = fixed_mtime();
    write_file(
        &source_root.join(AGENDA_FILENAME),
        &fs::read(fixtures.join("agenda/agenda_synthetic.htm"))?,
        moment,
    );
    write_file(
        &source_root.join(EXCEL_FILENAME),
        &fs::read(fixtures.join("agenda/allocation_synthetic.xlsx"))?,
        moment,
    );
    write_file(
        &source_root.join("Inbox/Drafts/draft_S3-269001-r1.docx"),
        b"synthetic benchmark draft one",
        moment,
    );
    write_file(
        &source_root.join("Inbox/Drafts/draft_S3-269002-r1.docx"),
        b"synthetic benchmark draft two",
        moment,
    );
    Ok(())
}

fn write_synthetic_mbox(path: &Path, message_count: usize) -> BenchResult<()> {
    let mut content = String::new();
    for index in 1..=message_count {
        if index > 1 {
            content.push('\n');
        }
        content.push_str(&format!(
            "From bench@test.invalid Mon Oct 12 09:00:00 2026\n\
             From: Bench Sender <bench@test.invalid>\n\
             To: SA3 Delegates <delegates@example.invalid>\n\
             Subject: [SA3#900] Synthetic benchmark message {index:03}\n\
             Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
             Message-ID: <bench-{index:03}@mail.example.invalid>\n\
             MIME-Version: 1.0\n\
             Content-Type: text/plain; charset=utf-8\n\
             \n\
             Synthetic benchmark message {index:03} mentions S3-269001 and S3-269002 for deterministic mail-ingest measurement. \
             All content is fictional fixture text.\n"
        ));
    }
    fs::write(path, content)?;
    set_mtime(path, fixed_mtime());
    Ok(())
}

fn dataset_counts(runtime: &SessionRuntime) -> BenchResult<(i64, i64, i64, i64)> {
    let conn = runtime.db().connect_read_only()?;
    Ok((
        count(&conn, "tdoc")?,
        count(&conn, "email")?,
        count(&conn, "artifact")?,
        count(&conn, "blob")?,
    ))
}

fn count(conn: &Connection, table: &str) -> BenchResult<i64> {
    Ok(
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?,
    )
}

fn report_operation(name: &str, elapsed: Duration, extra: &str) -> BenchResult<()> {
    let (rss, peak) = rss_mib()?;
    println!(
        "operation={name} elapsed_ms={:.2} peak_rss_mib={peak:.2} rss_current_mib={rss:.2} {extra}",
        elapsed.as_secs_f64() * 1000.0
    );
    Ok(())
}

fn rss_mib() -> BenchResult<(f64, f64)> {
    let status = fs::read_to_string("/proc/self/status")?;
    let mut current = None;
    let mut peak = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            current = parse_kib(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak = parse_kib(rest);
        }
    }
    let current = current.ok_or("VmRSS unavailable from /proc/self/status")?;
    let peak = peak.ok_or("VmHWM unavailable from /proc/self/status")?;
    Ok((current / 1024.0, peak / 1024.0))
}

fn parse_kib(rest: &str) -> Option<f64> {
    let value = rest.split_whitespace().next()?.parse::<f64>().ok()?;
    Some(value)
}
