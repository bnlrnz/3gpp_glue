//! Hub activity page read models, change-feed filters/exports and operation
//! status polling.
//!
//! This module owns the pure read-model layer used by `routes.rs`:
//!
//! * [`EventView`] is the public/feed projection of an aggregated Hub event,
//!   including payload-derived `title`/`detail`/`subject`/`url` fields.
//! * [`FeedFilters`] parses tolerant `GET` filters (`kind`, `source`,
//!   `severity`, `q`, `from`, `to`, `limit`, `offset`) and turns date-only
//!   bounds into UTC RFC 3339 bounds for [`EventQuery`].
//! * [`FeedPage`] carries the page's events, match counts, option lists,
//!   pagination URLs and CSV/JSON export links.
//! * [`OperationStatusView`] adapts configured jobs/actions (with legacy
//!   job-action de-duplication) to the operations table and the
//!   `/operations/status` JSON map.
//!
//! All values are bounded and escaped by Askama at render time; no secrets or
//! raw request bodies are included in notices.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use glue_core::config::{Config, HubAction, HubActionType, HubSchedule, HubWatchlist};
use glue_core::ops::{Operation, OperationStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hub::{AggregatedEvent, EventQuery, HubError, HubRuntime};
use crate::hub_actions::HubActions;
use crate::hub_notify::{event_subject_from_payload, matches_watchlist, WatchEvent};

/// Default page size for the activity feed.
pub const PAGE_LIMIT_DEFAULT: usize = 100;
/// Maximum page size for the activity HTML feed.
pub const PAGE_LIMIT_MAX: usize = 500;
/// Default limit for `/changes/data`.
pub const DATA_LIMIT_DEFAULT: usize = 100;
/// Maximum limit for `/changes/data`.
pub const DATA_LIMIT_MAX: usize = 1000;
/// Maximum number of rows returned by CSV/JSON exports.
pub const EXPORT_LIMIT: usize = 5000;
/// Number of newest events sampled for distinct filter option lists and the
/// watchlist summary.
pub const OPTION_SOURCE_LIMIT: usize = 500;
/// Maximum characters retained for a query-string notice.
pub const MAX_NOTICE_CHARS: usize = 300;
/// Maximum characters retained for a search or filter value.
pub const MAX_FILTER_CHARS: usize = 200;

/// CSV columns emitted by [`events_to_csv`] in order.
pub const CSV_COLUMNS: [&str; 9] = [
    "id",
    "created_at",
    "kind",
    "source",
    "severity",
    "subject",
    "title",
    "detail",
    "url",
];

/// Public projection of one aggregated event used by the feed, exports and
/// `/changes/data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventView {
    pub id: i64,
    pub created_at: String,
    pub source: String,
    pub severity: String,
    pub kind: String,
    pub key: Option<String>,
    pub subject: String,
    pub title: String,
    pub detail: String,
    pub url: String,
    pub operation_id: Option<i64>,
    pub payload: Value,
}

impl EventView {
    /// Projects an aggregated event into its feed view.
    pub fn from_aggregated(event: &AggregatedEvent) -> Self {
        let payload = &event.payload;
        let title = payload
            .get("title")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(event.kind.as_str())
            .to_owned();
        let detail = payload
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let subject = event_subject_from_payload(payload).unwrap_or_default();
        let url = payload
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Self {
            id: event.id,
            created_at: event.created_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            source: event.source.clone(),
            severity: event.severity.as_str().to_owned(),
            kind: event.kind.clone(),
            key: event.key.clone(),
            subject,
            title,
            detail,
            url,
            operation_id: event.operation_id,
            payload: payload.clone(),
        }
    }

    /// Returns the event URL when it is a safe absolute `http(s)` or local
    /// path link; otherwise an empty string so templates render plain text.
    pub fn safe_link_href(&self) -> &str {
        let url = self.url.trim();
        if url.starts_with("http://")
            || url.starts_with("https://")
            || (url.starts_with('/') && !url.starts_with("//"))
        {
            url
        } else {
            ""
        }
    }
}

/// Raw query parameters accepted by the activity page, exports and data
/// endpoints. Numeric parameters stay as strings so malformed values fall
/// back to defaults instead of producing extractor errors.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FeedQueryParams {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default, rename = "from")]
    pub from: Option<String>,
    #[serde(default, rename = "to")]
    pub to: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
    #[serde(default)]
    pub offset: Option<String>,
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default)]
    pub notice_kind: Option<String>,
}

/// Normalized, tolerant activity-feed filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedFilters {
    pub kind: String,
    pub source: String,
    pub severity: String,
    pub q: String,
    /// Valid normalized `YYYY-MM-DD`, or empty when absent/invalid.
    pub date_from: String,
    /// Valid normalized `YYYY-MM-DD`, or empty when absent/invalid.
    pub date_to: String,
    pub limit: usize,
    pub offset: usize,
}

impl Default for FeedFilters {
    fn default() -> Self {
        Self {
            kind: String::new(),
            source: String::new(),
            severity: String::new(),
            q: String::new(),
            date_from: String::new(),
            date_to: String::new(),
            limit: PAGE_LIMIT_DEFAULT,
            offset: 0,
        }
    }
}

impl FeedFilters {
    /// Parses filters for the HTML activity page (limit clamped to 1..=500).
    pub fn from_params(params: &FeedQueryParams) -> Self {
        Self::from_params_with_max(params, PAGE_LIMIT_MAX)
    }

    /// Parses filters with an explicit limit ceiling (e.g. 1000 for
    /// `/changes/data`).
    pub fn from_params_with_max(params: &FeedQueryParams, max_limit: usize) -> Self {
        let max_limit = max_limit.max(1);
        let default_limit = PAGE_LIMIT_DEFAULT.min(max_limit).max(1);
        Self {
            kind: clean_filter_value(params.kind.as_deref()),
            source: clean_filter_value(params.source.as_deref()),
            severity: clean_filter_value(params.severity.as_deref()),
            q: clean_filter_value(params.q.as_deref()),
            date_from: parse_filter_date(params.from.as_deref()).unwrap_or_default(),
            date_to: parse_filter_date(params.to.as_deref()).unwrap_or_default(),
            limit: parse_limit(params.limit.as_deref())
                .map(|value| value.clamp(1, max_limit))
                .unwrap_or(default_limit),
            offset: parse_offset(params.offset.as_deref()),
        }
    }

    /// Parses filters from a raw query string, tolerating invalid values.
    pub fn from_query_str(raw: &str) -> Self {
        let params: FeedQueryParams = serde_urlencoded::from_str(raw).unwrap_or_default();
        Self::from_params(&params)
    }

    /// Alias for [`FeedFilters::query_string`].
    pub fn to_query(&self) -> String {
        self.query_string()
    }

    /// True when any filter (not paging) is active.
    pub fn has_filters(&self) -> bool {
        !self.kind.is_empty()
            || !self.source.is_empty()
            || !self.severity.is_empty()
            || !self.q.is_empty()
            || !self.date_from.is_empty()
            || !self.date_to.is_empty()
    }

    /// UTC RFC 3339 bounds derived from the date-only filters.
    pub fn date_bounds(&self) -> (Option<String>, Option<String>) {
        date_bounds(
            (!self.date_from.is_empty()).then_some(self.date_from.as_str()),
            (!self.date_to.is_empty()).then_some(self.date_to.as_str()),
        )
    }

    /// Builds the aggregate query for these filters with explicit paging.
    pub fn event_query(&self, limit: usize, offset: usize) -> EventQuery {
        let (date_from, date_to) = self.date_bounds();
        EventQuery {
            source: non_empty(&self.source),
            kind: non_empty(&self.kind),
            severity: non_empty(&self.severity),
            search: non_empty(&self.q),
            date_from,
            date_to,
            limit,
            offset,
            ..EventQuery::default()
        }
    }

    /// Query used by CSV/JSON exports: all matches up to [`EXPORT_LIMIT`],
    /// ignoring page offset/limit.
    pub fn export_query(&self) -> EventQuery {
        self.event_query(EXPORT_LIMIT, 0)
    }

    /// Ordered active filter pairs (without paging).
    pub fn filter_args(&self) -> Vec<(&'static str, String)> {
        let mut args = Vec::new();
        for (key, value) in [
            ("kind", &self.kind),
            ("source", &self.source),
            ("severity", &self.severity),
            ("q", &self.q),
            ("from", &self.date_from),
            ("to", &self.date_to),
        ] {
            if !value.is_empty() {
                args.push((key, value.clone()));
            }
        }
        args
    }

    /// URL-encoded active filter query string (no leading `?`).
    pub fn query_string(&self) -> String {
        let pairs = self.filter_args();
        encode_query_pairs(
            &pairs
                .iter()
                .map(|(key, value)| (*key, value.as_str()))
                .collect::<Vec<_>>(),
        )
    }

    /// URL-encoded query string with additional ordered pairs appended.
    pub fn query_with(&self, extras: &[(&str, String)]) -> String {
        let mut owned_pairs: Vec<(String, String)> = self
            .filter_args()
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        for (key, value) in extras {
            owned_pairs.push(((*key).to_owned(), value.clone()));
        }
        let refs: Vec<(&str, &str)> = owned_pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        encode_query_pairs(&refs)
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

fn clean_filter_value(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let cleaned: String = raw
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() <= MAX_FILTER_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(MAX_FILTER_CHARS).collect()
    }
}

fn parse_filter_date(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .map(|date| date.format("%Y-%m-%d").to_string())
}

fn parse_limit(raw: Option<&str>) -> Option<usize> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.parse::<i128>() {
        Ok(value) if value <= 0 => Some(1),
        Ok(value) => Some(usize::try_from(value).unwrap_or(usize::MAX)),
        Err(_) => None,
    }
}

fn parse_offset(raw: Option<&str>) -> usize {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return 0;
    };
    match raw.parse::<i128>() {
        Ok(value) if value > 0 => usize::try_from(value).unwrap_or(usize::MAX),
        _ => 0,
    }
}

/// Converts `from`/`to` bounds into UTC RFC 3339 query bounds.
///
/// Date-only `YYYY-MM-DD` values use midnight UTC; `to` is exclusive (the
/// following day's midnight). Full RFC 3339 timestamps are also accepted and
/// normalized to UTC milliseconds. Invalid values are ignored.
pub fn date_bounds(from: Option<&str>, to: Option<&str>) -> (Option<String>, Option<String>) {
    (
        from.and_then(|raw| date_bound(raw, false)),
        to.and_then(|raw| date_bound(raw, true)),
    )
}

fn date_bound(raw: &str, end_exclusive: bool) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let date = if end_exclusive {
            date + Duration::days(1)
        } else {
            date
        };
        let midnight = date.and_hms_opt(0, 0, 0)?;
        return Some(
            midnight
                .and_utc()
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        );
    }
    DateTime::parse_from_rfc3339(raw).ok().map(|timestamp| {
        timestamp
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    })
}

/// Percent-encodes one application/x-www-form-urlencoded query component.
pub fn encode_query_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else if byte == b' ' {
            encoded.push('+');
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

/// Encodes ordered query pairs with `&` separators.
pub fn encode_query_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                encode_query_component(key),
                encode_query_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Sanitizes a query-string notice: strips control characters, trims and
/// bounds the text. Templates escape the returned value.
pub fn sanitize_notice_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let trimmed = cleaned.trim();
    let count = trimmed.chars().count();
    if count <= MAX_NOTICE_CHARS {
        trimmed.to_owned()
    } else {
        let mut bounded: String = trimmed.chars().take(MAX_NOTICE_CHARS - 3).collect();
        bounded.push_str("...");
        bounded
    }
}

/// Normalizes a query-string notice kind to one of `info`, `ok`, `warn` or
/// `error`.
pub fn normalize_notice_kind(raw: Option<&str>) -> String {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "ok" | "success" => "ok".to_owned(),
        "warn" | "warning" => "warn".to_owned(),
        "error" => "error".to_owned(),
        _ => "info".to_owned(),
    }
}

/// View model for the activity feed page.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedPage {
    pub events: Vec<EventView>,
    pub total_count: usize,
    pub matched_count: usize,
    pub limit: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub previous_offset: Option<usize>,
    pub has_filters: bool,
    pub filters: FeedFilters,
    pub kinds: Vec<String>,
    pub sources: Vec<String>,
    pub severities: Vec<String>,
    pub filter_qs: String,
    /// Alias for `filter_qs` for callers that name the canonical query string.
    pub query_string: String,
    pub load_more_url: Option<String>,
    pub previous_url: Option<String>,
    pub load_more_data_url: String,
    pub refresh_next: String,
    pub clear_url: String,
    pub export_csv_url: String,
    pub export_json_url: String,
    pub changes_export_csv_url: String,
    pub changes_export_json_url: String,
    pub watched_count: usize,
    pub watchlist_specs: Vec<String>,
    pub watchlist_scas: Vec<String>,
    pub watchlist_kinds: Vec<String>,
    pub watchlist_summary: String,
}

impl FeedPage {
    /// Empty feed page used when the Hub runtime is unavailable or a query
    /// fails. Filter controls remain usable.
    pub fn empty(filters: &FeedFilters, path: &str, refresh_next: &str) -> Self {
        let filter_qs = filters.query_string();
        let mut page = Self {
            events: Vec::new(),
            total_count: 0,
            matched_count: 0,
            limit: filters.limit,
            offset: filters.offset,
            next_offset: None,
            previous_offset: None,
            has_filters: filters.has_filters(),
            filters: filters.clone(),
            kinds: Vec::new(),
            sources: Vec::new(),
            severities: Vec::new(),
            filter_qs: filter_qs.clone(),
            query_string: filter_qs.clone(),
            load_more_url: None,
            previous_url: None,
            load_more_data_url: attach_query("/changes/data", &filter_qs),
            refresh_next: if refresh_next.is_empty() {
                path.to_owned()
            } else {
                refresh_next.to_owned()
            },
            clear_url: path.to_owned(),
            export_csv_url: attach_query("/activity/export.csv", &filter_qs),
            export_json_url: attach_query("/activity/export.json", &filter_qs),
            changes_export_csv_url: attach_query("/changes/export.csv", &filter_qs),
            changes_export_json_url: attach_query("/changes/export.json", &filter_qs),
            watched_count: 0,
            watchlist_specs: Vec::new(),
            watchlist_scas: Vec::new(),
            watchlist_kinds: Vec::new(),
            watchlist_summary: String::new(),
        };
        if !filters.kind.is_empty() {
            page.kinds.push(filters.kind.clone());
        }
        if !filters.source.is_empty() {
            page.sources.push(filters.source.clone());
        }
        if !filters.severity.is_empty() {
            page.severities.push(filters.severity.clone());
        }
        page
    }
}

fn attach_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

fn page_url(path: &str, filters: &FeedFilters, offset: usize, limit: usize) -> String {
    let query = filters.query_with(&[("offset", offset.to_string()), ("limit", limit.to_string())]);
    attach_query(path, &query)
}

/// Builds the complete activity feed page from the Hub aggregate.
pub fn build_feed_page(
    runtime: &HubRuntime,
    config: &Config,
    filters: &FeedFilters,
    path: &str,
    refresh_next: &str,
) -> Result<FeedPage, HubError> {
    let events = runtime.query_events(&filters.event_query(filters.limit, filters.offset))?;
    let matched_count = runtime.count_events(&filters.event_query(1, 0))?;
    let recent = runtime.query_events(&EventQuery {
        limit: OPTION_SOURCE_LIMIT,
        ..EventQuery::default()
    })?;

    let mut kind_set: BTreeSet<String> = recent.iter().map(|event| event.kind.clone()).collect();
    let mut source_set: BTreeSet<String> =
        recent.iter().map(|event| event.source.clone()).collect();
    let mut severity_set: BTreeSet<String> = recent
        .iter()
        .map(|event| event.severity.as_str().to_owned())
        .collect();
    if !filters.kind.is_empty() {
        kind_set.insert(filters.kind.clone());
    }
    if !filters.source.is_empty() {
        source_set.insert(filters.source.clone());
    }
    if !filters.severity.is_empty() {
        severity_set.insert(filters.severity.clone());
    }

    let empty_watchlist = HubWatchlist::default();
    let watchlist = config
        .hub
        .as_ref()
        .map(|hub| &hub.watchlist)
        .unwrap_or(&empty_watchlist);
    let watched_count = recent
        .iter()
        .filter(|event| {
            let watch_event = WatchEvent {
                kind: event.kind.clone(),
                severity: event.severity,
                subject: event_subject_from_payload(&event.payload),
            };
            matches_watchlist(watchlist, &watch_event)
        })
        .count();
    let has_watchlist =
        !watchlist.specs.is_empty() || !watchlist.scas.is_empty() || !watchlist.kinds.is_empty();
    let watchlist_summary =
        format!(
        "{watched_count} of the latest {} events {} this watchlist. Job failures always notify.",
        recent.len(),
        if has_watchlist { "match" } else { "would match" }
    );

    let filter_qs = filters.query_string();
    let total_count = recent.len();
    let next_offset = match filters.offset.checked_add(events.len()) {
        Some(next) if !events.is_empty() && next < matched_count => Some(next),
        _ => None,
    };
    let previous_offset = if filters.offset > 0 {
        Some(filters.offset.saturating_sub(filters.limit))
    } else {
        None
    };
    let load_more_url = next_offset.map(|next| page_url(path, filters, next, filters.limit));
    let previous_url = previous_offset.map(|prev| page_url(path, filters, prev, filters.limit));
    let event_views: Vec<EventView> = events.iter().map(EventView::from_aggregated).collect();

    Ok(FeedPage {
        events: event_views,
        total_count,
        matched_count,
        limit: filters.limit,
        offset: filters.offset,
        next_offset,
        previous_offset,
        has_filters: filters.has_filters(),
        filters: filters.clone(),
        kinds: kind_set.into_iter().collect(),
        sources: source_set.into_iter().collect(),
        severities: severity_set.into_iter().collect(),
        filter_qs: filter_qs.clone(),
        query_string: filter_qs.clone(),
        load_more_url,
        previous_url,
        load_more_data_url: attach_query("/changes/data", &filter_qs),
        refresh_next: if refresh_next.is_empty() {
            path.to_owned()
        } else {
            refresh_next.to_owned()
        },
        clear_url: path.to_owned(),
        export_csv_url: attach_query("/activity/export.csv", &filter_qs),
        export_json_url: attach_query("/activity/export.json", &filter_qs),
        changes_export_csv_url: attach_query("/changes/export.csv", &filter_qs),
        changes_export_json_url: attach_query("/changes/export.json", &filter_qs),
        watched_count,
        watchlist_specs: watchlist.specs.clone(),
        watchlist_scas: watchlist.scas.clone(),
        watchlist_kinds: watchlist.kinds.clone(),
        watchlist_summary,
    })
}

// ---------------------------------------------------------------------------
// CSV / JSON export
// ---------------------------------------------------------------------------

/// Escapes one RFC 4180 CSV field: fields containing comma, quote, CR or LF
/// are double-quoted with embedded quotes doubled.
pub fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// Serializes events as RFC 4180 CSV with CRLF line endings and the columns in
/// [`CSV_COLUMNS`].
pub fn events_to_csv(events: &[EventView]) -> String {
    let mut output = String::new();
    output.push_str(&CSV_COLUMNS.join(","));
    output.push_str("\r\n");
    for event in events {
        let fields = [
            event.id.to_string(),
            event.created_at.clone(),
            event.kind.clone(),
            event.source.clone(),
            event.severity.clone(),
            event.subject.clone(),
            event.title.clone(),
            event.detail.clone(),
            event.url.clone(),
        ];
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                output.push(',');
            }
            output.push_str(&csv_field(field));
        }
        output.push_str("\r\n");
    }
    output
}

/// Alias for [`events_to_csv`].
pub fn to_csv(events: &[EventView]) -> String {
    events_to_csv(events)
}

// ---------------------------------------------------------------------------
// Operation status read model
// ---------------------------------------------------------------------------

/// Status view for one configured Hub job/action row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationStatusView {
    pub name: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub schedule: String,
    pub description: String,
    pub confirm: bool,
    pub run_kind: String,
    pub run_path: String,
    pub status: String,
    pub raw_status: String,
    pub operation_id: Option<i64>,
    pub started: Option<String>,
    pub finished: Option<String>,
    pub duration_s: Option<f64>,
    pub elapsed: String,
    pub output: String,
    pub error: Option<String>,
}

impl OperationStatusView {
    /// `data-op-started` attribute value (only running operations expose it).
    pub fn started_attr(&self) -> &str {
        if self.status == "running" {
            self.started.as_deref().unwrap_or("")
        } else {
            ""
        }
    }
}

/// JSON payload for `GET /operations/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationsStatusResponse {
    pub operations: BTreeMap<String, Option<OperationStatusView>>,
}

/// Builds the polling JSON map: one key per configured operation row, `null`
/// when it has no persisted operation yet.
pub fn operations_status_response(views: &[OperationStatusView]) -> OperationsStatusResponse {
    let mut operations = BTreeMap::new();
    for view in views {
        let value = if view.operation_id.is_some() {
            Some(view.clone())
        } else {
            None
        };
        operations.insert(view.name.clone(), value);
    }
    OperationsStatusResponse { operations }
}

struct OperationRowSpec {
    name: String,
    label: String,
    kind: String,
    schedule: String,
    description: String,
    confirm: bool,
    run_kind: &'static str,
    run_path: String,
}

fn schedule_label(schedule: HubSchedule) -> String {
    match schedule {
        HubSchedule::Daily => "daily".to_owned(),
        HubSchedule::Manual => "manual".to_owned(),
    }
}

fn action_type_label(kind: HubActionType) -> String {
    match kind {
        HubActionType::Command => "command".to_owned(),
        HubActionType::Job => "job".to_owned(),
        HubActionType::Http => "http".to_owned(),
    }
}

fn wrapped_job_row(
    job: &glue_core::config::HubJob,
    action_name: &str,
    action: &HubAction,
) -> OperationRowSpec {
    let label = if !action.label.trim().is_empty() {
        action.label.clone()
    } else if !job.description.trim().is_empty() {
        job.description.clone()
    } else {
        action_name.to_owned()
    };
    let description = if !action.description.trim().is_empty() {
        action.description.clone()
    } else {
        job.description.clone()
    };
    OperationRowSpec {
        name: action_name.to_owned(),
        label,
        kind: "job".to_owned(),
        schedule: schedule_label(job.schedule),
        description,
        confirm: action.confirm,
        run_kind: "action",
        run_path: format!("/activity/actions/{action_name}/run"),
    }
}

fn direct_job_row(job_name: &str, job: &glue_core::config::HubJob) -> OperationRowSpec {
    OperationRowSpec {
        name: job_name.to_owned(),
        label: job_name.to_owned(),
        kind: "job".to_owned(),
        schedule: schedule_label(job.schedule),
        description: job.description.clone(),
        confirm: false,
        run_kind: "job",
        run_path: format!("/activity/jobs/{job_name}/run"),
    }
}

fn standalone_action_row(action_name: &str, action: &HubAction) -> OperationRowSpec {
    let label = if action.label.trim().is_empty() {
        action_name.to_owned()
    } else {
        action.label.clone()
    };
    OperationRowSpec {
        name: action_name.to_owned(),
        label,
        kind: action_type_label(action.kind),
        schedule: String::new(),
        description: action.description.clone(),
        confirm: action.confirm,
        run_kind: "action",
        run_path: format!("/activity/actions/{action_name}/run"),
    }
}

fn display_status(status: Option<OperationStatus>) -> &'static str {
    match status {
        None => "never run",
        Some(OperationStatus::Queued | OperationStatus::Running) => "running",
        Some(OperationStatus::Succeeded) => "ok",
        Some(OperationStatus::Failed) => "failed",
        Some(OperationStatus::Interrupted) => "interrupted",
        Some(OperationStatus::Cancelled) => "cancelled",
    }
}

fn format_timestamp_secs(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn operation_status_view(
    spec: OperationRowSpec,
    operation: Option<&Operation>,
    now: DateTime<Utc>,
) -> OperationStatusView {
    let Some(operation) = operation else {
        return OperationStatusView {
            name: spec.name,
            label: spec.label,
            kind: spec.kind,
            schedule: spec.schedule,
            description: spec.description,
            confirm: spec.confirm,
            run_kind: spec.run_kind.to_owned(),
            run_path: spec.run_path,
            status: display_status(None).to_owned(),
            raw_status: String::new(),
            operation_id: None,
            started: None,
            finished: None,
            duration_s: None,
            elapsed: "-".to_owned(),
            output: String::new(),
            error: None,
        };
    };

    let start = operation.started_at.unwrap_or(operation.created_at);
    let duration_s = operation.finished_at.map(|finished| {
        let millis = (finished - start).num_milliseconds().max(0) as f64;
        ((millis / 1000.0) * 100.0).round() / 100.0
    });
    let elapsed = if operation.status.is_active() {
        let millis = (now - start).num_milliseconds().max(0) as f64;
        format!("{}s", (millis / 1000.0).round() as i64)
    } else if let Some(duration) = duration_s {
        format!("{duration}s")
    } else {
        "-".to_owned()
    };
    let output = operation.result.clone().unwrap_or_default();
    let error = operation
        .error
        .clone()
        .filter(|message| !message.trim().is_empty());
    OperationStatusView {
        name: spec.name,
        label: spec.label,
        kind: spec.kind,
        schedule: spec.schedule,
        description: spec.description,
        confirm: spec.confirm,
        run_kind: spec.run_kind.to_owned(),
        run_path: spec.run_path,
        status: display_status(Some(operation.status)).to_owned(),
        raw_status: operation.status.as_str().to_owned(),
        operation_id: Some(operation.id),
        started: Some(format_timestamp_secs(start)),
        finished: operation.finished_at.map(format_timestamp_secs),
        duration_s,
        elapsed,
        output,
        error,
    }
}

/// Collects configured operation rows (jobs plus standalone actions) with
/// their latest Hub operation status.
///
/// A job wrapped by the first `type = "job"` action in config order is
/// rendered once under the action's name; its status is
/// `latest_action.or(latest_job)`. Standalone actions follow the jobs in
/// config order.
pub fn collect_operation_views(
    config: &Config,
    runtime: Option<&Arc<HubRuntime>>,
) -> Result<Vec<OperationStatusView>, String> {
    let Some(hub) = config.hub.as_ref() else {
        return Ok(Vec::new());
    };
    let actions = match runtime {
        Some(runtime) => {
            Some(HubActions::new(config, Arc::clone(runtime)).map_err(|error| error.to_string())?)
        }
        None => None,
    };
    let now = crate::hub::now_utc();
    let mut job_actions: BTreeMap<&str, (&str, &HubAction)> = BTreeMap::new();
    for (action_name, action) in &hub.actions {
        if action.kind == HubActionType::Job {
            if let Some(job_name) = action.job.as_deref().filter(|name| !name.is_empty()) {
                job_actions
                    .entry(job_name)
                    .or_insert((action_name.as_str(), action));
            }
        }
    }

    let mut views = Vec::new();
    for (job_name, job) in &hub.jobs {
        if let Some((action_name, action)) = job_actions.get(job_name.as_str()).copied() {
            let latest = match &actions {
                Some(actions) => {
                    let mut operation = actions
                        .latest_action(action_name)
                        .map_err(|error| error.to_string())?;
                    if operation.is_none() {
                        operation = actions
                            .latest_job(job_name)
                            .map_err(|error| error.to_string())?;
                    }
                    operation
                }
                None => None,
            };
            views.push(operation_status_view(
                wrapped_job_row(job, action_name, action),
                latest.as_ref(),
                now,
            ));
        } else {
            let latest = match &actions {
                Some(actions) => actions
                    .latest_job(job_name)
                    .map_err(|error| error.to_string())?,
                None => None,
            };
            views.push(operation_status_view(
                direct_job_row(job_name, job),
                latest.as_ref(),
                now,
            ));
        }
    }
    for (action_name, action) in &hub.actions {
        if action.kind == HubActionType::Job {
            continue;
        }
        let latest = match &actions {
            Some(actions) => actions
                .latest_action(action_name)
                .map_err(|error| error.to_string())?,
            None => None,
        };
        views.push(operation_status_view(
            standalone_action_row(action_name, action),
            latest.as_ref(),
            now,
        ));
    }
    Ok(views)
}

/// Combined activity page read model (feed + configured operation rows).
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityData {
    pub feed: FeedPage,
    pub operations: Vec<OperationStatusView>,
}

/// Builds the feed and configured-operation status views in one blocking call.
pub fn build_activity_data(
    runtime: &Arc<HubRuntime>,
    config: &Config,
    filters: &FeedFilters,
    path: &str,
    refresh_next: &str,
) -> Result<ActivityData, String> {
    let feed = build_feed_page(runtime.as_ref(), config, filters, path, refresh_next)
        .map_err(|error| error.to_string())?;
    let operations = collect_operation_views(config, Some(runtime))?;
    Ok(ActivityData { feed, operations })
}
