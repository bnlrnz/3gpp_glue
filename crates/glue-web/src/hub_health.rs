//! Hub health, inventory and aggregate status read models.
//!
//! The health page and landing page read this module's snapshot:
//!
//! * peer roles are probed over their configured internal Unix sockets
//!   (`GET /internal/v1/status`) and their shared status manifests are parsed;
//! * configured Hub apps are probed over HTTP only when their `health_url` or
//!   `status_url` is an absolute `http://`/`https://` URL (relative paths are
//!   display-only and skipped silently);
//! * configured jobs are inspected from the latest `hub.job` operation for
//!   their resource, with daily-job freshness compared against the 36-hour
//!   stale threshold;
//! * inventory counts are derived from the attached peer/app manifests.
//!
//! Every probe is blocking, bounded and tolerant: failures become warnings and
//! never panic, response sizes and error strings are capped, and configured
//! secrets are never included in the snapshot or status manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use glue_core::config::{Config, HubApp, HubSchedule, Role};
use glue_core::db;
use glue_core::ops::OperationStatus;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hub::HubRuntime;
use crate::hub_actions::{job_resource, HUB_JOB_OPERATION_KIND};
use crate::hub_daily::last_daily_report;
use crate::internal_http;
use crate::routes::{ManifestData, ManifestHealth, ManifestLinks, StatusManifest};

/// Age in seconds after which a daily job without a fresh finish is stale.
pub const STALE_AFTER_S: i64 = 36 * 3600;

/// Per-probe timeout for peer sockets, app health checks and manifests.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum status-manifest response size accepted from a peer or app.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Maximum health-check response body bytes read from an app.
pub const MAX_HEALTH_RESPONSE_BYTES: usize = 256;

/// Maximum characters retained for a bounded error or warning detail.
pub const MAX_ERROR_CHARS: usize = 300;

const MAX_MANIFEST_CAPABILITIES: usize = 64;
const MAX_MANIFEST_COUNT_KEYS: usize = 256;
const MAX_MANIFEST_STRING_CHARS: usize = 512;
const MAX_MANIFEST_CAPABILITY_CHARS: usize = 256;
const MAX_COUNT_KEY_CHARS: usize = 128;
const MAX_WARNING_CHARS: usize = 512;

/// Tolerant summary of a role's shared status manifest JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubManifestSummary {
    pub name: String,
    pub role: Option<String>,
    pub version: Option<String>,
    pub health_ok: Option<bool>,
    pub health_detail: Option<String>,
    pub updated_at: Option<String>,
    pub counts: BTreeMap<String, u64>,
    pub capabilities: Vec<String>,
}

/// Health row for one internal Hub peer or configured Hub app.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceHealth {
    pub name: String,
    pub url: String,
    pub description: String,
    pub category: String,
    pub icon: String,
    pub health_url: Option<String>,
    pub status_url: Option<String>,
    pub ok: Option<bool>,
    pub status_code: Option<u16>,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
    pub manifest: Option<HubManifestSummary>,
    pub manifest_error: Option<String>,
}

/// Freshness row for one configured Hub job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobHealth {
    pub name: String,
    pub schedule: String,
    pub status: String,
    pub finished: Option<String>,
    pub age_s: Option<i64>,
    pub stale: bool,
    pub error: Option<String>,
    pub stale_after_s: i64,
}

/// One degraded/failed check surfaced on the Hub health and landing pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthWarning {
    pub source: String,
    pub message: String,
}

/// One deterministic inventory summary label/value pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryCount {
    pub label: String,
    pub value: u64,
}

/// Inventory summary derived from attached manifests and job freshness.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventorySummary {
    pub summary: Vec<InventoryCount>,
    pub counts_by_peer: BTreeMap<String, BTreeMap<String, u64>>,
    pub warnings: Vec<HealthWarning>,
}

/// Hub health report for `/health/data` and the health/landing pages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    pub services: Vec<ServiceHealth>,
    pub jobs: Vec<JobHealth>,
    pub warnings: Vec<HealthWarning>,
    pub generated_at: String,
    pub generated_at_display: String,
}

/// Complete `GET /health/data` payload.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub health: HealthReport,
    pub inventory: InventorySummary,
}

/// Collects the Hub health and inventory snapshot at `now`.
///
/// This is a blocking function because probes use blocking sockets/HTTP with
/// short timeouts; async handlers should call it inside `spawn_blocking`.
pub fn collect_snapshot(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
) -> HealthSnapshot {
    let mut warnings = Vec::new();
    let jobs = collect_jobs(config, runtime, now, &mut warnings);
    let entries = collect_services(config, &mut warnings);
    let health = HealthReport {
        services: entries.iter().map(|entry| entry.service.clone()).collect(),
        jobs,
        warnings,
        generated_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        generated_at_display: now.format("%Y-%m-%d %H:%M").to_string(),
    };
    let inventory = build_inventory(&entries, &health.jobs, &health.warnings);
    HealthSnapshot { health, inventory }
}

/// Collects only the health report at `now`.
pub fn collect_health(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
) -> HealthReport {
    collect_snapshot(config, runtime, now).health
}

/// Collects only the inventory summary at `now`.
pub fn collect_inventory(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
) -> InventorySummary {
    collect_snapshot(config, runtime, now).inventory
}

/// Tolerantly parses a shared status-manifest JSON value.
///
/// Requires a JSON object; wrong field types and missing fields default to
/// empty/`None` values, counts retain only `u64` integers and capabilities are
/// capped to a bounded number of bounded strings.
pub fn parse_manifest_summary(value: &Value) -> Result<HubManifestSummary, String> {
    let Some(object) = value.as_object() else {
        return Err("manifest is not a JSON object".to_owned());
    };
    let health = object.get("health").and_then(Value::as_object);
    let data = object.get("data").and_then(Value::as_object);

    let mut counts = BTreeMap::new();
    if let Some(raw_counts) = data
        .and_then(|data| data.get("counts"))
        .and_then(Value::as_object)
    {
        for (key, raw) in raw_counts.iter().take(MAX_MANIFEST_COUNT_KEYS) {
            let Some(value) = raw.as_u64() else {
                continue;
            };
            let key = truncate_chars(key.trim(), MAX_COUNT_KEY_CHARS);
            if key.is_empty() {
                continue;
            }
            counts.insert(key, value);
        }
    }

    let capabilities = object
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|capabilities| {
            capabilities
                .iter()
                .take(MAX_MANIFEST_CAPABILITIES)
                .filter_map(Value::as_str)
                .map(|value| truncate_chars(value.trim(), MAX_MANIFEST_CAPABILITY_CHARS))
                .filter(|value| !value.is_empty())
                .collect()
        })
        .unwrap_or_default();

    Ok(HubManifestSummary {
        name: manifest_string(object, "name", MAX_MANIFEST_STRING_CHARS).unwrap_or_default(),
        role: manifest_string(object, "role", MAX_MANIFEST_STRING_CHARS),
        version: manifest_string(object, "version", MAX_MANIFEST_STRING_CHARS),
        health_ok: health
            .and_then(|health| health.get("ok"))
            .and_then(Value::as_bool),
        health_detail: health
            .and_then(|health| health.get("detail"))
            .and_then(Value::as_str)
            .map(|detail| truncate_chars(detail.trim(), MAX_MANIFEST_STRING_CHARS))
            .filter(|detail| !detail.is_empty()),
        updated_at: data
            .and_then(|data| data.get("updated_at"))
            .and_then(Value::as_str)
            .map(|value| truncate_chars(value.trim(), MAX_MANIFEST_STRING_CHARS))
            .filter(|value| !value.is_empty()),
        counts,
        capabilities,
    })
}

fn manifest_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
    max_chars: usize,
) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(|value| truncate_chars(value.trim(), max_chars))
        .filter(|value| !value.is_empty())
}

fn parse_manifest_body(bytes: &[u8]) -> Result<HubManifestSummary, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "invalid manifest JSON: {}",
            bounded_error(&error.to_string(), MAX_ERROR_CHARS)
        )
    })?;
    parse_manifest_summary(&value).map_err(|error| bounded_error(&error, MAX_ERROR_CHARS))
}

// ---------------------------------------------------------------------------
// Job freshness
// ---------------------------------------------------------------------------

fn collect_jobs(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
    warnings: &mut Vec<HealthWarning>,
) -> Vec<JobHealth> {
    let Some(hub) = config.hub.as_ref() else {
        return Vec::new();
    };
    let mut jobs = Vec::with_capacity(hub.jobs.len());
    for (name, job) in &hub.jobs {
        let latest = match runtime {
            None => None,
            Some(runtime) => match runtime
                .operations()
                .latest_for(HUB_JOB_OPERATION_KIND, &job_resource(name))
            {
                Ok(operation) => operation,
                Err(error) => {
                    push_warning(
                        warnings,
                        format!("job:{name}"),
                        format!(
                            "cannot read job status: {}",
                            bounded_error(&error.to_string(), MAX_ERROR_CHARS)
                        ),
                    );
                    None
                }
            },
        };

        let (status, finished_at, error) = match latest {
            Some(operation) => (
                operation_status_label(operation.status),
                operation.finished_at,
                operation
                    .error
                    .as_deref()
                    .map(|error| bounded_error(error, MAX_ERROR_CHARS))
                    .filter(|error| !error.is_empty()),
            ),
            None => ("never run", None, None),
        };
        let finished =
            finished_at.map(|timestamp| timestamp.to_rfc3339_opts(SecondsFormat::Secs, true));
        let age_s = finished_at.map(|timestamp| (now - timestamp).num_seconds().max(0));
        let stale =
            job.schedule == HubSchedule::Daily && age_s.is_none_or(|age| age > STALE_AFTER_S);
        if status == "failed" {
            let message = match &error {
                Some(error) if !error.is_empty() => format!("job failed: {error}"),
                _ => "job failed".to_owned(),
            };
            push_warning(warnings, format!("job:{name}"), message);
        }
        jobs.push(JobHealth {
            name: name.clone(),
            schedule: match job.schedule {
                HubSchedule::Daily => "daily".to_owned(),
                HubSchedule::Manual => "manual".to_owned(),
            },
            status: status.to_owned(),
            finished,
            age_s,
            stale,
            error,
            stale_after_s: STALE_AFTER_S,
        });
    }
    jobs
}

fn operation_status_label(status: OperationStatus) -> &'static str {
    match status {
        OperationStatus::Queued => "queued",
        OperationStatus::Running => "running",
        OperationStatus::Succeeded => "ok",
        OperationStatus::Failed => "failed",
        OperationStatus::Interrupted => "interrupted",
        OperationStatus::Cancelled => "cancelled",
    }
}

// ---------------------------------------------------------------------------
// Service probes (internal peers + configured apps)
// ---------------------------------------------------------------------------

/// Slugifies an app/tool name like the legacy Hub (non-alphanumeric runs
/// folded to `-`, trimmed).
fn app_icon_slug(name: &str) -> String {
    name.trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Returns the built-in logo path for a known tool name, or an empty string.
pub fn default_app_icon(name: &str) -> String {
    let slug = app_icon_slug(name);
    let logo = match slug.as_str() {
        "specs" | "spec" | "spec-butler" | "specbutler" | "3gpp-spec-butler" => {
            "logos/spec-butler.svg"
        }
        "scas" | "scas-browser" | "scasbrowser" => "logos/scas-browser.svg",
        "sa3" | "sa3-doc-manager" | "sa3-document-manager" | "sa3documentmanager" => {
            "logos/sa3-doc-manager.svg"
        }
        "stats" | "3gpp-stats" | "statistics" | "statistics-tools" => "logos/stats.svg",
        "mirko" | "meetings" | "supervisor" | "mirko-supervisor" | "meetings-supervisor" => {
            "logos/meetings.svg"
        }
        "analytics" | "analytics-panel" => "logos/analytics.svg",
        "ais-report" | "aisreport" | "ais" => "logos/ais-report.svg",
        "mail" | "shared-mail" | "hub-mail" => "logos/mail.svg",
        "health" | "hub-health" => "logos/health.svg",
        "activity" | "actions" | "changes" => "logos/activity.svg",
        "hub" | "3gpp-hub" | "3gpphub" => "logos/hub.svg",
        _ => "",
    };
    logo.to_owned()
}

/// Explicit configured icon wins; otherwise falls back to the built-in logo
/// for known tool names (mirrors legacy `resolve_app_icon`).
pub fn resolve_app_icon(name: &str, icon: &str) -> String {
    let icon = icon.trim();
    if icon.is_empty() {
        default_app_icon(name)
    } else {
        icon.to_owned()
    }
}

/// Service row plus the configured peer source key (for inventory role
/// matching) when it came from `[hub.peers]`.
struct CollectedService {
    peer_key: Option<String>,
    service: ServiceHealth,
}

fn collect_services(config: &Config, warnings: &mut Vec<HealthWarning>) -> Vec<CollectedService> {
    let Some(hub) = config.hub.as_ref() else {
        return Vec::new();
    };
    let mut services = Vec::new();
    let mut seen_names = BTreeSet::new();

    for (peer_key, socket) in &hub.peers {
        if peer_key.eq_ignore_ascii_case("hub") {
            continue;
        }
        let service = probe_peer_service(peer_key, socket, warnings);
        seen_names.insert(peer_key.trim().to_ascii_lowercase());
        seen_names.insert(service.name.trim().to_ascii_lowercase());
        services.push(CollectedService {
            peer_key: Some(peer_key.clone()),
            service,
        });
    }

    for app in &hub.apps {
        let key = app.name.trim().to_ascii_lowercase();
        if !key.is_empty() && seen_names.contains(&key) {
            continue;
        }
        let service = probe_app_service(app, warnings);
        if !key.is_empty() {
            seen_names.insert(key);
        }
        seen_names.insert(service.name.trim().to_ascii_lowercase());
        services.push(CollectedService {
            peer_key: None,
            service,
        });
    }
    services
}

fn probe_peer_service(
    peer_key: &str,
    socket: &Path,
    warnings: &mut Vec<HealthWarning>,
) -> ServiceHealth {
    let started = Instant::now();
    let result = internal_http::request_unix(
        socket,
        "GET",
        "/internal/v1/status",
        None,
        None,
        PROBE_TIMEOUT,
        MAX_MANIFEST_BYTES,
    );
    let latency_ms = latency_ms(started.elapsed());
    let mut service = ServiceHealth {
        name: peer_key.to_owned(),
        url: String::new(),
        description: format!("Glue role peer {peer_key}"),
        category: "Glue role".to_owned(),
        icon: default_app_icon(peer_key),
        health_url: None,
        status_url: None,
        ok: Some(false),
        status_code: None,
        latency_ms: Some(latency_ms),
        error: None,
        manifest: None,
        manifest_error: None,
    };

    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let error = bounded_error(&error, MAX_ERROR_CHARS);
            service.error = Some(error.clone());
            push_warning(
                warnings,
                format!("service:{peer_key}"),
                format!("status check failed: {error}"),
            );
            return service;
        }
    };
    service.status_code = Some(response.status);
    if response.status != 200 {
        let error = format!("HTTP {}", response.status);
        service.error = Some(error.clone());
        push_warning(
            warnings,
            format!("service:{peer_key}"),
            format!("status check failed: {error}"),
        );
        return service;
    }

    match parse_manifest_body(&response.body) {
        Ok(manifest) => {
            if !manifest.name.trim().is_empty() {
                service.name = manifest.name.clone();
            }
            if let Some(role) = manifest
                .role
                .as_deref()
                .filter(|role| !role.trim().is_empty())
            {
                service.description = format!("Glue role {role} (internal peer {peer_key})");
            }
            service.ok = Some(manifest.health_ok != Some(false));
            if manifest.health_ok == Some(false) {
                let detail = manifest
                    .health_detail
                    .as_deref()
                    .map(|detail| sanitize_line(detail, MAX_ERROR_CHARS))
                    .filter(|detail| !detail.is_empty())
                    .unwrap_or_else(|| "manifest reports unhealthy".to_owned());
                service.error = Some(detail.clone());
                push_warning(
                    warnings,
                    format!("service:{peer_key}"),
                    format!("manifest reports unhealthy: {detail}"),
                );
            }
            service.manifest = Some(manifest);
        }
        Err(error) => {
            let error = bounded_error(&error, MAX_ERROR_CHARS);
            service.error = Some(error.clone());
            service.manifest_error = Some(error.clone());
            push_warning(
                warnings,
                format!("manifest:{peer_key}"),
                format!("status manifest unavailable: {error}"),
            );
        }
    }
    service
}

fn probe_app_service(app: &HubApp, warnings: &mut Vec<HealthWarning>) -> ServiceHealth {
    let mut service = ServiceHealth {
        name: app.name.clone(),
        url: app.url.clone(),
        description: app.description.clone(),
        category: app.category.clone(),
        icon: resolve_app_icon(&app.name, &app.icon),
        health_url: app.health_url.clone(),
        status_url: app.status_url.clone(),
        ..ServiceHealth::default()
    };

    if let Some(health_url) = app.health_url.as_deref() {
        if is_http_url(health_url) {
            let outcome = probe_http_health(health_url, PROBE_TIMEOUT);
            service.status_code = outcome.status_code;
            service.latency_ms = Some(outcome.latency_ms);
            service.ok = Some(outcome.ok);
            service.error = outcome.error.clone();
            if !outcome.ok {
                let detail = outcome
                    .error
                    .or_else(|| outcome.status_code.map(|code| format!("HTTP {code}")))
                    .unwrap_or_else(|| "no response".to_owned());
                push_warning(
                    warnings,
                    format!("service:{}", app.name),
                    format!("health check failed: {detail}"),
                );
            }
        }
    }

    if let Some(status_url) = app.status_url.as_deref() {
        if is_http_url(status_url) {
            match fetch_http_manifest(status_url, PROBE_TIMEOUT)
                .and_then(|body| parse_manifest_body(&body))
            {
                Ok(manifest) => {
                    if manifest.health_ok == Some(false) {
                        let detail = manifest
                            .health_detail
                            .as_deref()
                            .map(|detail| sanitize_line(detail, MAX_ERROR_CHARS))
                            .filter(|detail| !detail.is_empty())
                            .unwrap_or_else(|| "manifest reports unhealthy".to_owned());
                        service.ok = Some(false);
                        service.error = Some(detail.clone());
                        push_warning(
                            warnings,
                            format!("service:{}", app.name),
                            format!("manifest reports unhealthy: {detail}"),
                        );
                    }
                    service.manifest = Some(manifest);
                }
                Err(error) => {
                    let error = bounded_error(&error, MAX_ERROR_CHARS);
                    service.manifest_error = Some(error.clone());
                    push_warning(
                        warnings,
                        format!("manifest:{}", app.name),
                        format!("status manifest unavailable: {error}"),
                    );
                }
            }
        }
    }
    service
}

struct HttpHealthOutcome {
    ok: bool,
    status_code: Option<u16>,
    latency_ms: f64,
    error: Option<String>,
}

fn probe_http_health(url: &str, timeout: Duration) -> HttpHealthOutcome {
    let started = Instant::now();
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_connect(timeout)
        .build();
    let result = agent.get(url).call();
    let latency_ms = latency_ms(started.elapsed());
    match result {
        Ok(response) => {
            let code = response.status();
            let mut abandoned = Vec::with_capacity(MAX_HEALTH_RESPONSE_BYTES);
            let read_result = response
                .into_reader()
                .take(MAX_HEALTH_RESPONSE_BYTES as u64)
                .read_to_end(&mut abandoned);
            let healthy = (200..400).contains(&code);
            if healthy {
                match read_result {
                    Ok(_) => HttpHealthOutcome {
                        ok: true,
                        status_code: Some(code),
                        latency_ms,
                        error: None,
                    },
                    Err(error) => HttpHealthOutcome {
                        ok: false,
                        status_code: Some(code),
                        latency_ms,
                        error: Some(bounded_error(
                            &format!("read health response: {error}"),
                            MAX_ERROR_CHARS,
                        )),
                    },
                }
            } else {
                HttpHealthOutcome {
                    ok: false,
                    status_code: Some(code),
                    latency_ms,
                    error: Some(format!("HTTP {code}")),
                }
            }
        }
        Err(ureq::Error::Status(code, response)) => {
            let mut body = Vec::new();
            let _ = response
                .into_reader()
                .take(MAX_HEALTH_RESPONSE_BYTES as u64)
                .read_to_end(&mut body);
            let text = String::from_utf8_lossy(&body);
            let line = sanitize_line(&text, MAX_ERROR_CHARS);
            let error = if line.is_empty() {
                format!("HTTP {code}")
            } else {
                truncate_chars(&format!("HTTP {code}: {line}"), MAX_ERROR_CHARS)
            };
            HttpHealthOutcome {
                ok: false,
                status_code: Some(code),
                latency_ms,
                error: Some(error),
            }
        }
        Err(ureq::Error::Transport(transport)) => HttpHealthOutcome {
            ok: false,
            status_code: None,
            latency_ms,
            error: Some(transport_error(&transport)),
        },
    }
}

fn fetch_http_manifest(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_connect(timeout)
        .build();
    match agent.get(url).call() {
        Ok(response) => {
            let code = response.status();
            if !(200..300).contains(&code) {
                return Err(format!("HTTP {code}"));
            }
            let limit = MAX_MANIFEST_BYTES.saturating_add(1);
            let mut body = Vec::new();
            response
                .into_reader()
                .take(limit as u64)
                .read_to_end(&mut body)
                .map_err(|error| {
                    bounded_error(&format!("read status manifest: {error}"), MAX_ERROR_CHARS)
                })?;
            if body.len() > MAX_MANIFEST_BYTES {
                return Err(format!(
                    "status manifest exceeds {} bytes",
                    MAX_MANIFEST_BYTES
                ));
            }
            Ok(body)
        }
        Err(ureq::Error::Status(code, _response)) => Err(format!("HTTP {code}")),
        Err(ureq::Error::Transport(transport)) => Err(transport_error(&transport)),
    }
}

fn is_http_url(value: &str) -> bool {
    let trimmed = value.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let supported = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    supported && !authority.is_empty()
}

fn transport_error(transport: &ureq::Transport) -> String {
    let kind = transport.kind().to_string();
    let error = match transport.message() {
        Some(message) => format!("{kind}: {}", bounded_error(message, MAX_ERROR_CHARS)),
        None => kind,
    };
    bounded_error(&error, MAX_ERROR_CHARS)
}

fn latency_ms(duration: Duration) -> f64 {
    let millis = duration.as_secs_f64() * 1000.0;
    (millis * 10.0).round() / 10.0
}

// ---------------------------------------------------------------------------
// Inventory summary
// ---------------------------------------------------------------------------

fn build_inventory(
    services: &[CollectedService],
    jobs: &[JobHealth],
    warnings: &[HealthWarning],
) -> InventorySummary {
    let mut counts_by_peer = BTreeMap::new();
    for entry in services {
        let service = &entry.service;
        let Some(manifest) = &service.manifest else {
            continue;
        };
        if manifest.counts.is_empty() {
            continue;
        }
        let key = if manifest.name.trim().is_empty() {
            service.name.clone()
        } else {
            manifest.name.clone()
        };
        counts_by_peer.insert(key, manifest.counts.clone());
    }

    let specs = find_manifest(services, "specs", &["spec"]);
    let scas = find_manifest(services, "scas", &["scas"]);
    let stats = find_manifest(services, "stats", &["stats"]);
    let sa3 = find_manifest(services, "sa3", &["sa3"]);

    let count = |manifest: Option<&HubManifestSummary>, key: &str| -> u64 {
        manifest
            .and_then(|manifest| manifest.counts.get(key))
            .copied()
            .unwrap_or(0)
    };
    let count_usize = |value: usize| -> u64 { u64::try_from(value).unwrap_or(u64::MAX) };

    let summary = vec![
        InventoryCount {
            label: "Spec PDFs".to_owned(),
            value: count(specs, "pdfs"),
        },
        InventoryCount {
            label: "DOCX fallbacks".to_owned(),
            value: count(specs, "docx"),
        },
        InventoryCount {
            label: "Unique specs".to_owned(),
            value: count(specs, "specs"),
        },
        InventoryCount {
            label: "SCAS docs".to_owned(),
            value: count(scas, "documents"),
        },
        InventoryCount {
            label: "SCAS tests".to_owned(),
            value: count(scas, "tests"),
        },
        InventoryCount {
            label: "Stats meetings".to_owned(),
            value: count(stats, "meetings"),
        },
        InventoryCount {
            label: "SA3 indexes".to_owned(),
            value: count(sa3, "indexes"),
        },
        InventoryCount {
            label: "Services".to_owned(),
            value: count_usize(services.len()),
        },
        InventoryCount {
            label: "Jobs failing".to_owned(),
            value: count_usize(jobs.iter().filter(|job| job.status == "failed").count()),
        },
        InventoryCount {
            label: "Stale jobs".to_owned(),
            value: count_usize(jobs.iter().filter(|job| job.stale).count()),
        },
        InventoryCount {
            label: "Warnings".to_owned(),
            value: count_usize(warnings.len()),
        },
    ];

    InventorySummary {
        summary,
        counts_by_peer,
        warnings: warnings.to_vec(),
    }
}

fn find_manifest<'a>(
    services: &'a [CollectedService],
    role: &str,
    name_needles: &[&str],
) -> Option<&'a HubManifestSummary> {
    // 1. Explicit manifest role match.
    for entry in services {
        if entry
            .service
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.role.as_deref())
            .is_some_and(|manifest_role| manifest_role.eq_ignore_ascii_case(role))
        {
            return entry.service.manifest.as_ref();
        }
    }
    // 2. Configured peer source key match (e.g. `peers.specs`).
    let role_lower = role.to_ascii_lowercase();
    for entry in services {
        let Some(manifest) = entry.service.manifest.as_ref() else {
            continue;
        };
        if entry.peer_key.as_deref().is_some_and(|peer_key| {
            let key = peer_key.to_ascii_lowercase();
            key == role_lower || key.contains(&role_lower)
        }) {
            return Some(manifest);
        }
    }
    // 3. Service/manifest name fallback (`Spec Butler`, `3GPP Stats`, ...).
    for entry in services {
        let Some(manifest) = entry.service.manifest.as_ref() else {
            continue;
        };
        let name = if manifest.name.trim().is_empty() {
            entry.service.name.as_str()
        } else {
            manifest.name.as_str()
        };
        let lower = name.to_ascii_lowercase();
        if lower == role_lower
            || lower.contains(&role_lower)
            || name_needles
                .iter()
                .any(|needle| lower.contains(&needle.to_ascii_lowercase()))
        {
            return Some(manifest);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Aggregate status manifest
// ---------------------------------------------------------------------------

/// Builds the Hub's aggregate status manifest for `/api/status` and
/// `/internal/v1/status`.
///
/// Config-derived counts are always reported (zero without a `[hub]` section);
/// database-derived counts (`operations`, `events`, latest daily flags) are
/// zero when `runtime` is absent or a read-only query fails.
pub fn hub_status_manifest(config: &Config, runtime: Option<&HubRuntime>) -> StatusManifest {
    let hub = config.hub.as_ref();
    let jobs = hub.map(|hub| hub.jobs.len()).unwrap_or(0);
    let actions = hub.map(|hub| hub.actions.len()).unwrap_or(0);
    let daily_jobs = hub
        .map(|hub| {
            hub.jobs
                .values()
                .filter(|job| job.schedule == HubSchedule::Daily)
                .count()
        })
        .unwrap_or(0);
    let peers = hub.map(|hub| hub.peers.len()).unwrap_or(0);

    let (operations, events) = match runtime {
        Some(runtime) => (
            count_table(runtime, "operations"),
            count_table(runtime, "hub_events"),
        ),
        None => (0, 0),
    };
    let report = runtime.and_then(|runtime| last_daily_report(runtime).ok().flatten());
    let daily_failed = report.as_ref().is_some_and(|report| !report.report_ok());
    let daily_notified = report.as_ref().is_some_and(|report| report.notified);
    let updated_at = report.as_ref().map(|report| report.ran_at.clone());

    let to_u64 = |value: usize| -> u64 { u64::try_from(value).unwrap_or(u64::MAX) };
    let mut counts = BTreeMap::new();
    counts.insert("jobs".to_owned(), to_u64(jobs));
    counts.insert("actions".to_owned(), to_u64(actions));
    counts.insert("daily_jobs".to_owned(), to_u64(daily_jobs));
    counts.insert("peers".to_owned(), to_u64(peers));
    counts.insert("operations".to_owned(), operations);
    counts.insert("events".to_owned(), events);
    counts.insert("daily_failed".to_owned(), u64::from(daily_failed));
    counts.insert("daily_notified".to_owned(), u64::from(daily_notified));

    let (ok, detail) = match runtime {
        Some(_) => (true, "Hub runtime is healthy".to_owned()),
        None => (false, "Hub runtime is unavailable".to_owned()),
    };
    StatusManifest {
        name: "Glue Hub".to_owned(),
        role: Role::Hub.as_str().to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        health: ManifestHealth { ok, detail },
        data: ManifestData { updated_at, counts },
        capabilities: HUB_STATUS_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_owned())
            .collect(),
        links: ManifestLinks {
            home: "/".to_owned(),
            health: "/healthz".to_owned(),
            status: "/api/status".to_owned(),
        },
    }
}

const HUB_STATUS_CAPABILITIES: &[&str] = &[
    "overview",
    "activity",
    "health",
    "daily_digest",
    "actions",
    "events",
    "analytics",
    "ais_report",
    "meetings_admin",
    "mail_admin",
];

fn count_table(runtime: &HubRuntime, table: &str) -> u64 {
    let sql = match table {
        "operations" => "SELECT COUNT(*) FROM operations",
        "hub_events" => "SELECT COUNT(*) FROM hub_events",
        _ => return 0,
    };
    let Ok(conn) = db::open_read_only(runtime.db_path()) else {
        return 0;
    };
    match conn.query_row(sql, [], |row| row.get::<_, i64>(0)) {
        Ok(count) => u64::try_from(count).unwrap_or(0),
        Err(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// Bounded text helpers
// ---------------------------------------------------------------------------

fn push_warning(warnings: &mut Vec<HealthWarning>, source: String, message: String) {
    warnings.push(HealthWarning {
        source: truncate_chars(source.trim(), MAX_ERROR_CHARS),
        message: truncate_chars(message.trim(), MAX_WARNING_CHARS),
    });
}

fn bounded_error(raw: &str, max_chars: usize) -> String {
    let line = sanitize_line(raw, max_chars);
    if line.is_empty() {
        "unknown error".to_owned()
    } else {
        line
    }
}

fn sanitize_line(raw: &str, max_chars: usize) -> String {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cleaned: String = first
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    truncate_chars(cleaned.trim(), max_chars)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    value.chars().take(max_chars).collect()
}
