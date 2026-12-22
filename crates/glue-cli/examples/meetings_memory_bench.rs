//! Phase 7 multi-session memory benchmark (`S7-30`, `B`).
//!
//! Run offline in release mode:
//!
//! `cargo run --release -p glue-cli --example meetings_memory_bench`
//!
//! Builds a deterministic synthetic offline dataset in a temporary directory:
//! a supervisor runtime with registered sessions (fake spawner/probe/clock and
//! low PBKDF2 iteration count; no real process is spawned), a central shared
//! mail service/store with synthetic mbox, EML-tree and Thunderbird sources
//! scanned through `CentralMailService`, the streaming Unix-socket
//! `GatewayProxy` with a fake upstream (JSON + chunked SSE), and several
//! session runtimes opened from the supervisor-created portable folders that
//! consume central mail through a store-backed fake client. No network,
//! external process, real meeting data or private mailbox is used; the
//! temporary directory is removed on exit.
//!
//! RSS values are read from Linux `/proc/self/status` (`VmRSS`/`VmHWM`). All
//! components share one process, so the high-water mark is a conservative
//! in-process measurement that includes the benchmark harness and every
//! resident component; it is not a multi-process or systemd cgroup RSS
//! measurement. The `supervisor_gateway_mail_peak_rss_mib` value is sampled
//! after the supervisor, central mail and gateway phases complete and before
//! any session runtime is opened; the final peak includes the shared process
//! plus session runtimes.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, StatusCode};
use chrono::{DateTime, Utc};
use glue_core::config::MeetingsConfig;
use glue_meetings::folder::MeetingFolder;
use glue_meetings::mail::consumer::{
    CentralMailClient, CentralMailClientError, CentralOccurrencePage, CentralOccurrenceQuery,
};
use glue_meetings::mail::service::CentralMailService;
use glue_meetings::mail::source::MailSourceKind;
use glue_meetings::mail::sources::{add_source, list_sources, MailSource, MailSourceInput};
use glue_meetings::mail::store::CentralMailStore;
use glue_meetings::runtime::SessionRuntime;
use glue_meetings::supervisor::api::CreateSessionRequest;
use glue_meetings::supervisor::credentials::Pbkdf2Params;
use glue_meetings::supervisor::lifecycle::{
    HealthProbe, HealthStatus, LifecycleClock, LifecycleConfig, LifecycleManager, ManagedProcess,
    ProbeError, ProcessError, ProcessIdentity, ProcessSignal, ProcessTable, SessionSpawner,
    Sleeper, SpawnError, SpawnRequest,
};
use glue_meetings::supervisor::models::{DesiredState, SessionRecord};
use glue_meetings::supervisor::registry::SupervisorRegistry;
use glue_meetings::supervisor::runtime::{RuntimeParts, SupervisorRuntime};
use glue_meetings::supervisor::trash::TrashStore;
use glue_meetings::transport::{LocalMeetingTransport, MeetingTransport};
use glue_web::gateway::{GatewayConfig, GatewayProxy};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const SESSIONS: usize = 12;
const SESSION_RUNTIMES: usize = 6;
const MBOX_MESSAGES: usize = 240;
const EML_MESSAGES: usize = 40;
const THUNDERBIRD_MESSAGES: usize = 40;
const MAIL_TAGS: [&str; 4] = ["SA3#900", "SA3#901", "SA3#902", "SA3#903"];
const UNTAGGED_EVERY: usize = 10;
const GATEWAY_JSON_REQUESTS: usize = 8;
const GATEWAY_SSE_REQUESTS: usize = 4;
const SUPERVISOR_GATEWAY_MAIL_TARGET_MIB: f64 = 75.0;
const SESSION_TARGET_MIB: f64 = 75.0;
const HEAVY_TARGET_MIB: f64 = 300.0;
const FIXED_TIMESTAMP: &str = "2026-10-16T12:00:00Z";

type BenchResult<T> = Result<T, Box<dyn Error>>;

fn main() -> BenchResult<()> {
    let temp = tempdir()?;
    let source_root = temp.path().join("meeting-source");
    fs::create_dir_all(&source_root)?;
    let mail_root = temp.path().join("mail-sources");
    let dataset = generate_mail_dataset(&mail_root)?;

    let (baseline_rss, baseline_peak) = rss_mib()?;
    println!(
        "dataset=synthetic_meetings_memory_bench sessions={SESSIONS} session_runtimes={SESSION_RUNTIMES} mail_sources=3 mail_examined={} mail_tagged={} mail_untagged={} gateway_requests={}",
        dataset.total_messages,
        dataset.tagged_messages,
        dataset.untagged_messages,
        GATEWAY_JSON_REQUESTS + GATEWAY_SSE_REQUESTS
    );
    println!(
        "operation=baseline elapsed_ms=0.00 peak_rss_mib={baseline_peak:.2} rss_current_mib={baseline_rss:.2} supervisor_gateway_mail_target_mib={SUPERVISOR_GATEWAY_MAIL_TARGET_MIB:.0} session_target_mib={SESSION_TARGET_MIB:.0} heavy_target_mib={HEAVY_TARGET_MIB:.0}"
    );

    // ---------------------------------------------------------------------
    // Supervisor phase: registered sessions with fake clock/spawner/probe.
    // ---------------------------------------------------------------------
    let started = Instant::now();
    let supervisor = build_supervisor(temp.path())?;
    let now = fixed_now();
    for index in 0..SESSIONS {
        let id = session_id(index);
        let tag = MAIL_TAGS[index % MAIL_TAGS.len()];
        let request = CreateSessionRequest::new(&id)
            .with_meeting_tags([tag])
            .with_desired_state(DesiredState::Stopped)
            .with_config(session_config_json(&id, tag, &source_root));
        let created = supervisor.create_session(&request, now)?;
        if created.session.id != id || created.started {
            return Err(format!("unexpected create_session result for {id}").into());
        }
    }
    report_operation(
        "supervisor_create_sessions",
        started.elapsed(),
        &format!("sessions={SESSIONS} desired_state=stopped"),
    )?;

    let started = Instant::now();
    let sessions = supervisor.list_sessions(true)?;
    let summary = supervisor.status_summary()?;
    let mut status_emails = 0u64;
    for index in 0..SESSIONS {
        let status = supervisor.session_status(&session_id(index))?;
        status_emails += status.counts.emails;
    }
    if sessions.len() != SESSIONS || summary.counts.total != SESSIONS {
        return Err(format!(
            "supervisor session count mismatch: listed={} summary={}",
            sessions.len(),
            summary.counts.total
        )
        .into());
    }
    report_operation(
        "supervisor_list_status",
        started.elapsed(),
        &format!(
            "sessions={} active={} stopped={} healthy={} initial_emails={status_emails}",
            summary.counts.total, summary.counts.active, summary.counts.stopped, summary.healthy
        ),
    )?;

    // ---------------------------------------------------------------------
    // Central shared mail phase: mbox + EML tree + Thunderbird.
    // ---------------------------------------------------------------------
    let mail_service = CentralMailService::from_store_dir(temp.path().join("mail-store"))?
        .with_clock(|| FIXED_TIMESTAMP.to_owned());
    add_source(
        mail_service.store(),
        &MailSourceInput::new(
            "bench-mbox",
            MailSourceKind::Mbox,
            mail_root.join("shared.mbox").to_string_lossy(),
        ),
        FIXED_TIMESTAMP,
    )?;
    add_source(
        mail_service.store(),
        &MailSourceInput::new(
            "bench-eml",
            MailSourceKind::Eml,
            mail_root.join("eml").to_string_lossy(),
        ),
        FIXED_TIMESTAMP,
    )?;
    add_source(
        mail_service.store(),
        &MailSourceInput::new(
            "bench-thunderbird",
            MailSourceKind::Thunderbird,
            mail_root.join("thunderbird").to_string_lossy(),
        ),
        FIXED_TIMESTAMP,
    )?;
    let store = Arc::new(mail_service.store().clone());

    let started = Instant::now();
    let cycle = mail_service.run_cycle()?;
    if !cycle.success || !cycle.ingest.all_succeeded {
        return Err(format!(
            "central mail scan failed: error={:?} errors={:?}",
            cycle.error, cycle.ingest.errors
        )
        .into());
    }
    if cycle.ingest.examined != dataset.total_messages
        || cycle.ingest.new_messages != dataset.total_messages
        || cycle.ingest.tags_indexed != dataset.tagged_messages
        || cycle.ingest.occurrences_added != dataset.total_messages
    {
        return Err(format!(
            "central mail ingest count mismatch: examined={} new={} tags={} occurrences={}",
            cycle.ingest.examined,
            cycle.ingest.new_messages,
            cycle.ingest.tags_indexed,
            cycle.ingest.occurrences_added
        )
        .into());
    }
    report_operation(
        "central_mail_scan_cycle",
        started.elapsed(),
        &format!(
            "sources={} examined={} new_messages={} occurrences_added={} tags_indexed={} deduplicated={} recovered={}",
            cycle.ingest.sources_processed,
            cycle.ingest.examined,
            cycle.ingest.new_messages,
            cycle.ingest.occurrences_added,
            cycle.ingest.tags_indexed,
            cycle.ingest.deduplicated_messages,
            cycle.ingest.recovered_messages
        ),
    )?;

    let started = Instant::now();
    let rescan = mail_service.run_cycle()?;
    if !rescan.success || rescan.ingest.new_messages != 0 || rescan.ingest.tags_indexed != 0 {
        return Err(format!(
            "central mail rescan was not idempotent: success={} new={} tags={}",
            rescan.success, rescan.ingest.new_messages, rescan.ingest.tags_indexed
        )
        .into());
    }
    report_operation(
        "central_mail_rescan_idempotent",
        started.elapsed(),
        &format!(
            "sources={} examined={} new_messages={} occurrences_added={} tags_indexed={}",
            rescan.ingest.sources_processed,
            rescan.ingest.examined,
            rescan.ingest.new_messages,
            rescan.ingest.occurrences_added,
            rescan.ingest.tags_indexed
        ),
    )?;

    let started = Instant::now();
    let health = mail_service.health();
    let storage = health
        .storage
        .ok_or("central mail health did not report storage counts")?;
    if !health.healthy
        || storage.messages != dataset.total_messages as u64
        || storage.tags != dataset.tagged_messages as u64
        || storage.occurrences != dataset.total_messages as u64
        || storage.sources != 3
    {
        return Err(format!(
            "central mail health mismatch: healthy={} messages={} tags={} occurrences={} sources={}",
            health.healthy,
            storage.messages,
            storage.tags,
            storage.occurrences,
            storage.sources
        )
        .into());
    }
    report_operation(
        "mail_service_health",
        started.elapsed(),
        &format!(
            "healthy={} sources={} messages={} tags={} occurrences={} source_files={} raw_bytes={} body_bytes={}",
            health.healthy,
            storage.sources,
            storage.messages,
            storage.tags,
            storage.occurrences,
            storage.source_files,
            storage.raw_bytes,
            storage.body_bytes
        ),
    )?;

    // ---------------------------------------------------------------------
    // Gateway phase: streaming Unix-socket proxy with fake upstream.
    // ---------------------------------------------------------------------
    let gateway_proxy = GatewayProxy::new(GatewayConfig::default());
    let started = Instant::now();
    let (json_ok, sse_ok) = run_gateway_requests(
        &gateway_proxy,
        temp.path(),
        GATEWAY_JSON_REQUESTS,
        GATEWAY_SSE_REQUESTS,
    )?;
    if json_ok != GATEWAY_JSON_REQUESTS || sse_ok != GATEWAY_SSE_REQUESTS {
        return Err(format!("gateway request count mismatch: json={json_ok} sse={sse_ok}").into());
    }
    report_operation(
        "gateway_proxy_requests",
        started.elapsed(),
        &format!(
            "requests={} json_ok={json_ok} sse_chunked_ok={sse_ok} strip_prefix=/bench",
            json_ok + sse_ok
        ),
    )?;

    let (supervisor_phase_rss, supervisor_phase_peak) = rss_mib()?;
    println!(
        "phase=supervisor_gateway_mail peak_rss_mib={supervisor_phase_peak:.2} rss_current_mib={supervisor_phase_rss:.2} supervisor_gateway_mail_target_mib={SUPERVISOR_GATEWAY_MAIL_TARGET_MIB:.0}"
    );

    // ---------------------------------------------------------------------
    // Session runtimes phase: folders from supervisor + central consumer.
    // ---------------------------------------------------------------------
    let started = Instant::now();
    let mut runtimes = Vec::with_capacity(SESSION_RUNTIMES);
    let mut initial_status_ok = 0usize;
    for index in 0..SESSION_RUNTIMES {
        let id = session_id(index);
        let folder_path = supervisor.paths().sessions_dir.join(&id);
        let folder = MeetingFolder::open(&folder_path)?;
        let endpoint_id = folder.config().source.endpoint_id();
        let transport: Arc<dyn MeetingTransport> =
            Arc::new(LocalMeetingTransport::new(&source_root, endpoint_id)?);
        let runtime = SessionRuntime::from_folder_with_transport(folder, transport)?
            .with_now(now)
            .with_central_mail_client(Arc::new(StoreClient::new(Arc::clone(&store))));
        let status = runtime.status();
        if status.status == "ok" && status.health.ok {
            initial_status_ok += 1;
        }
        runtimes.push(runtime);
    }
    if initial_status_ok != SESSION_RUNTIMES {
        return Err(format!(
            "session runtime initial status mismatch: ok={initial_status_ok}/{SESSION_RUNTIMES}"
        )
        .into());
    }
    report_operation(
        "session_runtime_open_status",
        started.elapsed(),
        &format!(
            "sessions={SESSION_RUNTIMES} status_ok={initial_status_ok} central_mail_client=store_backed"
        ),
    )?;

    let started = Instant::now();
    let mut first_new = 0usize;
    let mut first_examined = 0usize;
    let mut first_mentions = 0usize;
    let mut first_backfills = 0usize;
    for (index, runtime) in runtimes.iter().enumerate() {
        let outcome = runtime.ingest_central_mail()?;
        let report = outcome.outcome;
        if !report.errors.is_empty() {
            return Err(format!(
                "session {} central mail errors: {:?}",
                session_id(index),
                report.errors
            )
            .into());
        }
        if report.backfill {
            first_backfills += 1;
        }
        first_new += report.new_messages;
        first_examined += report.examined;
        first_mentions += report.mentions;
    }
    if first_new == 0 || first_backfills != SESSION_RUNTIMES {
        return Err(format!(
            "session central mail backfill unexpected: new={first_new} backfills={first_backfills}"
        )
        .into());
    }
    report_operation(
        "session_central_mail_backfill",
        started.elapsed(),
        &format!(
            "sessions={SESSION_RUNTIMES} examined={first_examined} new_messages={first_new} mentions={first_mentions} backfills={first_backfills}"
        ),
    )?;

    let started = Instant::now();
    let mut second_new = 0usize;
    let mut second_examined = 0usize;
    for (index, runtime) in runtimes.iter().enumerate() {
        let outcome = runtime.ingest_central_mail()?;
        let report = outcome.outcome;
        if !report.errors.is_empty() || report.new_messages != 0 || report.examined != 0 {
            return Err(format!(
                "session {} central mail rescan not idempotent: examined={} new={} errors={:?}",
                session_id(index),
                report.examined,
                report.new_messages,
                report.errors
            )
            .into());
        }
        second_new += report.new_messages;
        second_examined += report.examined;
    }
    report_operation(
        "session_central_mail_idempotent",
        started.elapsed(),
        &format!(
            "sessions={SESSION_RUNTIMES} examined={second_examined} new_messages={second_new}"
        ),
    )?;

    let started = Instant::now();
    let mut total_session_emails = 0u64;
    let mut total_session_operations = 0u64;
    let mut healthy_sessions = 0usize;
    for runtime in &runtimes {
        let status = runtime.status();
        total_session_emails += status.counts.emails;
        total_session_operations += status.counts.operations;
        if status.status == "ok" && status.health.ok {
            healthy_sessions += 1;
        }
    }
    if healthy_sessions != SESSION_RUNTIMES
        || total_session_emails as usize != first_new
        || total_session_operations < (SESSION_RUNTIMES as u64 * 2)
    {
        return Err(format!(
            "session status mismatch: healthy={healthy_sessions}/{SESSION_RUNTIMES} emails={total_session_emails} expected_emails={first_new} operations={total_session_operations}"
        )
        .into());
    }
    report_operation(
        "session_runtime_status_after_ingest",
        started.elapsed(),
        &format!(
            "sessions={SESSION_RUNTIMES} healthy={healthy_sessions} emails={total_session_emails} operations={total_session_operations}"
        ),
    )?;

    let (final_rss, final_peak) = rss_mib()?;
    let supervisor_ok = supervisor_phase_peak <= SUPERVISOR_GATEWAY_MAIL_TARGET_MIB;
    let session_ok = final_peak <= SESSION_TARGET_MIB;
    let heavy_ok = final_peak <= HEAVY_TARGET_MIB;
    let benchmark_ok = supervisor_ok && session_ok && heavy_ok;
    println!(
        "rss_target_supervisor_gateway_mail_mib={SUPERVISOR_GATEWAY_MAIL_TARGET_MIB:.0} rss_target_session_mib={SESSION_TARGET_MIB:.0} rss_target_heavy_mib={HEAVY_TARGET_MIB:.0} baseline_rss_mib={baseline_rss:.2} baseline_peak_rss_mib={baseline_peak:.2} supervisor_gateway_mail_peak_rss_mib={supervisor_phase_peak:.2} final_rss_mib={final_rss:.2} final_peak_rss_mib={final_peak:.2} supervisor_gateway_mail_within_target={supervisor_ok} session_within_target={session_ok} heavy_within_target={heavy_ok} session_operations={total_session_operations} benchmark_ok={benchmark_ok}"
    );
    if !supervisor_ok {
        eprintln!(
            "warning: supervisor+gateway+mail phase peak RSS {supervisor_phase_peak:.2} MiB exceeds the {SUPERVISOR_GATEWAY_MAIL_TARGET_MIB:.0} MiB target"
        );
    }
    if !session_ok {
        eprintln!(
            "warning: final in-process peak RSS {final_peak:.2} MiB exceeds the {SESSION_TARGET_MIB:.0} MiB conservative session target"
        );
    }
    if !heavy_ok {
        eprintln!(
            "warning: final in-process peak RSS {final_peak:.2} MiB exceeds the {HEAVY_TARGET_MIB:.0} MiB heavy-operation target"
        );
    }
    Ok(())
}

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FIXED_TIMESTAMP)
        .expect("valid fixed benchmark timestamp")
        .with_timezone(&Utc)
}

fn session_id(index: usize) -> String {
    format!("bench-session-{:02}", index + 1)
}

fn session_config_json(id: &str, tag: &str, source_root: &Path) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": id,
            "title": format!("{id} Synthetic Fictional Meeting"),
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "hours": { "start": "09:00", "end": "18:00" },
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "local.invalid",
            "port": 21,
            "base_path": source_root.to_string_lossy(),
            "username": "anonymous",
            "tls": "none"
        },
        "meeting_tags": [tag],
        "poll": { "auto_sync": false }
    })
}

// -------------------------------------------------------------------------
// Supervisor fakes (no process spawns, no network, no wall-clock waits)
// -------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct FixedClock(DateTime<Utc>);

impl LifecycleClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

struct NoopSleeper;

impl Sleeper for NoopSleeper {
    fn sleep(&self, _duration: Duration) {}
}

struct NoSpawnSpawner;

impl SessionSpawner for NoSpawnSpawner {
    fn spawn(&self, _request: &SpawnRequest) -> Result<Box<dyn ManagedProcess>, SpawnError> {
        Err(SpawnError::new(
            "benchmark offline: process spawning is disabled",
        ))
    }
}

struct AlwaysHealthyProbe;

impl HealthProbe for AlwaysHealthyProbe {
    fn probe(&self, session: &SessionRecord) -> Result<HealthStatus, ProbeError> {
        Ok(HealthStatus::healthy(session.id.clone()))
    }
}

struct EmptyProcessTable;

impl ProcessTable for EmptyProcessTable {
    fn identity(&self, _pid: i64) -> Option<ProcessIdentity> {
        None
    }

    fn signal(&self, pid: i64, _signal: ProcessSignal) -> Result<(), ProcessError> {
        Err(ProcessError::NotFound { pid })
    }
}

fn build_supervisor(state_dir: &Path) -> BenchResult<SupervisorRuntime> {
    let paths = MeetingsConfig::default().resolve_paths(state_dir);
    let registry = SupervisorRegistry::open(&paths.registry_path)?;
    let trash = TrashStore::from_paths(&paths)?;
    let lifecycle_config = LifecycleConfig::from_meetings(None, &paths);
    let lifecycle = LifecycleManager::new(
        registry.clone(),
        lifecycle_config,
        Arc::new(NoSpawnSpawner),
        Arc::new(AlwaysHealthyProbe),
    )
    .with_process_table(Arc::new(EmptyProcessTable))
    .with_clock(Arc::new(FixedClock(fixed_now())))
    .with_sleeper(Arc::new(NoopSleeper));
    let parts = RuntimeParts::new(paths, registry, trash, lifecycle)
        .with_pbkdf2(Pbkdf2Params::new(1)?)
        .with_max_sessions(SESSIONS + 4);
    Ok(SupervisorRuntime::with_parts(parts)?)
}

// -------------------------------------------------------------------------
// Synthetic mail dataset and store-backed central client
// -------------------------------------------------------------------------

struct MailDataset {
    total_messages: usize,
    tagged_messages: usize,
    untagged_messages: usize,
}

fn generate_mail_dataset(root: &Path) -> BenchResult<MailDataset> {
    fs::create_dir_all(root)?;
    let mut tag_counts = BTreeMap::new();
    let mut untagged_messages = 0usize;

    let mbox_path = root.join("shared.mbox");
    write_mbox_range(
        &mbox_path,
        "mbox",
        0,
        MBOX_MESSAGES,
        &mut tag_counts,
        &mut untagged_messages,
    )?;

    let eml_root = root.join("eml");
    fs::create_dir_all(eml_root.join("nested"))?;
    for index in 0..EML_MESSAGES {
        let raw = synthetic_raw_mail(
            "eml",
            index,
            message_tag(index, &mut tag_counts, &mut untagged_messages),
        );
        let path = if index % 3 == 0 {
            eml_root.join("nested").join(format!("msg-{index:04}.eml"))
        } else {
            eml_root.join(format!("msg-{index:04}.eml"))
        };
        fs::write(path, raw)?;
    }
    fs::write(eml_root.join("index.msf"), "ignored index\n")?;
    fs::write(eml_root.join("notes.txt"), "ignored notes\n")?;

    let thunderbird_root = root.join("thunderbird");
    fs::create_dir_all(thunderbird_root.join("Inbox.sbd"))?;
    let inbox_count = THUNDERBIRD_MESSAGES / 2;
    write_mbox_range(
        &thunderbird_root.join("Inbox"),
        "tb-inbox",
        0,
        inbox_count,
        &mut tag_counts,
        &mut untagged_messages,
    )?;
    write_mbox_range(
        &thunderbird_root.join("Inbox.sbd").join("SA3"),
        "tb-sa3",
        inbox_count,
        THUNDERBIRD_MESSAGES,
        &mut tag_counts,
        &mut untagged_messages,
    )?;
    fs::write(thunderbird_root.join("Inbox.msf"), "ignored index\n")?;
    fs::write(thunderbird_root.join("notes.txt"), "ignored notes\n")?;

    let total_messages = MBOX_MESSAGES + EML_MESSAGES + THUNDERBIRD_MESSAGES;
    let tagged_messages: usize = tag_counts.values().sum();
    if tagged_messages + untagged_messages != total_messages {
        return Err(format!(
            "synthetic mail dataset count mismatch: tagged={tagged_messages} untagged={untagged_messages} total={total_messages}"
        )
        .into());
    }
    Ok(MailDataset {
        total_messages,
        tagged_messages,
        untagged_messages,
    })
}

fn message_tag(
    index: usize,
    tag_counts: &mut BTreeMap<String, usize>,
    untagged_messages: &mut usize,
) -> Option<&'static str> {
    if (index + 1).is_multiple_of(UNTAGGED_EVERY) {
        *untagged_messages += 1;
        return None;
    }
    let sequence = tag_counts.values().sum::<usize>();
    let tag = MAIL_TAGS[sequence % MAIL_TAGS.len()];
    *tag_counts.entry(tag.to_owned()).or_insert(0) += 1;
    Some(tag)
}

fn write_mbox_range(
    path: &Path,
    source_key: &str,
    start: usize,
    end: usize,
    tag_counts: &mut BTreeMap<String, usize>,
    untagged_messages: &mut usize,
) -> BenchResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut content = String::new();
    for index in start..end {
        if index > start {
            content.push('\n');
        }
        let tag = message_tag(index, tag_counts, untagged_messages);
        let raw = synthetic_raw_mail(source_key, index, tag);
        content.push_str(&mbox_entry(&raw));
    }
    fs::write(path, content)?;
    Ok(())
}

fn synthetic_raw_mail(source_key: &str, index: usize, tag: Option<&str>) -> String {
    let subject = match tag {
        Some(tag) => format!("[{tag}] Synthetic {source_key} message {index:04}"),
        None => format!("Untagged synthetic {source_key} message {index:04}"),
    };
    let message_id = format!("bench-{source_key}-{index:04}@mail.example.invalid");
    format!(
        "From: Bench Sender <bench@test.invalid>\n\
         To: SA3 Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{message_id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         Synthetic benchmark message {index:04} from {source_key}. Fictional fixture text only.\n"
    )
}

fn mbox_entry(raw: &str) -> String {
    format!("From bench@test.invalid Mon Oct 12 09:00:00 2026\n{raw}")
}

struct StoreClient {
    store: Arc<CentralMailStore>,
}

impl StoreClient {
    fn new(store: Arc<CentralMailStore>) -> Self {
        Self { store }
    }

    fn client_error(error: impl std::fmt::Display) -> CentralMailClientError {
        CentralMailClientError::Transport(error.to_string())
    }
}

impl CentralMailClient for StoreClient {
    fn list_sources(&self) -> Result<Vec<MailSource>, CentralMailClientError> {
        list_sources(&self.store).map_err(Self::client_error)
    }

    fn list_occurrences(
        &self,
        query: &CentralOccurrenceQuery,
    ) -> Result<CentralOccurrencePage, CentralMailClientError> {
        let fetch = |after: i64, limit: usize| {
            if query.first_only {
                self.store
                    .list_messages_by_first_tag_after_occurrence(&query.tag, after, limit)
            } else {
                self.store
                    .list_messages_by_tag_after_occurrence(&query.tag, after, limit)
            }
        };
        let occurrences = if let Some(source) = &query.source {
            fetch(query.after, 1000)
                .map_err(Self::client_error)?
                .into_iter()
                .filter(|tagged| &tagged.occurrence.source_name == source)
                .take(query.limit)
                .collect()
        } else {
            fetch(query.after, query.limit).map_err(Self::client_error)?
        };
        let count = occurrences.len();
        let next_after = occurrences
            .last()
            .map(|tagged| tagged.occurrence.seq)
            .unwrap_or(query.after);
        let has_more = count == query.limit;
        Ok(CentralOccurrencePage {
            occurrences,
            count,
            limit: query.limit,
            after: query.after,
            next_after,
            has_more,
        })
    }

    fn fetch_raw(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(Self::client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        self.store
            .blobs()
            .read(&message.raw_sha256)
            .map_err(Self::client_error)
    }

    fn fetch_body(&self, message_seq: i64) -> Result<Vec<u8>, CentralMailClientError> {
        let message = self
            .store
            .get_message_by_seq(message_seq)
            .map_err(Self::client_error)?
            .ok_or_else(|| CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message not found".to_owned(),
            })?;
        let Some(body_sha256) = message.body_sha256 else {
            return Err(CentralMailClientError::Http {
                status: 404,
                code: "not_found".to_owned(),
                message: "mail message has no decoded body".to_owned(),
            });
        };
        self.store
            .blobs()
            .read(&body_sha256)
            .map_err(Self::client_error)
    }
}

// -------------------------------------------------------------------------
// Fake upstream gateway workload
// -------------------------------------------------------------------------

fn run_gateway_requests(
    proxy: &GatewayProxy,
    temp_root: &Path,
    json_requests: usize,
    sse_requests: usize,
) -> BenchResult<(usize, usize)> {
    let socket = temp_root.join("fake-upstream.sock");
    let std_listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std_listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let listener = UnixListener::from_std(std_listener)?;
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk).await {
                            Ok(0) => return,
                            Ok(read) => {
                                buffer.extend_from_slice(&chunk[..read]);
                                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                                if buffer.len() > 64 * 1024 {
                                    return;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer);
                    let target = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let result = if target.contains("/api/events") {
                        write_fake_sse(&mut stream).await
                    } else {
                        write_fake_json(&mut stream).await
                    };
                    let _ = result;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let mut json_ok = 0usize;
        for index in 0..json_requests {
            let request = Request::builder()
                .method("GET")
                .uri(format!("/bench/api/v1/status?i={index}"))
                .header("host", "mirko.example.invalid")
                .body(Body::empty())?;
            let response = tokio::time::timeout(
                Duration::from_secs(5),
                proxy.forward(request, &socket, Some("/bench")),
            )
            .await
            .map_err(|_| "gateway JSON request timed out")?;
            if response.status() != StatusCode::OK {
                return Err(format!("gateway JSON request returned {}", response.status()).into());
            }
            if response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                != Some("application/json")
            {
                return Err("gateway JSON request lost content type".into());
            }
            let body = to_bytes(response.into_body(), 1024 * 1024).await?;
            let value: Value = serde_json::from_slice(&body)?;
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(format!("gateway JSON body unexpected: {value}").into());
            }
            json_ok += 1;
        }

        let mut sse_ok = 0usize;
        for index in 0..sse_requests {
            let request = Request::builder()
                .method("GET")
                .uri(format!("/bench/api/events?after={index}"))
                .header("host", "mirko.example.invalid")
                .header("accept", "text/event-stream")
                .body(Body::empty())?;
            let response = tokio::time::timeout(
                Duration::from_secs(5),
                proxy.forward(request, &socket, Some("/bench")),
            )
            .await
            .map_err(|_| "gateway SSE request timed out")?;
            if response.status() != StatusCode::OK {
                return Err(format!("gateway SSE request returned {}", response.status()).into());
            }
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if !content_type.starts_with("text/event-stream") {
                return Err(format!("gateway SSE content type unexpected: {content_type}").into());
            }
            if response
                .headers()
                .get("x-accel-buffering")
                .and_then(|value| value.to_str().ok())
                != Some("no")
            {
                return Err("gateway SSE response missing X-Accel-Buffering: no".into());
            }
            let body = to_bytes(response.into_body(), 1024 * 1024).await?;
            let text = String::from_utf8(body.to_vec())?;
            if !text.contains("data:") || !text.contains("\"seq\":3") {
                return Err(format!("gateway SSE body unexpected: {text:?}").into());
            }
            sse_ok += 1;
        }

        server.abort();
        Ok((json_ok, sse_ok))
    })
}

async fn write_fake_json(stream: &mut tokio::net::UnixStream) -> std::io::Result<()> {
    let body = br#"{"ok":true,"role":"session","source":"fake-upstream"}"#;
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn write_fake_sse(stream: &mut tokio::net::UnixStream) -> std::io::Result<()> {
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .await?;
    for seq in 1..=3 {
        let frame = format!("data: {{\"seq\":{seq}}}\n\n");
        let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
        stream.write_all(chunk.as_bytes()).await?;
        stream.flush().await?;
    }
    stream.write_all(b"0\r\n\r\n").await?;
    stream.flush().await
}

// -------------------------------------------------------------------------
// RSS and reporting helpers
// -------------------------------------------------------------------------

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
    parse_rss_status(&status)
}

fn parse_rss_status(status: &str) -> BenchResult<(f64, f64)> {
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
