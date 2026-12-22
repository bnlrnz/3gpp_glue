//! Offline tests for the central shared mail service (S7-18).
//!
//! All fixtures are synthetic temporary mailboxes and stores; no network,
//! secrets or real data are used.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glue_core::config::{Config, MeetingsConfig, Role, DEFAULT_MAIL_SCAN_INTERVAL_SECS};
use glue_meetings::mail::ingest::CentralIngestError;
use glue_meetings::mail::service::{
    CentralMailService, MailScanCycleOutcome, MailServiceError, MailServiceHealthStatus,
    PruneReport, PruneRequest, MAX_SERVICE_ERROR_BYTES,
};
use glue_meetings::mail::source::{MailScanOptions, MailSourceKind};
use glue_meetings::mail::sources::{
    add_source, edit_source, get_source, remove_source, set_enabled, MailSource, MailSourceInput,
    MailSourceUpdate,
};
use glue_meetings::mail::store::{CentralMessage, MessageQuery};
use rusqlite::params;
use tempfile::{tempdir, TempDir};

const T0: &str = "2026-10-12T07:00:00Z";
const T1: &str = "2026-10-12T08:00:00Z";
const T2: &str = "2026-10-12T10:00:00Z";
const T3: &str = "2026-10-12T11:00:00Z";
const T_CUT: &str = "2026-10-12T09:00:00Z";

#[derive(Clone)]
struct TestClock {
    now: Arc<Mutex<String>>,
}

impl TestClock {
    fn new(now: &str) -> Self {
        Self {
            now: Arc::new(Mutex::new(now.to_owned())),
        }
    }

    fn set(&self, value: &str) {
        *self.now.lock().expect("clock lock") = value.to_owned();
    }

    fn now(&self) -> String {
        self.now.lock().expect("clock lock").clone()
    }
}

fn config_with(temp: &TempDir, meetings: Option<MeetingsConfig>) -> Config {
    Config {
        role: Role::MeetingsSupervisor,
        state_dir: temp.path().to_path_buf(),
        public_listener: None,
        internal_listener: temp.path().join("internal.sock"),
        auth: None,
        hub: None,
        specs: None,
        scas: None,
        stats: None,
        sa3: None,
        meetings,
    }
}

fn service_with_clock(store_dir: &Path, clock: &TestClock) -> CentralMailService {
    let clock = clock.clone();
    CentralMailService::from_store_dir(store_dir)
        .expect("open service")
        .with_clock(move || clock.now())
}

fn raw_mail(id: &str, subject: &str, body: &str) -> String {
    format!(
        "From: Alice Example <alice@test.invalid>\n\
         To: Delegates <delegates@example.invalid>\n\
         Subject: {subject}\n\
         Date: Mon, 12 Oct 2026 09:00:00 +0000\n\
         Message-ID: <{id}>\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         {body}\n"
    )
}

fn mbox_entry(raw: &str) -> String {
    format!("From alice@test.invalid Mon Oct 12 09:00:00 2026\n{raw}")
}

fn write_mbox(path: &Path, raws: &[String]) {
    let mut content = String::new();
    for (index, raw) in raws.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&mbox_entry(raw));
    }
    fs::write(path, content).expect("write mbox");
}

fn append_mbox(path: &Path, raw: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open mbox for append");
    file.write_all(b"\n").expect("write separator");
    file.write_all(mbox_entry(raw).as_bytes())
        .expect("append mbox entry");
}

fn write_eml(root: &Path, name: &str, raw: &str) {
    fs::create_dir_all(root).expect("create eml root");
    fs::write(root.join(name), raw).expect("write eml");
}

fn add_named(
    service: &CentralMailService,
    name: &str,
    kind: MailSourceKind,
    path: &Path,
) -> MailSource {
    add_source(
        service.store(),
        &MailSourceInput::new(name, kind, path.to_string_lossy().into_owned()),
        T0,
    )
    .expect("add source");
    get_source(service.store(), name)
        .expect("get source")
        .expect("source row")
}

fn all_messages(service: &CentralMailService) -> Vec<CentralMessage> {
    service
        .store()
        .list_messages(&MessageQuery::new().limit(1000))
        .expect("list messages")
}

fn message_ids(service: &CentralMailService) -> Vec<String> {
    all_messages(service)
        .into_iter()
        .filter_map(|message| message.message_id)
        .collect()
}

fn wait_until<F>(timeout: Duration, label: &str, mut condition: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn roundtrip_json<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let encoded = serde_json::to_string(value).expect("serialize");
    serde_json::from_str(&encoded).expect("deserialize")
}

// ---------------------------------------------------------------------------
// Construction, reload and cycles
// ---------------------------------------------------------------------------

#[test]
fn construction_from_config_store_dir_builders_and_defaults() {
    let temp = tempdir().expect("tempdir");
    let custom_store = temp.path().join("custom-mail");
    let config = config_with(
        &temp,
        Some(MeetingsConfig {
            mail_store_dir: Some(custom_store.clone()),
            mail_scan_interval_secs: Some(17),
            ..MeetingsConfig::default()
        }),
    );
    let clock = TestClock::new(T1);
    let clock_for_service = clock.clone();
    let service = CentralMailService::from_config(&config)
        .expect("service from config")
        .with_clock(move || clock_for_service.now());

    assert_eq!(service.store_dir(), custom_store.as_path());
    assert_eq!(service.paths().expect("paths").mail_store_dir, custom_store);
    assert_eq!(service.scan_interval_secs(), 17);
    assert!(service.store().db_path().exists());
    let reload = service.reload_sources().expect("reload");
    assert_eq!(reload.reloaded_at, T1);

    // Omitted [meetings] uses state_dir/mail and the default interval.
    let default_config = config_with(&temp, None);
    let default_service = CentralMailService::from_config(&default_config).expect("defaults");
    assert_eq!(default_service.store_dir(), temp.path().join("mail"));
    assert_eq!(
        default_service.scan_interval_secs(),
        DEFAULT_MAIL_SCAN_INTERVAL_SECS
    );
    assert!(default_service.paths().is_some());

    // Zero interval is rejected both from config and from the builder.
    let zero_config = config_with(
        &temp,
        Some(MeetingsConfig {
            mail_store_dir: Some(temp.path().join("zero-mail")),
            mail_scan_interval_secs: Some(0),
            ..MeetingsConfig::default()
        }),
    );
    match CentralMailService::from_config(&zero_config) {
        Err(MailServiceError::InvalidScanInterval(0)) => {}
        other => panic!("expected InvalidScanInterval, got {other:?}"),
    }
    let zero_builder = CentralMailService::from_store_dir(temp.path().join("zero-store"))
        .expect("open")
        .with_scan_interval_secs(0);
    match zero_builder {
        Err(MailServiceError::InvalidScanInterval(0)) => {}
        other => panic!("expected InvalidScanInterval, got {other:?}"),
    }

    let store_dir = temp.path().join("store-dir");
    let built = CentralMailService::from_store_dir(&store_dir)
        .expect("from store dir")
        .with_scan_options(MailScanOptions {
            max_files: 7,
            ..MailScanOptions::default()
        });
    assert_eq!(built.store_dir(), store_dir.as_path());
    assert!(built.paths().is_none());
    assert_eq!(built.scan_interval_secs(), DEFAULT_MAIL_SCAN_INTERVAL_SECS);
    assert_eq!(built.scan_options().max_files, 7);
    let updated = built
        .with_scan_interval_secs(23)
        .expect("positive interval");
    assert_eq!(updated.scan_interval_secs(), 23);
}

#[test]
fn reload_tracks_initial_unchanged_edits_enable_disable_and_removal() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);

    assert!(service.sources_snapshot().is_none());
    assert!(service.config_revision().is_none());

    let first = service.reload_sources().expect("initial reload");
    assert!(first.changed);
    assert_eq!(first.previous_revision, None);
    assert!(!first.current_revision.is_empty());
    assert!(first.sources.is_empty());
    assert_eq!(first.source_count, 0);
    assert_eq!(first.enabled_count, 0);
    assert_eq!(first.reloaded_at, T1);
    let rev0 = first.current_revision.clone();
    assert_eq!(service.config_revision(), Some(rev0.clone()));
    assert_eq!(service.current_sources(), Some(Vec::new()));

    let repeat = service.reload_sources().expect("repeat reload");
    assert!(!repeat.changed);
    assert_eq!(repeat.previous_revision.as_deref(), Some(rev0.as_str()));
    assert_eq!(repeat.current_revision, rev0);

    let first_path = temp.path().join("one.mbox");
    let second_path = temp.path().join("two.mbox");
    add_named(&service, "alpha", MailSourceKind::Mbox, &first_path);
    let added = service.reload_sources().expect("reload after add");
    assert!(added.changed);
    assert_eq!(added.previous_revision.as_deref(), Some(rev0.as_str()));
    assert_ne!(added.current_revision, rev0);
    assert_eq!(added.source_count, 1);
    assert_eq!(added.enabled_count, 1);
    assert_eq!(added.sources[0].name, "alpha");
    assert_eq!(added.sources[0].path, first_path.to_string_lossy());
    let rev1 = added.current_revision.clone();

    let unchanged = service.reload_sources().expect("unchanged reload");
    assert!(!unchanged.changed);
    assert_eq!(unchanged.previous_revision.as_deref(), Some(rev1.as_str()));

    set_enabled(service.store(), "alpha", false, T2).expect("disable");
    let disabled = service.reload_sources().expect("reload after disable");
    assert!(disabled.changed);
    assert_eq!(disabled.enabled_count, 0);
    assert!(!disabled.sources[0].enabled);
    let rev2 = disabled.current_revision.clone();

    set_enabled(service.store(), "alpha", true, T2).expect("enable");
    let enabled = service.reload_sources().expect("reload after enable");
    assert!(enabled.changed);
    assert_eq!(enabled.enabled_count, 1);
    assert_eq!(enabled.previous_revision.as_deref(), Some(rev2.as_str()));

    edit_source(
        service.store(),
        "alpha",
        &MailSourceUpdate::default().path(second_path.to_string_lossy()),
        T2,
    )
    .expect("edit path");
    let edited = service.reload_sources().expect("reload after edit");
    assert!(edited.changed);
    assert_eq!(edited.sources[0].path, second_path.to_string_lossy());
    let edited_roundtrip = roundtrip_json(&edited);
    assert_eq!(edited_roundtrip, edited);

    remove_source(service.store(), "alpha").expect("remove");
    let removed = service.reload_sources().expect("reload after remove");
    assert!(removed.changed);
    assert!(removed.sources.is_empty());
    assert_eq!(removed.source_count, 0);
    let snapshot = service.sources_snapshot().expect("cached snapshot");
    assert_eq!(snapshot.config_revision, removed.current_revision);
    assert_eq!(snapshot.sources, Vec::new());
    assert_eq!(roundtrip_json(&snapshot), snapshot);
}

#[test]
fn cycle_ingests_enabled_sources_skips_disabled_and_picks_up_changes() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);

    let mbox_path = temp.path().join("shared.mbox");
    write_mbox(
        &mbox_path,
        &[
            raw_mail("one@test.invalid", "[SA3#130] One", "One body."),
            raw_mail("two@test.invalid", "[SA3#130] Two", "Two body."),
        ],
    );
    let eml_root = temp.path().join("eml");
    write_eml(
        &eml_root,
        "three.eml",
        &raw_mail("three@test.invalid", "[SA3#130] Three", "Three body."),
    );
    add_named(&service, "shared-mbox", MailSourceKind::Mbox, &mbox_path);
    let eml_source =
        MailSourceInput::new("eml-src", MailSourceKind::Eml, eml_root.to_string_lossy())
            .with_enabled(false);
    add_source(service.store(), &eml_source, T0).expect("add disabled source");

    let cycle = service.run_cycle().expect("first cycle");
    assert!(cycle.success);
    assert!(cycle.reload.changed);
    assert_eq!(cycle.reload.source_count, 2);
    assert_eq!(cycle.reload.enabled_count, 1);
    assert_eq!(cycle.ingest.sources_processed, 1);
    assert_eq!(cycle.ingest.sources_succeeded, 1);
    assert_eq!(cycle.ingest.sources_failed, 0);
    assert_eq!(cycle.ingest.new_messages, 2);
    assert_eq!(cycle.ingest.results.len(), 1);
    assert_eq!(cycle.ingest.results[0].source_name, "shared-mbox");
    assert_eq!(roundtrip_json(&cycle), cycle);
    assert_eq!(all_messages(&service).len(), 2);

    let eml_row = get_source(service.store(), "eml-src")
        .expect("get eml")
        .expect("eml row");
    assert_eq!(eml_row.last_scan_at, None);
    assert!(service
        .store()
        .list_source_files("eml-src")
        .expect("eml cursors")
        .is_empty());

    let health = service.health();
    assert!(health.healthy);
    assert_eq!(health.status, MailServiceHealthStatus::Healthy);
    assert_eq!(health.sources_total, 2);
    assert_eq!(health.sources_enabled, 1);
    assert!(health.failing_sources.is_empty());
    assert_eq!(health.sources.len(), 2);
    assert_eq!(
        health.config_revision.as_deref(),
        Some(cycle.reload.current_revision.as_str())
    );
    assert!(!health.worker_running);
    assert_eq!(health.last_cycle_success, Some(true));
    assert!(health.last_cycle_error.is_none());
    assert_eq!(health.last_reload_changed, Some(true));
    assert_eq!(health.last_reload_at.as_deref(), Some(T1));
    let storage = health.storage.as_ref().expect("storage");
    assert_eq!(storage.messages, 2);
    assert_eq!(storage.tags, 2);
    assert_eq!(storage.occurrences, 2);
    assert_eq!(storage.raw_blobs, 2);
    assert_eq!(storage.body_blobs, 2);
    assert!(storage.raw_bytes > 0);
    assert!(storage.body_bytes > 0);
    assert_eq!(
        storage.total_blob_bytes,
        storage.raw_bytes + storage.body_bytes
    );
    assert_eq!(storage.sources, 2);
    assert_eq!(storage.source_files, 1);
    let blob_health = health.blob_health.as_ref().expect("blob health");
    assert!(!blob_health.contents_verified);
    assert_eq!(blob_health.missing, 0);
    assert_eq!(blob_health.corrupt, None);
    assert_eq!(blob_health.unreferenced, 0);
    assert_eq!(roundtrip_json(&health), health);

    // Enable the EML source: both sources are processed in name order.
    set_enabled(service.store(), "eml-src", true, T2).expect("enable eml");
    let cycle2 = service.run_cycle().expect("second cycle");
    assert!(cycle2.reload.changed);
    assert_eq!(cycle2.ingest.sources_processed, 2);
    assert_eq!(cycle2.ingest.new_messages, 1);
    assert_eq!(cycle2.ingest.results[0].source_name, "eml-src");
    assert_eq!(cycle2.ingest.results[1].source_name, "shared-mbox");
    assert_eq!(all_messages(&service).len(), 3);

    // Append to mbox: unchanged config, incremental ingest.
    append_mbox(
        &mbox_path,
        &raw_mail("four@test.invalid", "[SA3#130] Four", "Four body."),
    );
    let cycle3 = service.run_cycle().expect("third cycle");
    assert!(!cycle3.reload.changed);
    assert_eq!(cycle3.ingest.new_messages, 1);
    assert_eq!(all_messages(&service).len(), 4);
    assert_eq!(service.health().last_reload_changed, Some(false));

    // New source, path edit, remove and disable are all picked up.
    let extra_path = temp.path().join("extra.mbox");
    write_mbox(
        &extra_path,
        &[raw_mail(
            "five@test.invalid",
            "[SA3#130] Five",
            "Five body.",
        )],
    );
    add_named(&service, "extra-mbox", MailSourceKind::Mbox, &extra_path);
    let cycle4 = service.run_cycle().expect("fourth cycle");
    assert!(cycle4.reload.changed);
    assert_eq!(cycle4.ingest.sources_processed, 3);
    assert_eq!(cycle4.ingest.new_messages, 1);
    assert_eq!(all_messages(&service).len(), 5);

    let replacement_path = temp.path().join("replacement.mbox");
    write_mbox(
        &replacement_path,
        &[raw_mail("six@test.invalid", "[SA3#130] Six", "Six body.")],
    );
    edit_source(
        service.store(),
        "extra-mbox",
        &MailSourceUpdate::default().path(replacement_path.to_string_lossy()),
        T2,
    )
    .expect("edit source path");
    let cycle5 = service.run_cycle().expect("fifth cycle");
    assert!(cycle5.reload.changed);
    assert_eq!(cycle5.ingest.new_messages, 1);
    assert_eq!(all_messages(&service).len(), 6);

    remove_source(service.store(), "eml-src").expect("remove eml");
    let cycle6 = service.run_cycle().expect("sixth cycle");
    assert!(cycle6.reload.changed);
    assert_eq!(cycle6.reload.source_count, 2);
    assert_eq!(cycle6.ingest.sources_processed, 2);
    assert_eq!(all_messages(&service).len(), 6);

    set_enabled(service.store(), "shared-mbox", false, T3).expect("disable mbox");
    append_mbox(
        &mbox_path,
        &raw_mail("seven@test.invalid", "[SA3#130] Seven", "Seven body."),
    );
    let cycle7 = service.run_cycle().expect("seventh cycle");
    assert!(cycle7.reload.changed);
    assert_eq!(cycle7.ingest.sources_processed, 1);
    assert_eq!(cycle7.ingest.results[0].source_name, "extra-mbox");
    assert_eq!(all_messages(&service).len(), 6);

    let final_health = service.health();
    assert!(final_health.healthy);
    assert_eq!(final_health.sources_total, 2);
    assert_eq!(final_health.sources_enabled, 1);
    let final_storage = final_health.storage.expect("storage");
    assert_eq!(final_storage.messages, 6);
    assert_eq!(final_storage.tags, 6);
    assert_eq!(final_storage.occurrences, 6);
    assert_eq!(final_storage.raw_blobs, 6);
    assert_eq!(final_storage.body_blobs, 6);
    assert_eq!(final_storage.sources, 2);
    assert_eq!(final_health.last_cycle_success, Some(true));
}

#[test]
fn named_scan_ingests_disabled_source_and_unknown_is_typed_error() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("paused.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail("paused-1@test.invalid", "Lunch", "No tag body.")],
    );
    let paused = MailSourceInput::new("paused", MailSourceKind::Mbox, mbox_path.to_string_lossy())
        .with_enabled(false);
    add_source(service.store(), &paused, T0).expect("add paused");

    let result = service.scan_source("paused").expect("named scan");
    assert!(result.success);
    assert_eq!(result.source_name, "paused");
    assert_eq!(result.new_messages, 1);
    assert_eq!(roundtrip_json(&result), result);
    let row = get_source(service.store(), "paused")
        .expect("get")
        .expect("row");
    assert_eq!(row.last_scan_at.as_deref(), Some(T1));
    assert_eq!(row.last_success_at.as_deref(), Some(T1));
    assert!(row.last_error.is_none());

    // Automatic cycle skips the disabled source.
    let cycle = service.run_cycle().expect("cycle");
    assert!(cycle.success);
    assert_eq!(cycle.ingest.sources_processed, 0);
    assert_eq!(all_messages(&service).len(), 1);
    let health = service.health();
    assert_eq!(health.sources_enabled, 0);
    assert_eq!(health.storage.expect("storage").messages, 1);

    match service.scan_source("missing") {
        Err(MailServiceError::Ingest(CentralIngestError::UnknownSource { name })) => {
            assert_eq!(name, "missing");
        }
        other => panic!("expected UnknownSource, got {other:?}"),
    }

    append_mbox(
        &mbox_path,
        &raw_mail("paused-2@test.invalid", "Lunch 2", "No tag body 2."),
    );
    let result2 = service
        .scan_source_at("paused", T2)
        .expect("named scan at timestamp");
    assert_eq!(result2.new_messages, 1);
    let row = get_source(service.store(), "paused")
        .expect("get")
        .expect("row");
    assert_eq!(row.last_scan_at.as_deref(), Some(T2));
    assert_eq!(all_messages(&service).len(), 2);
}

// ---------------------------------------------------------------------------
// Health and storage verification
// ---------------------------------------------------------------------------

#[test]
fn health_reports_failing_sources_and_degrades_gracefully_on_store_errors() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    add_named(
        &service,
        "bad-src",
        MailSourceKind::Mbox,
        &temp.path().join("missing.mbox"),
    );

    let cycle = service.run_cycle().expect("cycle with failing source");
    assert!(!cycle.success);
    assert!(cycle.error.is_some());
    assert_eq!(cycle.ingest.sources_processed, 1);
    assert_eq!(cycle.ingest.sources_failed, 1);
    assert!(!cycle.ingest.results[0].success);
    assert_eq!(cycle.ingest.results[0].error_count, 1);

    let health = service.health_report();
    assert!(!health.healthy);
    assert_eq!(health.status, MailServiceHealthStatus::Degraded);
    assert_eq!(health.failing_sources, vec!["bad-src".to_owned()]);
    assert!(!health.degraded_reasons.is_empty());
    assert!(health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("failing mail sources")));
    assert!(health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("last scan cycle failed")));
    assert_eq!(health.last_cycle_success, Some(false));
    assert!(health.last_cycle_error.is_some());
    assert_eq!(health.sources.len(), 1);
    let source = &health.sources[0];
    assert!(!source.healthy);
    assert_eq!(source.last_scan_at.as_deref(), Some(T1));
    assert!(source.last_success_at.is_none());
    let error = source.last_error.as_deref().expect("source error");
    assert!(!error.is_empty());
    assert!(error.len() <= MAX_SERVICE_ERROR_BYTES);
    assert!(health.storage.is_some());
    assert_eq!(roundtrip_json(&health), health);

    // Recovery after removing the failing source and adding a good one.
    remove_source(service.store(), "bad-src").expect("remove bad source");
    let good_path = temp.path().join("good.mbox");
    write_mbox(
        &good_path,
        &[raw_mail(
            "good@test.invalid",
            "[SA3#130] Good",
            "Good body.",
        )],
    );
    add_named(&service, "good-src", MailSourceKind::Mbox, &good_path);
    let good_cycle = service.run_cycle().expect("good cycle");
    assert!(good_cycle.success);
    let healthy = service.health();
    assert!(healthy.healthy, "reasons: {:?}", healthy.degraded_reasons);
    assert!(healthy.failing_sources.is_empty());
    assert_eq!(healthy.last_cycle_success, Some(true));
    assert!(healthy.last_cycle_error.is_none());

    // Store/blob read errors degrade gracefully instead of panicking.
    let broken = CentralMailService::from_store_dir(temp.path().join("broken-mail"))
        .expect("open broken store");
    let blobs_dir = broken.store_dir().join("blobs");
    fs::remove_dir_all(&blobs_dir).expect("remove blobs dir");
    fs::write(&blobs_dir, b"not a directory").expect("replace blobs with file");
    let broken_health = broken.health();
    assert!(!broken_health.healthy);
    assert_eq!(broken_health.status, MailServiceHealthStatus::Degraded);
    assert!(!broken_health.health_errors.is_empty());
    assert!(broken_health.storage.is_none());
    assert!(broken_health.blob_health.is_none());
    assert!(broken_health
        .health_errors
        .iter()
        .all(|error| error.len() <= MAX_SERVICE_ERROR_BYTES));
}

#[test]
fn verify_storage_reports_missing_corrupt_unreferenced_and_health_costs() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("verify.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail(
            "verify@test.invalid",
            "[SA3#130] Verify",
            "Verify body.",
        )],
    );
    add_named(&service, "verify-src", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("cycle");

    let message = all_messages(&service).remove(0);
    let raw_sha = message.raw_sha256.clone();
    let body_sha = message.body_sha256.clone().expect("body blob");

    let report = service.verify_storage().expect("verify storage");
    assert!(report.healthy);
    assert_eq!(report.storage.messages, 1);
    assert_eq!(report.verification.referenced_raw, 1);
    assert_eq!(report.verification.referenced_body, 1);
    assert!(report.verification.missing.is_empty());
    assert!(report.verification.corrupt.is_empty());
    assert!(report.verification.unreferenced.is_empty());
    assert_eq!(report.verification.stored_files, 2);
    assert_eq!(roundtrip_json(&report), report);
    let health = service.health();
    assert!(health.healthy);
    let snapshot = health
        .last_verification
        .as_ref()
        .expect("cached verification");
    assert!(snapshot.healthy);
    assert_eq!(snapshot.missing, 0);
    assert_eq!(snapshot.corrupt, 0);

    // Corrupt the raw blob: full verification detects it.
    let raw_path = service
        .store()
        .blobs()
        .path_for(&raw_sha)
        .expect("raw path");
    fs::write(&raw_path, b"tampered").expect("corrupt raw blob");
    let report = service.verify_storage().expect("verify corrupt");
    assert!(!report.healthy);
    assert_eq!(report.verification.corrupt, vec![raw_sha.clone()]);
    assert!(report.verification.missing.is_empty());
    let health = service.health();
    assert!(!health.healthy);
    assert_eq!(health.blob_health.as_ref().expect("blob health").missing, 0);
    assert_eq!(
        health.blob_health.as_ref().expect("blob health").corrupt,
        None
    );
    assert!(health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("last storage verification unhealthy")));

    // Remove the body blob: metadata health detects the missing file.
    let body_path = service
        .store()
        .blobs()
        .path_for(&body_sha)
        .expect("body path");
    fs::remove_file(&body_path).expect("remove body blob");
    let report = service.verify_storage().expect("verify missing");
    assert!(!report.healthy);
    assert_eq!(report.verification.missing, vec![body_sha.clone()]);
    assert_eq!(report.verification.corrupt, vec![raw_sha.clone()]);
    let health = service.health();
    assert!(!health.healthy);
    let blob_health = health.blob_health.as_ref().expect("blob health");
    assert!(!blob_health.contents_verified);
    assert_eq!(blob_health.missing, 1);
    assert_eq!(blob_health.corrupt, None);
    assert!(health
        .degraded_reasons
        .iter()
        .any(|reason| reason.contains("missing referenced mail blobs")));

    // An unreferenced blob is reported by both full and metadata checks.
    let orphan = service
        .store()
        .blobs()
        .store_raw_bytes(b"orphan payload")
        .expect("store orphan");
    let report = service.verify_storage().expect("verify orphan");
    assert_eq!(report.verification.unreferenced, vec![orphan.hash.clone()]);
    let health = service.health();
    let blob_health = health.blob_health.as_ref().expect("blob health");
    assert_eq!(blob_health.unreferenced, 1);
    assert_eq!(blob_health.unreferenced_bytes, orphan.size);
    assert!(health
        .warnings
        .iter()
        .any(|warning| warning.contains("unreferenced mail blobs")));
    assert!(!health.healthy);
}

// ---------------------------------------------------------------------------
// Scan worker
// ---------------------------------------------------------------------------

#[test]
fn worker_scans_appends_picks_up_new_mail_and_serializes_concurrent_cycles() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let mbox_path = temp.path().join("worker.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail("w1@test.invalid", "[SA3#130] W1", "Worker one.")],
    );
    let service = service_with_clock(&temp.path().join("mail"), &clock)
        .with_scan_interval_secs(1)
        .expect("one second interval");
    add_named(&service, "worker-src", MailSourceKind::Mbox, &mbox_path);

    service.start_worker().expect("start worker");
    assert!(service.worker_running());
    // Immediate first cycle.
    wait_until(Duration::from_secs(4), "initial worker cycle", || {
        all_messages(&service).len() == 1 && service.health().last_cycle_success == Some(true)
    });
    let health = service.health();
    assert!(health.worker_running);
    assert_eq!(health.last_cycle_success, Some(true));

    // Starting while running is idempotent.
    service.start_worker().expect("start worker again");
    assert!(service.worker_running());

    // Appended mail is picked up on the next short interval.
    append_mbox(
        &mbox_path,
        &raw_mail("w2@test.invalid", "[SA3#130] W2", "Worker two."),
    );
    wait_until(Duration::from_secs(5), "appended mail pickup", || {
        all_messages(&service).len() == 2
    });

    // Concurrent on-demand cycles are serialized with the worker and each
    // other; no duplicate messages or errors.
    append_mbox(
        &mbox_path,
        &raw_mail("w3@test.invalid", "[SA3#130] W3", "Worker three."),
    );
    let mut handles = Vec::new();
    for _ in 0..4 {
        let cloned = service.clone();
        handles.push(thread::spawn(move || cloned.run_cycle()));
    }
    for handle in handles {
        let outcome: MailScanCycleOutcome = handle
            .join()
            .expect("cycle thread join")
            .expect("cycle result");
        let _ = outcome.ingest.sources_processed;
    }
    assert_eq!(all_messages(&service).len(), 3);
    assert!(service
        .store()
        .verify_blobs()
        .expect("verify blobs")
        .is_healthy());

    service.stop_worker();
    assert!(!service.worker_running());
    service.stop_worker();
    assert!(!service.worker_running());
    let health = service.health();
    assert!(!health.worker_running);
    assert_eq!(health.last_cycle_success, Some(true));
}

#[test]
fn worker_stop_and_drop_wake_immediately_and_shutdown_during_scan_joins() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);

    // Stop wakes an idle worker with a long interval immediately.
    let stop_mbox = temp.path().join("stop.mbox");
    write_mbox(
        &stop_mbox,
        &[raw_mail(
            "stop@test.invalid",
            "[SA3#130] Stop",
            "Stop body.",
        )],
    );
    let stop_service = service_with_clock(&temp.path().join("stop-mail"), &clock)
        .with_scan_interval_secs(60)
        .expect("60 second interval");
    add_named(&stop_service, "stop-src", MailSourceKind::Mbox, &stop_mbox);
    stop_service.start_worker().expect("start stop service");
    wait_until(Duration::from_secs(4), "stop service first cycle", || {
        stop_service.health().last_cycle_success.is_some()
    });
    let start = Instant::now();
    stop_service.stop_worker();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!stop_service.worker_running());

    // Dropping the last service handle also stops and joins immediately.
    let drop_mbox = temp.path().join("drop.mbox");
    write_mbox(
        &drop_mbox,
        &[raw_mail(
            "drop@test.invalid",
            "[SA3#130] Drop",
            "Drop body.",
        )],
    );
    let drop_service = service_with_clock(&temp.path().join("drop-mail"), &clock)
        .with_scan_interval_secs(60)
        .expect("60 second interval");
    add_named(&drop_service, "drop-src", MailSourceKind::Mbox, &drop_mbox);
    drop_service.start_worker().expect("start drop service");
    wait_until(Duration::from_secs(4), "drop service first cycle", || {
        drop_service.health().last_cycle_success.is_some()
    });
    let start = Instant::now();
    drop(drop_service);
    assert!(start.elapsed() < Duration::from_secs(2));

    // Requesting shutdown while a cycle may be running finishes cleanly and
    // never leaves the service wedged.
    let bulk_mbox = temp.path().join("bulk.mbox");
    let mut bulk = Vec::new();
    for index in 0..150 {
        bulk.push(raw_mail(
            &format!("bulk-{index}@test.invalid"),
            "[SA3#130] Bulk",
            &format!("Bulk body {index}."),
        ));
    }
    write_mbox(&bulk_mbox, &bulk);
    let bulk_service = service_with_clock(&temp.path().join("bulk-mail"), &clock)
        .with_scan_interval_secs(60)
        .expect("60 second interval");
    add_named(&bulk_service, "bulk-src", MailSourceKind::Mbox, &bulk_mbox);
    bulk_service.start_worker().expect("start bulk worker");
    let stopper = {
        let cloned = bulk_service.clone();
        thread::spawn(move || cloned.stop_worker())
    };
    stopper.join().expect("stopper thread join");
    assert!(!bulk_service.worker_running());
    let cycle = bulk_service.run_cycle().expect("cycle after shutdown");
    assert!(cycle.success);
    assert_eq!(all_messages(&bulk_service).len(), 150);
}

// ---------------------------------------------------------------------------
// Explicit prune
// ---------------------------------------------------------------------------

#[test]
fn prune_requires_confirmation_and_valid_cutoff_without_mutation() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("prune-guard.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail(
            "guard@test.invalid",
            "[SA3#130] Guard",
            "Guard body.",
        )],
    );
    add_named(&service, "guard-src", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("cycle");
    let before = service.store().storage_report().expect("storage before");
    let blobs_before = service
        .store()
        .blobs()
        .list_hashes()
        .expect("blob list before");

    for dry_run in [true, false] {
        let unconfirmed = PruneRequest::from_rfc3339(T_CUT, dry_run, false).expect("valid request");
        match service.prune_older_than(&unconfirmed) {
            Err(MailServiceError::PruneConfirmationRequired) => {}
            other => panic!("expected confirmation error, got {other:?}"),
        }
    }
    for bad in ["", "not-a-timestamp", "2026-10-12", "2026-13-01T00:00:00Z"] {
        match service.prune_cutoff_rfc3339(bad, true, true) {
            Err(MailServiceError::InvalidCutoff) => {}
            other => panic!("expected invalid cutoff for {bad:?}, got {other:?}"),
        }
    }
    match service.prune_cutoff_rfc3339("2026-10-12T00:00:00.123456Z", true, true) {
        Ok(report) => assert!(report.dry_run),
        other => panic!("expected valid fractional cutoff, got {other:?}"),
    }
    assert_eq!(
        service.store().storage_report().expect("storage after"),
        before
    );
    assert_eq!(
        service
            .store()
            .blobs()
            .list_hashes()
            .expect("blob list after"),
        blobs_before
    );
    assert_eq!(all_messages(&service).len(), 1);
}

#[test]
fn prune_dry_run_and_real_delete_old_messages_keep_shared_blobs_and_cursors() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("mailbox.mbox");
    let old_raw = raw_mail("old@test.invalid", "[SA3#130] Old", "Shared body line.");
    let new_raw = raw_mail("new@test.invalid", "[SA3#130] New", "Shared body line.");
    write_mbox(&mbox_path, std::slice::from_ref(&old_raw));
    add_named(&service, "mailbox", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("ingest old");

    clock.set(T2);
    append_mbox(&mbox_path, &new_raw);
    service.run_cycle().expect("ingest new");

    let messages = all_messages(&service);
    assert_eq!(messages.len(), 2);
    let old_msg = messages
        .iter()
        .find(|message| message.message_id.as_deref() == Some("old@test.invalid"))
        .expect("old message");
    let new_msg = messages
        .iter()
        .find(|message| message.message_id.as_deref() == Some("new@test.invalid"))
        .expect("new message");
    let old_raw_sha = old_msg.raw_sha256.clone();
    let new_raw_sha = new_msg.raw_sha256.clone();
    let body_sha = old_msg.body_sha256.clone().expect("old body blob");
    assert_eq!(new_msg.body_sha256.as_deref(), Some(body_sha.as_str()));

    let pre = service.store().storage_report().expect("storage before");
    assert_eq!(pre.messages, 2);
    assert_eq!(pre.tags, 2);
    assert_eq!(pre.occurrences, 2);
    assert_eq!(pre.raw_blobs, 2);
    assert_eq!(pre.body_blobs, 1);
    assert_eq!(pre.sources, 1);
    assert_eq!(pre.source_files, 1);
    let old_raw_size = service
        .store()
        .blobs()
        .size(&old_raw_sha)
        .expect("old raw size")
        .expect("old raw present");
    let new_raw_size = service
        .store()
        .blobs()
        .size(&new_raw_sha)
        .expect("new raw size")
        .expect("new raw present");
    let body_size = service
        .store()
        .blobs()
        .size(&body_sha)
        .expect("body size")
        .expect("body present");
    assert_eq!(pre.raw_bytes, old_raw_size + new_raw_size);
    assert_eq!(pre.body_bytes, body_size);
    assert_eq!(
        pre.total_blob_bytes,
        old_raw_size + new_raw_size + body_size
    );

    let cursors_before = service
        .store()
        .list_source_files("mailbox")
        .expect("cursors before");
    assert_eq!(cursors_before.len(), 1);
    assert!(cursors_before[0].last_complete_offset > 0);

    let old_raw_path = service
        .store()
        .blobs()
        .path_for(&old_raw_sha)
        .expect("old raw path");
    let new_raw_path = service
        .store()
        .blobs()
        .path_for(&new_raw_sha)
        .expect("new raw path");
    let body_path = service
        .store()
        .blobs()
        .path_for(&body_sha)
        .expect("body path");
    let blob_files_before = service.store().blobs().list_hashes().expect("blobs");
    assert_eq!(blob_files_before.len(), 3);

    let dry_report = service
        .prune_cutoff_rfc3339(T_CUT, true, true)
        .expect("dry run prune");
    assert!(dry_report.dry_run);
    assert_eq!(dry_report.cutoff, T_CUT);
    assert_eq!(dry_report.messages_deleted, 1);
    assert_eq!(dry_report.tags_deleted, 1);
    assert_eq!(dry_report.occurrences_deleted, 1);
    assert_eq!(dry_report.blobs_deleted, 1);
    assert_eq!(dry_report.bytes_freed, old_raw_size);
    assert_eq!(dry_report.invalid_timestamps_retained, 0);
    assert!(dry_report.blob_errors.is_empty());
    assert!(dry_report.storage_error.is_none());
    let dry_remaining = dry_report.remaining_storage.expect("dry remaining");
    assert_eq!(dry_remaining.messages, 1);
    assert_eq!(dry_remaining.tags, 1);
    assert_eq!(dry_remaining.occurrences, 1);
    assert_eq!(dry_remaining.raw_blobs, 1);
    assert_eq!(dry_remaining.body_blobs, 1);
    assert_eq!(dry_remaining.raw_bytes, new_raw_size);
    assert_eq!(dry_remaining.body_bytes, body_size);
    assert_eq!(dry_remaining.total_blob_bytes, new_raw_size + body_size);
    assert_eq!(dry_remaining.sources, 1);
    assert_eq!(dry_remaining.source_files, 1);
    // Dry run did not mutate DB or files.
    assert_eq!(all_messages(&service).len(), 2);
    assert_eq!(service.store().storage_report().expect("storage"), pre);
    assert_eq!(
        service.store().blobs().list_hashes().expect("blobs"),
        blob_files_before
    );
    assert!(old_raw_path.exists());
    assert!(new_raw_path.exists());
    assert!(body_path.exists());

    let real_report = service
        .prune_cutoff_rfc3339(T_CUT, false, true)
        .expect("real prune");
    assert!(!real_report.dry_run);
    assert_eq!(real_report.cutoff, T_CUT);
    assert_eq!(real_report.messages_deleted, 1);
    assert_eq!(real_report.tags_deleted, 1);
    assert_eq!(real_report.occurrences_deleted, 1);
    assert_eq!(real_report.blobs_deleted, 1);
    assert_eq!(real_report.bytes_freed, old_raw_size);
    assert_eq!(real_report.invalid_timestamps_retained, 0);
    assert!(real_report.blob_errors.is_empty());
    assert!(real_report.storage_error.is_none());
    assert_eq!(real_report.remaining_storage, Some(dry_remaining));
    assert_eq!(roundtrip_json(&real_report), real_report);

    assert_eq!(message_ids(&service), vec!["new@test.invalid".to_owned()]);
    assert!(service
        .store()
        .get_message_by_raw_sha256(&old_raw_sha)
        .expect("lookup old")
        .is_none());
    assert!(!old_raw_path.exists());
    assert!(new_raw_path.exists());
    assert!(body_path.exists());
    assert!(!service
        .store()
        .blobs()
        .read(&body_sha)
        .expect("shared body readable")
        .is_empty());
    let occurrences = service
        .store()
        .list_occurrences_after(None, 0, 100)
        .expect("occurrences");
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].raw_sha256, new_raw_sha);
    let post = service.store().storage_report().expect("storage after");
    assert_eq!(post.messages, 1);
    assert_eq!(post.tags, 1);
    assert_eq!(post.occurrences, 1);
    assert_eq!(post.raw_blobs, 1);
    assert_eq!(post.body_blobs, 1);
    assert_eq!(post.raw_bytes, new_raw_size);
    assert_eq!(post.body_bytes, body_size);
    assert_eq!(post.total_blob_bytes, new_raw_size + body_size);
    assert_eq!(post.sources, 1);
    assert_eq!(post.source_files, 1);
    assert_eq!(
        service
            .store()
            .list_source_files("mailbox")
            .expect("cursors after"),
        cursors_before
    );
    assert_eq!(
        get_source(service.store(), "mailbox")
            .expect("get source")
            .expect("source retained")
            .name,
        "mailbox"
    );

    // Idempotent repeat.
    let repeat = service
        .prune_cutoff_rfc3339(T_CUT, false, true)
        .expect("repeat prune");
    assert_eq!(repeat.messages_deleted, 0);
    assert_eq!(repeat.tags_deleted, 0);
    assert_eq!(repeat.occurrences_deleted, 0);
    assert_eq!(repeat.blobs_deleted, 0);
    assert_eq!(repeat.bytes_freed, 0);
    assert_eq!(repeat.remaining_storage, Some(post));
    assert_eq!(repeat.blob_errors, Vec::<String>::new());

    // Cursors were retained, so a later scan does not re-ingest pruned mail.
    clock.set(T3);
    let cycle = service.run_cycle().expect("cycle after prune");
    assert!(cycle.success);
    assert_eq!(cycle.ingest.new_messages, 0);
    assert_eq!(message_ids(&service), vec!["new@test.invalid".to_owned()]);

    let verification = service.verify_storage().expect("verify after prune");
    assert!(verification.healthy);
    assert!(verification.verification.missing.is_empty());
    assert!(verification.verification.corrupt.is_empty());
    assert!(verification.verification.unreferenced.is_empty());
    let health = service.health();
    assert!(health.healthy, "reasons: {:?}", health.degraded_reasons);
}

#[test]
fn prune_retains_invalid_timestamps_and_cutoff_equality() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("timestamps.mbox");
    write_mbox(
        &mbox_path,
        &[
            raw_mail("older@test.invalid", "[SA3#130] Older", "Older body."),
            raw_mail("equal@test.invalid", "[SA3#130] Equal", "Equal body."),
            raw_mail("newer@test.invalid", "[SA3#130] Newer", "Newer body."),
            raw_mail("invalid@test.invalid", "[SA3#130] Invalid", "Invalid body."),
        ],
    );
    add_named(&service, "stamps-src", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("ingest");

    {
        let conn = service.store().connect_writable().expect("writable");
        conn.execute(
            "UPDATE mail_messages SET ingested_at = ?1 WHERE message_id = ?2",
            params!["2026-10-12T08:00:00+00:00", "older@test.invalid"],
        )
        .expect("set older");
        conn.execute(
            "UPDATE mail_messages SET ingested_at = ?1 WHERE message_id = ?2",
            params![T_CUT, "equal@test.invalid"],
        )
        .expect("set equal");
        conn.execute(
            "UPDATE mail_messages SET ingested_at = ?1 WHERE message_id = ?2",
            params![T2, "newer@test.invalid"],
        )
        .expect("set newer");
        conn.execute(
            "UPDATE mail_messages SET ingested_at = 'not-a-timestamp' WHERE message_id = 'invalid@test.invalid'",
            [],
        )
        .expect("set invalid");
    }

    let dry = service
        .prune_cutoff_rfc3339(T_CUT, true, true)
        .expect("dry prune timestamps");
    assert_eq!(dry.messages_deleted, 1);
    assert_eq!(dry.invalid_timestamps_retained, 1);
    assert_eq!(dry.remaining_storage.expect("remaining").messages, 3);
    assert_eq!(all_messages(&service).len(), 4);

    let real = service
        .prune_cutoff_rfc3339(T_CUT, false, true)
        .expect("real prune timestamps");
    assert_eq!(real.messages_deleted, 1);
    assert_eq!(real.invalid_timestamps_retained, 1);
    let mut remaining = message_ids(&service);
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            "equal@test.invalid".to_owned(),
            "invalid@test.invalid".to_owned(),
            "newer@test.invalid".to_owned()
        ]
    );

    // Far-future cutoff removes all valid timestamps but never the invalid row.
    let future = service
        .prune_cutoff_rfc3339("9999-12-31T23:59:59Z", false, true)
        .expect("future prune");
    assert_eq!(future.messages_deleted, 2);
    assert_eq!(future.invalid_timestamps_retained, 1);
    assert_eq!(
        message_ids(&service),
        vec!["invalid@test.invalid".to_owned()]
    );
    assert!(future.remaining_storage.is_some());
}

#[test]
fn prune_orphan_blobs_is_explicit_dry_run_and_preserves_referenced_blobs() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("orphans.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail(
            "orphan-src@test.invalid",
            "[SA3#130] Orphan",
            "Referenced body.",
        )],
    );
    add_named(&service, "orphan-src", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("cycle");
    let message = all_messages(&service).remove(0);
    let raw_sha = message.raw_sha256;
    let body_sha = message.body_sha256.expect("body");
    let raw_path = service
        .store()
        .blobs()
        .path_for(&raw_sha)
        .expect("raw path");
    let body_path = service
        .store()
        .blobs()
        .path_for(&body_sha)
        .expect("body path");

    let orphan = service
        .store()
        .blobs()
        .store_raw_bytes(b"unreferenced orphan bytes")
        .expect("store orphan");
    let orphan_path = service
        .store()
        .blobs()
        .path_for(&orphan.hash)
        .expect("orphan path");
    let pre = service.store().storage_report().expect("pre storage");
    let health = service.health();
    let blob_health = health.blob_health.expect("blob health");
    assert_eq!(blob_health.unreferenced, 1);
    assert_eq!(blob_health.unreferenced_bytes, orphan.size);
    assert!(health
        .warnings
        .iter()
        .any(|warning| warning.contains("unreferenced mail blobs")));

    match service.prune_orphan_blobs(false, false) {
        Err(MailServiceError::PruneConfirmationRequired) => {}
        other => panic!("expected confirmation error, got {other:?}"),
    }
    match service.prune_orphan_blobs(true, false) {
        Err(MailServiceError::PruneConfirmationRequired) => {}
        other => panic!("expected confirmation error, got {other:?}"),
    }
    assert!(orphan_path.exists());

    let dry = service
        .prune_orphan_blobs(true, true)
        .expect("dry orphan prune");
    assert!(dry.dry_run);
    assert_eq!(dry.blobs_deleted, 1);
    assert_eq!(dry.bytes_freed, orphan.size);
    assert!(dry.blob_errors.is_empty());
    assert!(dry.storage_error.is_none());
    assert_eq!(
        dry.remaining_storage
            .expect("dry remaining")
            .total_blob_bytes,
        pre.total_blob_bytes - orphan.size
    );
    assert_eq!(roundtrip_json(&dry), dry);
    assert!(orphan_path.exists());
    assert!(raw_path.exists());
    assert!(body_path.exists());
    assert_eq!(
        service.store().storage_report().expect("unchanged storage"),
        pre
    );

    let real = service
        .prune_orphan_blobs(false, true)
        .expect("real orphan prune");
    assert!(!real.dry_run);
    assert_eq!(real.blobs_deleted, 1);
    assert_eq!(real.bytes_freed, orphan.size);
    assert!(real.blob_errors.is_empty());
    assert!(real.storage_error.is_none());
    assert!(!orphan_path.exists());
    assert!(raw_path.exists());
    assert!(body_path.exists());
    let remaining = real.remaining_storage.expect("remaining storage");
    assert_eq!(remaining.messages, 1);
    assert_eq!(
        remaining.total_blob_bytes,
        pre.total_blob_bytes - orphan.size
    );
    let health = service.health();
    assert_eq!(
        health
            .blob_health
            .as_ref()
            .expect("blob health")
            .unreferenced,
        0
    );
    assert!(health.healthy, "reasons: {:?}", health.degraded_reasons);

    let repeat = service
        .prune_orphan_blobs(false, true)
        .expect("repeat orphan prune");
    assert_eq!(repeat.blobs_deleted, 0);
    assert_eq!(repeat.bytes_freed, 0);
    assert!(repeat.blob_errors.is_empty());
    assert_eq!(repeat.remaining_storage, Some(remaining));
}

#[test]
fn prune_reports_blob_errors_without_following_symlinks_or_panicking() {
    let temp = tempdir().expect("tempdir");
    let clock = TestClock::new(T1);
    let service = service_with_clock(&temp.path().join("mail"), &clock);
    let mbox_path = temp.path().join("symlink.mbox");
    write_mbox(
        &mbox_path,
        &[raw_mail(
            "symlink@test.invalid",
            "[SA3#130] Symlink",
            "Symlink body.",
        )],
    );
    add_named(&service, "symlink-src", MailSourceKind::Mbox, &mbox_path);
    service.run_cycle().expect("cycle");
    let message = all_messages(&service).remove(0);
    let raw_sha = message.raw_sha256;

    let raw_path = service
        .store()
        .blobs()
        .path_for(&raw_sha)
        .expect("raw path");
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, b"outside file contents").expect("write outside");
    fs::remove_file(&raw_path).expect("remove raw blob");
    std::os::unix::fs::symlink(&outside, &raw_path).expect("symlink blob");

    let report: PruneReport = service
        .prune_cutoff_rfc3339("2030-01-01T00:00:00Z", false, true)
        .expect("prune with bad blob entry reports instead of failing");
    assert!(!report.dry_run);
    assert_eq!(report.messages_deleted, 1);
    assert!(!report.blob_errors.is_empty());
    assert!(report
        .blob_errors
        .iter()
        .all(|error| error.len() <= MAX_SERVICE_ERROR_BYTES));
    assert!(all_messages(&service).is_empty());
    // The external target and the symlink itself were not followed or removed.
    assert_eq!(
        fs::read(&outside).expect("outside still readable"),
        b"outside file contents"
    );
    let metadata = fs::symlink_metadata(&raw_path).expect("symlink still present");
    assert!(metadata.file_type().is_symlink());
    // Storage report also degrades to a typed report error instead of panicking.
    assert!(report.storage_error.is_some());
    assert!(report.remaining_storage.is_none());
    assert_eq!(roundtrip_json(&report), report);
}
