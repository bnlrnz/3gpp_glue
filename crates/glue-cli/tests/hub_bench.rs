//! Offline repeatable process benchmark for the real `glue serve --role hub`
//! binary on a synthetic migrated-data-sized state directory.
//!
//! Measures startup-to-first-response, idle RSS (with peak high-water mark)
//! and typical SSR/API read latency over the public Unix socket. Dataset rows
//! are seeded through public library APIs (`HubRuntime`, `EventLog`,
//! `OperationStore` helpers); no raw SQL, external network, real migrated
//! state or private data is used. SPEC §10 targets (idle ≤ 50 MiB RSS,
//! startup ≤ 200 ms, typical SSR/API read p95 ≤ 50 ms) are reported as
//! informational booleans; only generous runaway guards fail the test.

mod support;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use glue_core::config::Role;
use glue_core::db;
use glue_core::events::{EventLog, NewEvent, Severity};
use glue_core::ops::{finish_operation, insert_operation, start_operation, OperationStatus};
use glue_web::{HubRuntime, HUB_ACTION_OPERATION_KIND, HUB_JOB_OPERATION_KIND};
use serde_json::json;
use support::{request, RoleFixture, RoleProcess};

type BenchResult<T> = Result<T, Box<dyn Error>>;

/// Synthetic migrated-data-sized dataset constants.
const EVENT_COUNT: usize = 3_000;
const OPERATION_COUNT: usize = 240;

/// Measurement shape and SPEC §10 informational targets/goals.
const WARMUP_ITERATIONS: usize = 3;
const MEASURED_ITERATIONS: usize = 60;
const IDLE_SETTLE: Duration = Duration::from_millis(150);
const HUB_IDLE_RSS_TARGET_MIB: f64 = 50.0;
const HUB_STARTUP_TARGET_MS: f64 = 200.0;
const HUB_READ_P95_TARGET_MS: f64 = 50.0;

/// Generous runaway guards only (never brittle timing gates).
const RUNAWAY_RSS_GUARD_MIB: f64 = 300.0;
const RUNAWAY_STARTUP_GUARD_MS: f64 = 10_000.0;
const RUNAWAY_READ_P95_GUARD_MS: f64 = 1_000.0;

/// Fixed synthetic timestamp embedded in seeded payloads/parameters.
const FIXED_TIMESTAMP: &str = "2026-10-16T12:00:00Z";

/// Deterministic event pattern: 12 kinds/severities spanning Hub operation,
/// job, SCAS, Specs, Stats, daily and digest activity.
const EVENT_PATTERN: [(&str, Severity, &str); 12] = [
    (
        "operation.queued",
        Severity::Info,
        "Synthetic operation queued",
    ),
    (
        "operation.started",
        Severity::Info,
        "Synthetic operation started",
    ),
    (
        "operation.succeeded",
        Severity::Info,
        "Synthetic operation succeeded",
    ),
    (
        "operation.failed",
        Severity::Error,
        "Synthetic operation failed",
    ),
    (
        "operation.interrupted",
        Severity::Warning,
        "Synthetic operation interrupted",
    ),
    ("job.failed", Severity::Error, "Synthetic job failed"),
    (
        "scas.new_document",
        Severity::Info,
        "Synthetic SCAS document",
    ),
    ("spec.new_pdf", Severity::Info, "Synthetic Specs PDF"),
    ("stats.run.completed", Severity::Info, "Synthetic Stats run"),
    ("daily.run.completed", Severity::Info, "Synthetic daily run"),
    ("digest.sent", Severity::Info, "Synthetic digest sent"),
    (
        "hub.action.completed",
        Severity::Info,
        "Synthetic hub action",
    ),
];

const OPERATION_KINDS: [&str; 5] = [
    "dummy",
    HUB_ACTION_OPERATION_KIND,
    HUB_JOB_OPERATION_KIND,
    "scas.update",
    "specs.sync",
];

struct SeededState {
    events: usize,
    operations: usize,
    succeeded: usize,
    failed: usize,
}

struct Endpoint {
    name: &'static str,
    path: &'static str,
    marker: &'static str,
}

const ENDPOINTS: [Endpoint; 4] = [
    Endpoint {
        name: "landing",
        path: "/",
        marker: "<h1>Hub</h1>",
    },
    Endpoint {
        name: "health",
        path: "/health",
        marker: "<h1>Health</h1>",
    },
    Endpoint {
        name: "status",
        path: "/api/status",
        marker: "\"name\":\"Glue Hub\"",
    },
    Endpoint {
        name: "activity",
        path: "/activity",
        marker: "Synthetic hub action #2999",
    },
];

struct LatencyStats {
    count: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
}

impl LatencyStats {
    fn from_samples(samples: &[f64], label: &str) -> Self {
        assert!(!samples.is_empty(), "{label} has no latency samples");
        let mut sorted = samples.to_vec();
        sorted.sort_by(|left, right| left.total_cmp(right));
        Self {
            count: sorted.len(),
            min_ms: sorted[0],
            p50_ms: percentile(&sorted, 50.0),
            p95_ms: percentile(&sorted, 95.0),
            max_ms: sorted[sorted.len() - 1],
        }
    }
}

fn percentile(sorted: &[f64], percentile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((percentile / 100.0) * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn seed_hub_state(state_dir: &std::path::Path) -> BenchResult<SeededState> {
    // Open HubRuntime once to apply core + Hub migrations and expose the
    // public EventLog/OperationStore helpers on the same control DB.
    let runtime = HubRuntime::open(state_dir, BTreeMap::new())?;
    let db_path = runtime.db_path().to_path_buf();
    let conn = db::open(&db_path)?;

    let mut failed = 0_usize;
    let mut succeeded = 0_usize;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    for index in 0..OPERATION_COUNT {
        let kind = OPERATION_KINDS[index % OPERATION_KINDS.len()];
        let resource = format!("bench.resource.{}", index % 32);
        let params = json!({
            "synthetic_index": index,
            "resource": resource,
            "run_at": FIXED_TIMESTAMP,
            "trigger": if index % 10 == 0 { "manual" } else { "daily" },
        })
        .to_string();
        let operation = insert_operation(
            &conn,
            kind,
            Some(&resource),
            Some(&params),
            Some("hub-bench"),
        )?;
        start_operation(&conn, operation.id, 1)?;
        if index % 8 == 7 {
            finish_operation(
                &conn,
                operation.id,
                OperationStatus::Failed,
                None,
                Some("synthetic command failed with exit status 3"),
            )?;
            failed += 1;
        } else {
            let result = json!({"ok": true, "synthetic_index": index}).to_string();
            finish_operation(
                &conn,
                operation.id,
                OperationStatus::Succeeded,
                Some(&result),
                None,
            )?;
            succeeded += 1;
        }
    }

    for index in 0..EVENT_COUNT {
        let (kind, severity, title_prefix) = EVENT_PATTERN[index % EVENT_PATTERN.len()];
        let payload = json!({
            "title": format!("{title_prefix} #{index}"),
            "subject": format!(
                "Synthetic 3GPP TS {}.{:03} change #{}",
                23 + (index % 6),
                501 + (index % 50),
                index
            ),
            "detail": format!(
                "Synthetic migrated event row {index} ({kind}) dated {FIXED_TIMESTAMP}"
            ),
            "url": format!("/activity?q=synthetic-{}", index % 50),
            "run_at": FIXED_TIMESTAMP,
            "synthetic_index": index,
        });
        let mut event = NewEvent::new(kind, "hub", severity, payload)
            .with_key(format!("synthetic:{}", index % 64));
        if index % 3 == 0 {
            event = event.with_operation_id(((index % OPERATION_COUNT) + 1) as i64);
        }
        let stored = EventLog::append_in(&conn, &event)?;
        assert!(stored.id > 0, "seeded event must receive a positive id");
    }
    conn.execute_batch("COMMIT")?;
    drop(conn);

    // Populate the rebuildable `hub_events` aggregate through the public pull
    // path before the benchmark process starts (mirrors a migrated Hub state).
    let summary = runtime.pull_all();
    assert!(
        summary.errors.is_empty(),
        "seed pull errors: {:?}",
        summary.errors
    );
    assert_eq!(
        summary.pulled, EVENT_COUNT,
        "seed pull inserted unexpected count: {summary:?}"
    );
    let hub = summary
        .sources
        .iter()
        .find(|source| source.source == "hub")
        .expect("seed pull must include local hub source");
    assert_eq!(hub.fetched, EVENT_COUNT);
    assert_eq!(hub.inserted, EVENT_COUNT);
    assert_eq!(hub.cursor, EVENT_COUNT as i64);

    // Drop stops/joins the runner's workers and releases the database before
    // the separate `glue serve` process opens it.
    drop(runtime);

    Ok(SeededState {
        events: EVENT_COUNT,
        operations: OPERATION_COUNT,
        succeeded,
        failed,
    })
}

#[test]
fn hub_process_benchmark_offline() {
    let fixture = RoleFixture::new(Role::Hub);
    let seeded = seed_hub_state(&fixture.state_dir).expect("seed synthetic Hub state");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "hub_bench dataset=synthetic_migrated_hub build_profile={profile} events={} operations={} operations_succeeded={} operations_failed={} operation_kinds={} event_kinds={} active_sources={} fixed_timestamp={FIXED_TIMESTAMP}",
        seeded.events,
        seeded.operations,
        seeded.succeeded,
        seeded.failed,
        OPERATION_KINDS.len(),
        EVENT_PATTERN.len(),
        1,
    );

    // Startup-to-first-successful-response over the real public Unix socket.
    let spawn_started = Instant::now();
    let process = RoleProcess::spawn(&fixture);
    let public_socket = process
        .public_socket
        .clone()
        .expect("Hub fixture has public socket");
    let first_response = wait_first_response(&public_socket, &process);
    let startup_ms = spawn_started.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(first_response.status, 200, "first /healthz response");
    let health = first_response.json();
    assert_eq!(health["status"], "ok", "first /healthz payload: {health}");
    assert_eq!(health["role"], "hub", "first /healthz payload: {health}");
    println!(
        "hub_bench startup_to_first_response_ms={startup_ms:.2} endpoint=/healthz target_ms={HUB_STARTUP_TARGET_MS:.0} target_met={} runaway_guard_ms={RUNAWAY_STARTUP_GUARD_MS:.0} runaway_guard_met={}",
        startup_ms <= HUB_STARTUP_TARGET_MS,
        startup_ms <= RUNAWAY_STARTUP_GUARD_MS,
    );
    assert!(
        startup_ms <= RUNAWAY_STARTUP_GUARD_MS,
        "startup to first response {startup_ms:.2} ms exceeded generous {RUNAWAY_STARTUP_GUARD_MS:.0} ms guard\nstderr:\n{}",
        process.stderr()
    );

    // Internal health should be up alongside the public listener.
    let internal_health = get_ok(&process.internal_socket, "/internal/v1/health");
    let internal_json = internal_health.json();
    assert_eq!(internal_json["status"], "ok");
    assert_eq!(internal_json["role"], "hub");

    // Idle RSS after a short settle (no measured traffic yet).
    let pid = process.pid().expect("Hub process has a live child pid");
    thread::sleep(IDLE_SETTLE);
    let (idle_rss, idle_peak) = process_rss_mib(pid).expect("read idle RSS from /proc");
    let idle_target_met = idle_rss <= HUB_IDLE_RSS_TARGET_MIB;
    let idle_guard_met = idle_rss < RUNAWAY_RSS_GUARD_MIB;
    println!(
        "hub_bench idle_rss_mib={idle_rss:.2} idle_peak_rss_mib={} target_mib={HUB_IDLE_RSS_TARGET_MIB:.0} target_met={idle_target_met} runaway_guard_mib={RUNAWAY_RSS_GUARD_MIB:.0} runaway_guard_met={idle_guard_met}",
        format_peak(idle_peak),
    );
    assert!(
        idle_guard_met,
        "idle RSS {idle_rss:.2} MiB exceeds generous {RUNAWAY_RSS_GUARD_MIB:.0} MiB guard\nstderr:\n{}",
        process.stderr()
    );

    // Warm up every representative endpoint and sanity-check the seeded state.
    for endpoint in &ENDPOINTS {
        for _ in 0..WARMUP_ITERATIONS {
            let response = get_ok(&public_socket, endpoint.path);
            assert_marker(endpoint, &response);
        }
    }
    assert_seeded_state_visible(&public_socket);

    // Typical SSR/status/API read latency over the public Unix socket.
    let mut all_samples = Vec::with_capacity(ENDPOINTS.len() * MEASURED_ITERATIONS);
    for endpoint in &ENDPOINTS {
        let mut samples = Vec::with_capacity(MEASURED_ITERATIONS);
        for _ in 0..MEASURED_ITERATIONS {
            let started = Instant::now();
            let response = request(&public_socket, "GET", endpoint.path, &[], b"")
                .unwrap_or_else(|error| panic!("GET {} failed: {error}", endpoint.path));
            let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
            assert_eq!(
                response.status,
                200,
                "GET {} returned HTTP {}\n{}",
                endpoint.path,
                response.status,
                response.text()
            );
            assert_marker(endpoint, &response);
            samples.push(elapsed_ms);
        }
        let stats = LatencyStats::from_samples(&samples, endpoint.name);
        let target_met = stats.p95_ms <= HUB_READ_P95_TARGET_MS;
        println!(
            "hub_bench endpoint={} path={} requests={} warmup={WARMUP_ITERATIONS} min_ms={:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2} target_p95_ms={HUB_READ_P95_TARGET_MS:.0} target_met={target_met}",
            endpoint.name,
            endpoint.path,
            stats.count,
            stats.min_ms,
            stats.p50_ms,
            stats.p95_ms,
            stats.max_ms,
        );
        assert!(
            stats.p95_ms <= RUNAWAY_READ_P95_GUARD_MS,
            "endpoint {} p95 {:.2} ms exceeded generous {RUNAWAY_READ_P95_GUARD_MS:.0} ms guard",
            endpoint.name,
            stats.p95_ms
        );
        all_samples.extend(samples);
    }
    let aggregate = LatencyStats::from_samples(&all_samples, "aggregate");
    let aggregate_target_met = aggregate.p95_ms <= HUB_READ_P95_TARGET_MS;
    let aggregate_guard_met = aggregate.p95_ms <= RUNAWAY_READ_P95_GUARD_MS;
    println!(
        "hub_bench aggregate requests={} min_ms={:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2} target_p95_ms={HUB_READ_P95_TARGET_MS:.0} target_met={aggregate_target_met} runaway_guard_ms={RUNAWAY_READ_P95_GUARD_MS:.0} runaway_guard_met={aggregate_guard_met}",
        aggregate.count,
        aggregate.min_ms,
        aggregate.p50_ms,
        aggregate.p95_ms,
        aggregate.max_ms,
    );
    assert!(
        aggregate_guard_met,
        "aggregate read p95 {:.2} ms exceeded generous {RUNAWAY_READ_P95_GUARD_MS:.0} ms guard",
        aggregate.p95_ms
    );

    // Post-measurement RSS (peak high-water mark includes benchmark traffic).
    let (post_rss, post_peak) = process_rss_mib(pid).expect("read post-benchmark RSS");
    println!(
        "hub_bench post_bench_rss_mib={post_rss:.2} post_bench_peak_rss_mib={}",
        format_peak(post_peak),
    );
    assert!(
        post_rss < RUNAWAY_RSS_GUARD_MIB,
        "post-benchmark RSS {post_rss:.2} MiB exceeds generous {RUNAWAY_RSS_GUARD_MIB:.0} MiB guard\nstderr:\n{}",
        process.stderr()
    );

    // Graceful SIGTERM shutdown, socket cleanup and temp-dir cleanup.
    process.shutdown();
    drop(fixture);
    println!(
        "hub_bench result=passed shutdown=clean endpoints={} measured_requests={} target_booleans=informational",
        ENDPOINTS.len(),
        aggregate.count,
    );
}

fn wait_first_response(
    public_socket: &std::path::Path,
    process: &RoleProcess,
) -> support::HttpResponse {
    let deadline = Instant::now() + Duration::from_millis(RUNAWAY_STARTUP_GUARD_MS as u64);
    loop {
        let last_error = match request(public_socket, "GET", "/healthz", &[], b"") {
            Ok(response) if response.status == 200 => return response,
            Ok(response) => format!("HTTP {}: {}", response.status, response.text()),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            panic!(
                "Hub public /healthz not ready within {RUNAWAY_STARTUP_GUARD_MS:.0} ms: {last_error}\nstderr:\n{}",
                process.stderr()
            );
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn get_ok(socket: &std::path::Path, path: &str) -> support::HttpResponse {
    let response = request(socket, "GET", path, &[], b"")
        .unwrap_or_else(|error| panic!("GET {path} on {} failed: {error}", socket.display()));
    assert_eq!(
        response.status,
        200,
        "GET {path} returned HTTP {}\n{}",
        response.status,
        response.text()
    );
    response
}

fn assert_marker(endpoint: &Endpoint, response: &support::HttpResponse) {
    let body = response.text();
    assert!(
        body.contains(endpoint.marker),
        "GET {} missing marker {:?}\n{}",
        endpoint.path,
        endpoint.marker,
        body.chars().take(500).collect::<String>()
    );
}

fn assert_seeded_state_visible(public_socket: &std::path::Path) {
    let landing = get_ok(public_socket, "/").text();
    assert!(landing.contains("<h1>Hub</h1>"));
    assert!(landing.contains("hub.action.completed"));
    assert!(landing.contains("synthetic:55"));
    assert!(landing.contains("specs.sync"));
    assert!(landing.contains("Recent operations"));
    assert!(landing.contains("Recent changes"));

    let health = get_ok(public_socket, "/health").text();
    assert!(health.contains("<h1>Health</h1>"));

    let status = get_ok(public_socket, "/api/status").json();
    assert_eq!(status["name"], "Glue Hub");
    assert_eq!(status["role"], "hub");
    assert_eq!(status["health"]["ok"], true, "status health: {status}");
    assert_eq!(status["data"]["counts"]["events"], EVENT_COUNT as u64);
    assert_eq!(
        status["data"]["counts"]["operations"],
        OPERATION_COUNT as u64
    );
    assert_eq!(status["data"]["counts"]["peers"], 0);

    let activity = get_ok(public_socket, "/activity").text();
    assert!(
        activity.contains(&format!("Showing 100 of {EVENT_COUNT} matching events")),
        "activity feed summary missing"
    );
    assert!(activity.contains("Synthetic hub action #2999"));
    assert!(activity.contains("hub.action.completed"));
    assert!(activity.contains("data-event-list"));
    assert!(activity.contains("Recent Hub operations"));

    let filtered = get_ok(public_socket, "/activity?kind=scas.new_document&limit=25").text();
    assert!(
        filtered.contains("Showing 25 of 250 matching events"),
        "filtered activity feed summary missing"
    );
    assert!(filtered.contains("Synthetic SCAS document"));
    assert!(!filtered.contains("Synthetic hub action #2999"));
    let events = get_ok(
        public_socket,
        "/api/v1/events?kind=scas.new_document&limit=5",
    )
    .json();
    assert_eq!(events["events"].as_array().map(Vec::len), Some(5));
    assert_eq!(events["count"], 5);
}

fn format_peak(peak: Option<f64>) -> String {
    peak.map(|value| format!("{value:.2}"))
        .unwrap_or_else(|| "unavailable".to_owned())
}

fn process_rss_mib(pid: u32) -> Result<(f64, Option<f64>), String> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|error| format!("read /proc/{pid}/status: {error}"))?;
    parse_rss_status(&status)
}

fn parse_rss_status(status: &str) -> Result<(f64, Option<f64>), String> {
    let mut current = None;
    let mut peak = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            current = parse_kib(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak = parse_kib(rest);
        }
    }
    let current = current.ok_or_else(|| "VmRSS unavailable from /proc status".to_owned())?;
    Ok((current, peak))
}

fn parse_kib(rest: &str) -> Option<f64> {
    let value = rest.split_whitespace().next()?.parse::<f64>().ok()?;
    Some(value / 1024.0)
}
