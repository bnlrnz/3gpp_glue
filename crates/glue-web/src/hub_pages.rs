//! Hub landing and health page view models.
//!
//! These owned, Askama-friendly structs adapt the read models from
//! [`crate::hub_health`] and [`crate::hub_daily`] for server-side rendering:
//!
//! * the landing page view combines the service status strip, warnings,
//!   active meeting windows, last daily state, tools grid, inventory and the
//!   latest Stats run;
//! * the health page view renders service probes, attached manifests, job
//!   freshness and inventory counts with a meta-refresh auto-reload.
//!
//! All probes are bounded and blocking; async handlers call the builders via
//! `spawn_blocking`. Configured and probed text is passed through unchanged
//! and escaped by Askama in the templates. Links are restricted to
//! `http://`/`https://` or a single-slash root-relative path.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use glue_core::config::{Config, HubApp};
use serde_json::Value;

use crate::hub::HubRuntime;
use crate::hub_daily::{daily_jobs, last_daily_report};
use crate::hub_health::{
    collect_snapshot, resolve_app_icon, HealthWarning, InventoryCount, JobHealth, ServiceHealth,
};
use crate::hub_notify::error_summary;
use crate::internal_http;

/// Health page auto-refresh interval in seconds (also rendered as meta refresh).
pub const HEALTH_AUTO_REFRESH_SECONDS: u32 = 30;

/// Timeout for the optional Stats status request on the landing page.
const ANALYTICS_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum response size accepted from the Stats status endpoint.
const MAX_ANALYTICS_BYTES: usize = 256 * 1024;

/// Built-in Hub links always appended to the tools grid (unless an app uses
/// the same URL already).
const BUILTIN_TOOLS: &[(&str, &str, &str, &str)] = &[
    (
        "Health",
        "/health",
        "Service status, module manifests, job freshness and inventory.",
        "logos/health.svg",
    ),
    (
        "Activity",
        "/activity",
        "Unified operations, Run controls and the change feed.",
        "logos/activity.svg",
    ),
    (
        "Analytics",
        "/analytics",
        "Cached analytics runs and generated artifacts.",
        "logos/analytics.svg",
    ),
    (
        "AIS report",
        "/ais-report",
        "AIS refinements and generated report view.",
        "logos/ais-report.svg",
    ),
    (
        "Meetings",
        "/meetings",
        "Mirko session administration and sharing.",
        "logos/meetings.svg",
    ),
    (
        "Mail",
        "/mail",
        "Shared mail sources, ingestion and storage.",
        "logos/mail.svg",
    ),
];

/// One tool card in the Hub landing page tools grid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubToolCard {
    pub name: String,
    pub url: String,
    pub description: String,
    pub category: String,
    pub icon: String,
    pub external: bool,
    pub status_label: Option<String>,
    pub status_class: String,
}

/// One daily job result row on the landing page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DailyJobSummary {
    pub name: String,
    pub status: String,
    pub error: String,
    pub new_documents: Vec<String>,
}

/// Last daily run state rendered on the landing page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DailySummaryView {
    pub has_report: bool,
    pub ran_at: String,
    pub ran_at_display: String,
    pub status_summary: String,
    pub failed: bool,
    pub notified: bool,
    pub mail_error: String,
    pub results: Vec<DailyJobSummary>,
    pub daily_job_count: usize,
}

/// Latest Stats run snippet on the landing page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnalyticsSnippet {
    pub run_id: String,
    pub recipe: String,
    pub status: String,
    pub created_at: String,
    pub href: String,
}

/// Service row rendered on the Hub health page (and service status section).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthServiceRow {
    pub name: String,
    pub url: String,
    pub category: String,
    pub icon: String,
    pub status_text: String,
    pub status_class: String,
    pub ok: Option<bool>,
    pub status_code_text: String,
    pub latency_text: String,
    pub error: String,
    pub manifest_health_text: String,
    pub manifest_version: String,
    pub manifest_updated_at: String,
    pub counts_summary: String,
    pub capabilities_summary: String,
    pub manifest_error: String,
}

/// Job freshness row rendered on the Hub health page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthJobRow {
    pub name: String,
    pub schedule: String,
    pub status: String,
    pub finished: String,
    pub age_text: String,
    pub stale: bool,
    pub stale_label: String,
    pub error: String,
}

/// One per-peer inventory count summary row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerCountRow {
    pub peer: String,
    pub counts_summary: String,
}

/// Complete Hub landing page view model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubHomeView {
    pub services_ok: usize,
    pub services_failed: usize,
    pub services_no_url: usize,
    pub services: Vec<HealthServiceRow>,
    pub warnings: Vec<HealthWarning>,
    pub warnings_count: usize,
    pub active_meetings: Vec<String>,
    pub daily: DailySummaryView,
    pub tools: Vec<HubToolCard>,
    pub inventory_summary: Vec<InventoryCount>,
    pub inventory_warnings: Vec<HealthWarning>,
    pub latest_analytics: Option<AnalyticsSnippet>,
}

/// Complete Hub health page view model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubHealthView {
    pub services: Vec<HealthServiceRow>,
    pub services_ok: usize,
    pub services_failed: usize,
    pub services_no_url: usize,
    pub jobs: Vec<HealthJobRow>,
    pub jobs_failed: usize,
    pub jobs_stale: usize,
    pub warnings: Vec<HealthWarning>,
    pub warnings_count: usize,
    pub inventory_summary: Vec<InventoryCount>,
    pub peers_counts: Vec<PeerCountRow>,
    pub generated_at: String,
    pub generated_at_display: String,
    pub auto_refresh_seconds: u32,
}

/// Validates a configured display link and returns it when it is a safe href.
///
/// Accepted forms are absolute `http://`/`https://` URLs with a non-empty
/// authority and root-relative paths starting with a single `/`. Whitespace,
/// control characters, backslashes, protocol-relative `//...` paths and all
/// other schemes (including `javascript:` and `data:`) are rejected.
pub fn safe_href(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().any(|character| {
        character.is_control()
            || character.is_whitespace()
            || character == '\\'
            || matches!(character, '"' | '\'' | '<' | '>')
    }) {
        return None;
    }
    if trimmed.starts_with('/') {
        if trimmed.starts_with("//") {
            return None;
        }
        return Some(trimmed.to_owned());
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn is_external_href(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Formats a UTC timestamp for display as deterministic `YYYY-MM-DD HH:MM`.
///
/// Unparseable values are returned unchanged.
pub fn format_timestamp_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(trimmed) {
        return timestamp
            .with_timezone(&Utc)
            .format("%Y-%m-%d %H:%M")
            .to_string();
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
    {
        return naive.format("%Y-%m-%d %H:%M").to_string();
    }
    trimmed.to_owned()
}

/// Formats a job age in compact seconds/minutes/hours/days units.
pub fn format_age_seconds(age_s: Option<i64>) -> String {
    let Some(age) = age_s else {
        return "-".to_owned();
    };
    let age = age.max(0);
    if age < 60 {
        format!("{age} s")
    } else if age < 3600 {
        format!("{} m", age / 60)
    } else if age < 86_400 {
        format!("{:.1} h", age as f64 / 3600.0)
    } else {
        format!("{:.1} d", age as f64 / 86_400.0)
    }
}

fn format_counts(counts: &BTreeMap<String, u64>) -> String {
    counts
        .iter()
        .map(|(key, value)| format!("{key} {value}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn combine_warnings(health: &[HealthWarning], inventory: &[HealthWarning]) -> Vec<HealthWarning> {
    let mut combined: Vec<HealthWarning> = Vec::new();
    for warning in health.iter().chain(inventory.iter()) {
        if !combined.contains(warning) {
            combined.push(warning.clone());
        }
    }
    combined
}

/// Converts one probed service into its health page row.
pub fn health_service_row(service: &ServiceHealth) -> HealthServiceRow {
    let (status_text, status_class) = match service.ok {
        Some(true) => (
            service
                .status_code
                .map(|code| format!("ok {code}"))
                .unwrap_or_else(|| "ok".to_owned()),
            "pill-ok".to_owned(),
        ),
        Some(false) => (
            service
                .status_code
                .map(|code| format!("failed {code}"))
                .unwrap_or_else(|| "failed".to_owned()),
            "pill-danger".to_owned(),
        ),
        None => ("no URL".to_owned(), "pill-muted".to_owned()),
    };
    let (
        manifest_health_text,
        manifest_version,
        manifest_updated_at,
        counts_summary,
        capabilities_summary,
    ) = match &service.manifest {
        Some(manifest) => {
            let health_text = manifest
                .health_detail
                .clone()
                .or_else(|| match manifest.health_ok {
                    Some(true) => Some("ok".to_owned()),
                    Some(false) => Some("unhealthy".to_owned()),
                    None => None,
                })
                .unwrap_or_else(|| "no detail".to_owned());
            (
                health_text,
                manifest.version.clone().unwrap_or_default(),
                manifest.updated_at.clone().unwrap_or_default(),
                format_counts(&manifest.counts),
                manifest.capabilities.join(", "),
            )
        }
        None => (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
    };
    HealthServiceRow {
        name: service.name.clone(),
        url: safe_href(&service.url).unwrap_or_default(),
        category: service.category.clone(),
        icon: service.icon.clone(),
        status_text,
        status_class,
        ok: service.ok,
        status_code_text: service
            .status_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "-".to_owned()),
        latency_text: service
            .latency_ms
            .map(|latency| format!("{latency:.1} ms"))
            .unwrap_or_else(|| "-".to_owned()),
        error: service.error.clone().unwrap_or_default(),
        manifest_health_text,
        manifest_version,
        manifest_updated_at,
        counts_summary,
        capabilities_summary,
        manifest_error: service.manifest_error.clone().unwrap_or_default(),
    }
}

/// Converts one job freshness snapshot row into its health page row.
pub fn health_job_row(job: &JobHealth) -> HealthJobRow {
    HealthJobRow {
        name: job.name.clone(),
        schedule: job.schedule.clone(),
        status: job.status.clone(),
        finished: job.finished.clone().unwrap_or_default(),
        age_text: format_age_seconds(job.age_s),
        stale: job.stale,
        stale_label: if job.stale {
            "stale".to_owned()
        } else {
            String::new()
        },
        error: job.error.clone().unwrap_or_default(),
    }
}

/// Builds the last daily state view from Hub persisted state.
pub fn build_daily_summary(config: &Config, runtime: Option<&HubRuntime>) -> DailySummaryView {
    let daily_job_count = daily_jobs(config).len();
    let report = runtime.and_then(|runtime| last_daily_report(runtime).ok().flatten());
    let Some(report) = report else {
        return DailySummaryView {
            daily_job_count,
            ..DailySummaryView::default()
        };
    };

    let ok = report
        .results
        .iter()
        .filter(|result| result.status == "ok")
        .count();
    let failed_jobs = report
        .results
        .iter()
        .filter(|result| result.status == "failed")
        .count();
    let busy = report
        .results
        .iter()
        .filter(|result| result.status == "busy")
        .count();
    let results = report
        .results
        .iter()
        .map(|result| DailyJobSummary {
            name: result.name.clone(),
            status: result.status.clone(),
            error: result
                .error
                .as_deref()
                .map(error_summary)
                .unwrap_or_default(),
            new_documents: result.new_documents.clone(),
        })
        .collect();
    let failed = report.failed
        || report
            .results
            .iter()
            .any(|result| result.status == "failed");
    DailySummaryView {
        has_report: true,
        ran_at: report.ran_at.clone(),
        ran_at_display: format_timestamp_display(&report.ran_at),
        status_summary: format!("{ok} ok, {failed_jobs} failed, {busy} busy"),
        failed,
        notified: report.notified,
        mail_error: report.mail_error.clone().unwrap_or_default(),
        results,
        daily_job_count,
    }
}

fn fetch_latest_analytics(config: &Config) -> Option<AnalyticsSnippet> {
    let socket = config.hub.as_ref()?.peers.get("stats")?;
    let response = internal_http::request_unix(
        socket,
        "GET",
        "/internal/v1/stats/status",
        None,
        None,
        ANALYTICS_TIMEOUT,
        MAX_ANALYTICS_BYTES,
    )
    .ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let value: Value = serde_json::from_slice(&response.body).ok()?;
    let run = value.get("latest_run")?.as_object()?;
    let field = |key: &str| -> String {
        run.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let run_id = field("run_id");
    if run_id.is_empty() {
        return None;
    }
    Some(AnalyticsSnippet {
        run_id,
        recipe: field("recipe"),
        status: field("status"),
        created_at: field("created_at"),
        href: "/analytics".to_owned(),
    })
}

fn app_status_label(service: Option<&ServiceHealth>) -> (Option<String>, String) {
    match service.and_then(|service| service.ok) {
        Some(true) => (Some("ok".to_owned()), "pill-ok".to_owned()),
        Some(false) => (Some("failed".to_owned()), "pill-danger".to_owned()),
        None if service.is_some() => (Some("no URL".to_owned()), "pill-muted".to_owned()),
        None => (None, String::new()),
    }
}

fn build_tool_card(app: &HubApp, service: Option<&ServiceHealth>) -> HubToolCard {
    let safe_url = safe_href(&app.url).unwrap_or_default();
    let external = is_external_href(&safe_url);
    let (status_label, status_class) = app_status_label(service);
    HubToolCard {
        name: app.name.clone(),
        url: safe_url,
        description: app.description.clone(),
        category: app.category.clone(),
        icon: resolve_app_icon(&app.name, &app.icon),
        external,
        status_label,
        status_class,
    }
}

fn build_tools(config: &Config, services: &[ServiceHealth]) -> Vec<HubToolCard> {
    let apps = config
        .hub
        .as_ref()
        .map(|hub| hub.apps.as_slice())
        .unwrap_or(&[]);
    let mut cards = Vec::with_capacity(apps.len() + BUILTIN_TOOLS.len());
    let mut seen_urls: Vec<String> = Vec::new();
    for app in apps {
        let service = services
            .iter()
            .find(|service| service.name.trim().eq_ignore_ascii_case(app.name.trim()));
        let card = build_tool_card(app, service);
        if !card.url.is_empty() && !seen_urls.contains(&card.url) {
            seen_urls.push(card.url.clone());
        }
        cards.push(card);
    }
    for (name, url, description, icon) in BUILTIN_TOOLS {
        if seen_urls.iter().any(|seen| seen == url) {
            continue;
        }
        cards.push(HubToolCard {
            name: (*name).to_owned(),
            url: (*url).to_owned(),
            description: (*description).to_owned(),
            category: "Hub tool".to_owned(),
            icon: (*icon).to_owned(),
            external: false,
            status_label: None,
            status_class: String::new(),
        });
    }
    cards
}

/// Builds the landing page view at `now`.
///
/// Blocking peer/app probes run synchronously; async handlers should wrap this
/// in `spawn_blocking`. When `runtime` is absent the view still renders
/// config-derived tools, meeting windows and a zeroed inventory fallback.
pub fn build_home_view(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
) -> HubHomeView {
    let snapshot = collect_snapshot(config, runtime, now);
    let services: Vec<HealthServiceRow> = snapshot
        .health
        .services
        .iter()
        .map(health_service_row)
        .collect();
    let services_ok = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok == Some(true))
        .count();
    let services_failed = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok == Some(false))
        .count();
    let services_no_url = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok.is_none())
        .count();
    let warnings = combine_warnings(&snapshot.health.warnings, &snapshot.inventory.warnings);
    let warnings_count = warnings.len();

    // Meeting windows are evaluated with UTC as the local offset fallback
    // because this workspace builds chrono without host-local clock support;
    // offset-aware windows compare exact instants regardless.
    let active_meetings = config
        .hub
        .as_ref()
        .map(|hub| {
            hub.meeting_windows
                .iter()
                .filter(|window| window.is_active(now))
                .map(|window| window.label.clone())
                .collect()
        })
        .unwrap_or_default();

    let daily = build_daily_summary(config, runtime);
    let tools = build_tools(config, &snapshot.health.services);
    let latest_analytics = fetch_latest_analytics(config);
    HubHomeView {
        services_ok,
        services_failed,
        services_no_url,
        services,
        warnings_count,
        warnings,
        active_meetings,
        daily,
        tools,
        inventory_summary: snapshot.inventory.summary,
        inventory_warnings: snapshot.inventory.warnings,
        latest_analytics,
    }
}

/// Builds the health page view at `now`.
///
/// Blocking probes run synchronously; async handlers should wrap this in
/// `spawn_blocking`.
pub fn build_health_view(
    config: &Config,
    runtime: Option<&HubRuntime>,
    now: DateTime<Utc>,
) -> HubHealthView {
    let snapshot = collect_snapshot(config, runtime, now);
    let services: Vec<HealthServiceRow> = snapshot
        .health
        .services
        .iter()
        .map(health_service_row)
        .collect();
    let services_ok = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok == Some(true))
        .count();
    let services_failed = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok == Some(false))
        .count();
    let services_no_url = snapshot
        .health
        .services
        .iter()
        .filter(|service| service.ok.is_none())
        .count();
    let jobs: Vec<HealthJobRow> = snapshot.health.jobs.iter().map(health_job_row).collect();
    let jobs_failed = snapshot
        .health
        .jobs
        .iter()
        .filter(|job| job.status == "failed")
        .count();
    let jobs_stale = snapshot.health.jobs.iter().filter(|job| job.stale).count();
    let warnings = combine_warnings(&snapshot.health.warnings, &snapshot.inventory.warnings);
    let warnings_count = warnings.len();
    let peers_counts = snapshot
        .inventory
        .counts_by_peer
        .iter()
        .map(|(peer, counts)| PeerCountRow {
            peer: peer.clone(),
            counts_summary: format_counts(counts),
        })
        .collect();
    HubHealthView {
        services,
        services_ok,
        services_failed,
        services_no_url,
        jobs,
        jobs_failed,
        jobs_stale,
        warnings,
        warnings_count,
        inventory_summary: snapshot.inventory.summary,
        peers_counts,
        generated_at: snapshot.health.generated_at,
        generated_at_display: snapshot.health.generated_at_display,
        auto_refresh_seconds: HEALTH_AUTO_REFRESH_SECONDS,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use glue_core::config::Config;
    use glue_core::ops::OperationStatus;
    use rusqlite::params;

    use super::*;
    use crate::hub::HubRuntime;
    use crate::hub_actions::{job_resource, HUB_JOB_OPERATION_KIND};
    use crate::hub_daily::{DailyJobResult, DailyReport, DAILY_REPORT_META_KEY};

    fn hub_config(root: &std::path::Path, extra: &str) -> Config {
        fs::create_dir_all(root).expect("create root");
        let secret = root.join("operator.token");
        fs::write(&secret, "unit-test-token\n").expect("write operator secret");
        let state = root.join("state");
        let public = root.join("run/public.sock");
        let internal = root.join("run/internal.sock");
        let toml = format!(
            r#"role = "hub"
state_dir = "{}"
public_listener = "{}"
internal_listener = "{}"

[auth]
operator_credential = {{ file = "{}" }}
{extra}
"#,
            state.display(),
            public.display(),
            internal.display(),
            secret.display()
        );
        Config::from_toml_str(&toml).expect("valid hub config")
    }

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    #[test]
    fn safe_href_accepts_http_https_and_root_relative_only() {
        assert_eq!(
            safe_href("https://example.test/app"),
            Some("https://example.test/app".to_owned())
        );
        assert_eq!(
            safe_href("HTTP://example.test"),
            Some("HTTP://example.test".to_owned())
        );
        assert_eq!(safe_href("/health"), Some("/health".to_owned()));
        assert_eq!(
            safe_href("/apps/butler?x=1#top"),
            Some("/apps/butler?x=1#top".to_owned())
        );
        assert_eq!(safe_href("  /health  "), Some("/health".to_owned()));

        assert_eq!(safe_href(""), None);
        assert_eq!(safe_href("javascript:alert(1)"), None);
        assert_eq!(safe_href("data:text/html,hi"), None);
        assert_eq!(safe_href("//evil.example/app"), None);
        assert_eq!(safe_href("ftp://example.test/file"), None);
        assert_eq!(safe_href("relative/path"), None);
        assert_eq!(safe_href("https://"), None);
        assert_eq!(safe_href("http:///path"), None);
        assert_eq!(safe_href("/bad\npath"), None);
        assert_eq!(safe_href("/bad\\path"), None);
        assert_eq!(safe_href("/bad\"path"), None);
    }

    #[test]
    fn helpers_format_timestamps_ages_and_dedupe_warnings() {
        assert_eq!(
            format_timestamp_display("2026-12-23T12:00:00Z"),
            "2026-12-23 12:00"
        );
        assert_eq!(
            format_timestamp_display("2026-12-23T14:00:00+02:00"),
            "2026-12-23 12:00"
        );
        assert_eq!(format_timestamp_display("not a time"), "not a time");
        assert_eq!(format_timestamp_display(""), "");
        assert_eq!(format_age_seconds(None), "-");
        assert_eq!(format_age_seconds(Some(42)), "42 s");
        assert_eq!(format_age_seconds(Some(120)), "2 m");
        assert_eq!(format_age_seconds(Some(7200)), "2.0 h");
        assert_eq!(format_age_seconds(Some(172_800)), "2.0 d");

        let warning = HealthWarning {
            source: "service:Bad".to_owned(),
            message: "boom".to_owned(),
        };
        let inventory_warning = HealthWarning {
            source: "inventory".to_owned(),
            message: "low".to_owned(),
        };
        let combined = combine_warnings(
            std::slice::from_ref(&warning),
            &[warning.clone(), inventory_warning.clone()],
        );
        assert_eq!(combined, vec![warning, inventory_warning]);
    }

    #[test]
    fn home_view_selects_active_meeting_windows_in_config_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = hub_config(
            dir.path(),
            r#"
[[hub.meeting_windows]]
label = "Past"
start = "2000-01-01T00:00:00+00:00"
end = "2000-01-02T00:00:00+00:00"

[[hub.meeting_windows]]
label = "Active B"
start = "2026-12-22T00:00:00+00:00"
end = "2026-12-24T00:00:00+00:00"

[[hub.meeting_windows]]
label = "Future"
start = "2030-01-01T00:00:00+00:00"
end = "2030-01-02T00:00:00+00:00"

[[hub.meeting_windows]]
label = "Active A"
start = "2026-12-23T00:00:00+00:00"
end = "2026-12-23T23:00:00+00:00"
"#,
        );
        let view = build_home_view(&config, None, at("2026-12-23T12:00:00Z"));
        assert_eq!(view.active_meetings, vec!["Active B", "Active A"]);
        assert!(view.services.is_empty());
        assert_eq!(view.services_ok, 0);
        assert_eq!(view.services_failed, 0);
        assert_eq!(view.services_no_url, 0);
        assert_eq!(view.daily.daily_job_count, 0);
        assert!(!view.daily.has_report);
        assert!(view.latest_analytics.is_none());
        assert!(!view.tools.is_empty());
        assert!(view.tools.iter().any(|card| card.url == "/health"));
    }

    #[test]
    fn home_view_daily_summary_reads_latest_report_and_handles_missing_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = hub_config(
            dir.path(),
            r#"
[hub.jobs.refresh]
type = "command"
schedule = "daily"
command = ["true"]

[hub.jobs.manual]
type = "command"
command = ["true"]
"#,
        );
        let runtime = HubRuntime::open(
            &config.state_dir,
            config
                .hub
                .as_ref()
                .map(|hub| hub.peers.clone())
                .unwrap_or_default(),
        )
        .expect("runtime");
        assert_eq!(build_daily_summary(&config, None).daily_job_count, 1);
        let missing = build_daily_summary(&config, Some(&runtime));
        assert!(!missing.has_report);
        assert_eq!(missing.daily_job_count, 1);

        let report = DailyReport {
            ran_at: "2026-12-23T12:00:00Z".to_owned(),
            results: vec![
                DailyJobResult {
                    name: "refresh".to_owned(),
                    status: "ok".to_owned(),
                    started: None,
                    finished: None,
                    duration_s: Some(0.1),
                    output: String::new(),
                    error: None,
                    new_documents: vec!["33511-k00".to_owned()],
                },
                DailyJobResult {
                    name: "other".to_owned(),
                    status: "failed".to_owned(),
                    started: None,
                    finished: None,
                    duration_s: Some(0.2),
                    output: String::new(),
                    error: Some("first line\nlast line".to_owned()),
                    new_documents: Vec::new(),
                },
            ],
            notified: true,
            failed: true,
            subject: Some("daily run failed".to_owned()),
            mail_error: Some("smtp down".to_owned()),
            events: Vec::new(),
            pull_errors: Vec::new(),
            event_cursor: 0,
        };
        let encoded = serde_json::to_string(&report).expect("encode report");
        let conn = rusqlite::Connection::open(runtime.db_path()).expect("open db");
        conn.execute(
            "INSERT INTO hub_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![DAILY_REPORT_META_KEY, encoded, "2026-12-23T12:00:00Z"],
        )
        .expect("store report");
        drop(conn);

        let summary = build_daily_summary(&config, Some(&runtime));
        assert!(summary.has_report);
        assert_eq!(summary.ran_at, "2026-12-23T12:00:00Z");
        assert_eq!(summary.ran_at_display, "2026-12-23 12:00");
        assert_eq!(summary.status_summary, "1 ok, 1 failed, 0 busy");
        assert!(summary.failed);
        assert!(summary.notified);
        assert_eq!(summary.mail_error, "smtp down");
        assert_eq!(summary.results.len(), 2);
        assert_eq!(summary.results[0].name, "refresh");
        assert_eq!(summary.results[0].new_documents, vec!["33511-k00"]);
        assert_eq!(summary.results[1].error, "first line last line");
    }

    #[test]
    fn health_job_row_and_service_row_map_status_and_manifest_fields() {
        let service = ServiceHealth {
            name: "Butler".to_owned(),
            url: "https://butler.example".to_owned(),
            category: "Specs".to_owned(),
            icon: "logos/spec.svg".to_owned(),
            ok: Some(true),
            status_code: Some(200),
            latency_ms: Some(12.5),
            manifest: Some(crate::hub_health::HubManifestSummary {
                name: "Butler".to_owned(),
                version: Some("0.1.0".to_owned()),
                health_ok: Some(true),
                health_detail: Some("Index healthy".to_owned()),
                updated_at: Some("2026-01-01T00:00:00Z".to_owned()),
                counts: BTreeMap::from([("pdfs".to_owned(), 3)]),
                capabilities: vec!["search".to_owned(), "status".to_owned()],
                ..crate::hub_health::HubManifestSummary::default()
            }),
            ..ServiceHealth::default()
        };
        let row = health_service_row(&service);
        assert_eq!(row.status_text, "ok 200");
        assert_eq!(row.status_class, "pill-ok");
        assert_eq!(row.status_code_text, "200");
        assert_eq!(row.latency_text, "12.5 ms");
        assert_eq!(row.manifest_health_text, "Index healthy");
        assert_eq!(row.manifest_version, "0.1.0");
        assert_eq!(row.manifest_updated_at, "2026-01-01T00:00:00Z");
        assert_eq!(row.counts_summary, "pdfs 3");
        assert_eq!(row.capabilities_summary, "search, status");

        let no_url = ServiceHealth {
            name: "Offline".to_owned(),
            ok: None,
            ..ServiceHealth::default()
        };
        let row = health_service_row(&no_url);
        assert_eq!(row.status_text, "no URL");
        assert_eq!(row.status_class, "pill-muted");
        assert_eq!(row.latency_text, "-");
        assert_eq!(row.status_code_text, "-");

        let job = JobHealth {
            name: "daily".to_owned(),
            schedule: "daily".to_owned(),
            status: "failed".to_owned(),
            finished: Some("2026-12-23T10:00:00Z".to_owned()),
            age_s: Some(7200),
            stale: true,
            error: Some("boom".to_owned()),
            stale_after_s: 36 * 3600,
        };
        let row = health_job_row(&job);
        assert_eq!(row.age_text, "2.0 h");
        assert!(row.stale);
        assert_eq!(row.stale_label, "stale");
        assert_eq!(row.error, "boom");
    }

    #[test]
    fn tools_grid_filters_unsafe_urls_and_skips_duplicate_builtin_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = hub_config(
            dir.path(),
            r#"
[[hub.apps]]
name = "Root Health"
url = "/health"
description = "Custom health"

[[hub.apps]]
name = "Unsafe"
url = "/safe-placeholder"
description = "Bad link"
"#,
        );
        let apps = &mut config.hub.as_mut().expect("hub config").apps;
        apps[1].url = "javascript:alert(1)".to_owned();
        let view = build_home_view(&config, None, at("2026-12-23T12:00:00Z"));
        let root_health = view
            .tools
            .iter()
            .find(|card| card.name == "Root Health")
            .expect("configured app");
        assert_eq!(root_health.url, "/health");
        assert!(!root_health.external);
        let unsafe_card = view
            .tools
            .iter()
            .find(|card| card.name == "Unsafe")
            .expect("unsafe app still listed without link");
        assert!(unsafe_card.url.is_empty());
        assert_eq!(
            view.tools
                .iter()
                .filter(|card| card.url == "/health")
                .count(),
            1
        );
        assert!(view.tools.iter().any(|card| card.name == "Analytics"));
        for (name, icon) in [
            ("Specs", "logos/spec-butler.svg"),
            ("SCAS", "logos/scas-browser.svg"),
            ("SA3", "logos/sa3-doc-manager.svg"),
            ("Mirko", "logos/meetings.svg"),
            ("Stats", "logos/stats.svg"),
        ] {
            assert_eq!(crate::hub_health::default_app_icon(name), icon);
        }
        assert_eq!(
            crate::hub_health::resolve_app_icon("Specs", "logos/hub.svg"),
            "logos/hub.svg"
        );
    }

    #[test]
    fn health_view_counts_services_jobs_and_reports_daily_failure_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = hub_config(
            dir.path(),
            r#"
[hub.jobs.daily_fail]
type = "command"
schedule = "daily"
command = ["true"]
"#,
        );
        let runtime = HubRuntime::open(
            &config.state_dir,
            config
                .hub
                .as_ref()
                .map(|hub| hub.peers.clone())
                .unwrap_or_default(),
        )
        .expect("runtime");
        let operation = runtime
            .operations()
            .create(
                HUB_JOB_OPERATION_KIND,
                Some(&job_resource("daily_fail")),
                None,
                Some("test"),
            )
            .expect("create op");
        runtime
            .operations()
            .start(operation.id, 1234)
            .expect("start op");
        runtime
            .operations()
            .finish(operation.id, OperationStatus::Failed, None, Some("boom"))
            .expect("finish op");
        let view = build_health_view(&config, Some(&runtime), at("2026-12-23T12:00:00Z"));
        assert_eq!(view.services.len(), 0);
        assert_eq!(view.services_ok, 0);
        assert_eq!(view.services_failed, 0);
        assert_eq!(view.services_no_url, 0);
        assert_eq!(view.jobs.len(), 1);
        assert_eq!(view.jobs_failed, 1);
        assert_eq!(view.jobs_stale, 0);
        assert_eq!(view.warnings_count, 1);
        assert_eq!(view.warnings[0].source, "job:daily_fail");
        assert_eq!(view.generated_at, "2026-12-23T12:00:00Z");
        assert_eq!(view.generated_at_display, "2026-12-23 12:00");
        assert_eq!(view.auto_refresh_seconds, 30);
    }
}
