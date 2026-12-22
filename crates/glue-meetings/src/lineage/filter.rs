//! Mirko lineage filtering, topology helpers and draft chaining (S6-31).
//!
//! This module is the Rust counterpart of the pure logic in legacy
//! `frontend/src/components/LineageView.tsx` (`filterMatches`, `filterLineage`,
//! `hiddenByControls`, `htmlConnectedIds`, `trackedConnectedIds`,
//! `chainDrafts`, `distributeMails`), `frontend/src/lineageTabs.ts`
//! (`filtersFromConfig`), `frontend/src/agendaFilter.ts` and
//! `frontend/src/sourceFilter.ts`.
//!
//! All functions are pure over the read model in
//! [`crate::repository::lineage`] and clone their inputs. No database, network
//! or filesystem access happens here.
//!
//! # Filter semantics
//!
//! [`LineageFilters`] mirrors legacy `LineageFiltersConfig` / `Filters` with
//! snake_case serde names, legacy string-to-array normalization, tolerant
//! defaults for missing/invalid booleans, and case-insensitive matching for
//! all four category lists. Multi-select values OR within one list and AND
//! across lists. Sources are split on commas and matched per company
//! (`sourceFilter.ts`), so selecting `Huawei` matches `Huawei, HiSilicon`.
//!
//! [`filter_lineage`] mirrors legacy `filterLineage`: it filters TDoc nodes
//! and keeps draft nodes attached to kept TDocs. Draft visibility is separate:
//! [`LineageFilters::include_ephemeral`] is applied by [`visible_lineage`],
//! which either chains drafts with [`chain_drafts`] or removes draft nodes and
//! `has_draft` edges. Legacy empty filters still hide explicitly hidden nodes
//! because `show_hidden` defaults to `false`; setting `show_hidden = true` with
//! no other controls returns the input unchanged.
//!
//! # Draft chaining
//!
//! [`chain_drafts`] ports legacy `chainDrafts` exactly: draft nodes are grouped
//! by `attached_to`, sorted by `(remote_mtime or first_seen_at, numeric
//! title, artifact_id)`, and spliced into incoming edges (or outgoing edges
//! when there is no incoming edge). Edge emails are distributed across the
//! resulting segments by node/mail timestamps using the same bucket rules and
//! are finally sorted by `(date_utc or ingested_at, id)`.
//!
//! # Connected sets
//!
//! [`html_connected_ids`] is the undirected component of nodes with
//! `state_source == "html"`. [`tracked_connected_ids`] is tracked non-draft
//! nodes plus their direct edge neighbours (not a transitive closure), matching
//! the legacy UI.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::config::LineageFilters as ConfigLineageFilters;
use crate::repository::lineage::{LineageEdge, LineageNode, LineageResponse};
use crate::repository::tdocs::MailSummary;

const WITHDRAWN_STATES: &[&str] = &["withdrawn", "rejected"];
const NOT_TREATED_STATES: &[&str] = &["not treated", "not-treated", "reserved"];

/// Lineage filter state matching legacy `LineageFiltersConfig` / `Filters`.
///
/// The list fields accept either a legacy single string or an array in JSON;
/// empty strings, non-string array entries and exact duplicates are dropped
/// during deserialization. Invalid boolean values fall back to legacy defaults
/// (`include_ephemeral = true`, every other boolean `false`) instead of failing
/// the whole payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LineageFilters {
    #[serde(default, deserialize_with = "deserialize_string_list")]
    pub agenda: Vec<String>,
    #[serde(rename = "type", default, deserialize_with = "deserialize_string_list")]
    pub r#type: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_list")]
    pub state: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_list")]
    pub source: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_bool_false")]
    pub tracked: bool,
    #[serde(
        default = "default_true",
        alias = "includeEphemeral",
        deserialize_with = "deserialize_bool_true"
    )]
    pub include_ephemeral: bool,
    #[serde(
        default,
        alias = "hideWithdrawn",
        deserialize_with = "deserialize_bool_false"
    )]
    pub hide_withdrawn: bool,
    #[serde(
        default,
        alias = "hideNotTreated",
        deserialize_with = "deserialize_bool_false"
    )]
    pub hide_not_treated: bool,
    #[serde(
        default,
        alias = "hideUnknown",
        deserialize_with = "deserialize_bool_false"
    )]
    pub hide_unknown: bool,
    #[serde(
        default,
        alias = "showHidden",
        deserialize_with = "deserialize_bool_false"
    )]
    pub show_hidden: bool,
}

impl Default for LineageFilters {
    fn default() -> Self {
        Self {
            agenda: Vec::new(),
            r#type: Vec::new(),
            state: Vec::new(),
            source: Vec::new(),
            tracked: false,
            include_ephemeral: true,
            hide_withdrawn: false,
            hide_not_treated: false,
            hide_unknown: false,
            show_hidden: false,
        }
    }
}

impl LineageFilters {
    /// Parse a legacy/current filter config object, returning defaults for a
    /// null or malformed value.
    pub fn from_json_value(value: &Value) -> Self {
        if value.is_null() {
            return Self::default();
        }
        serde_json::from_value(value.clone()).unwrap_or_default()
    }

    /// Alias for [`Self::from_json_value`] using legacy config terminology.
    pub fn from_config_value(value: &Value) -> Self {
        Self::from_json_value(value)
    }

    /// Serialize to the legacy `filters` config object (arrays + snake_case
    /// booleans).
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Whether [`filter_lineage`] considers any control active. Mirrors legacy
    /// `filterLineage`'s `active` check (includes `!show_hidden`, excludes
    /// `include_ephemeral`).
    pub fn is_active_for_lineage(&self) -> bool {
        !self.agenda.is_empty()
            || !self.r#type.is_empty()
            || !self.state.is_empty()
            || !self.source.is_empty()
            || self.tracked
            || self.hide_withdrawn
            || self.hide_not_treated
            || self.hide_unknown
            || !self.show_hidden
    }

    /// Whether any UI filter/display control differs from the empty default,
    /// matching legacy `hasFilters` (includes `!include_ephemeral` and
    /// `show_hidden`).
    pub fn has_filters(&self) -> bool {
        !self.agenda.is_empty()
            || !self.r#type.is_empty()
            || !self.state.is_empty()
            || !self.source.is_empty()
            || self.tracked
            || !self.include_ephemeral
            || self.hide_withdrawn
            || self.hide_not_treated
            || self.hide_unknown
            || self.show_hidden
    }
}

impl From<&ConfigLineageFilters> for LineageFilters {
    fn from(filters: &ConfigLineageFilters) -> Self {
        Self {
            agenda: filters.agenda.clone(),
            r#type: filters.r#type.clone(),
            state: filters.state.clone(),
            source: filters.source.clone(),
            tracked: filters.tracked,
            include_ephemeral: filters.include_ephemeral,
            hide_withdrawn: filters.hide_withdrawn,
            hide_not_treated: filters.hide_not_treated,
            hide_unknown: filters.hide_unknown,
            show_hidden: filters.show_hidden,
        }
    }
}

impl From<ConfigLineageFilters> for LineageFilters {
    fn from(filters: ConfigLineageFilters) -> Self {
        Self::from(&filters)
    }
}

impl From<&LineageFilters> for ConfigLineageFilters {
    fn from(filters: &LineageFilters) -> Self {
        Self {
            agenda: filters.agenda.clone(),
            r#type: filters.r#type.clone(),
            state: filters.state.clone(),
            source: filters.source.clone(),
            tracked: filters.tracked,
            include_ephemeral: filters.include_ephemeral,
            hide_withdrawn: filters.hide_withdrawn,
            hide_not_treated: filters.hide_not_treated,
            hide_unknown: filters.hide_unknown,
            show_hidden: filters.show_hidden,
        }
    }
}

impl From<LineageFilters> for ConfigLineageFilters {
    fn from(filters: LineageFilters) -> Self {
        Self::from(&filters)
    }
}

/// Parse a filter config object with legacy string-to-array normalization.
pub fn filters_from_config(value: &Value) -> LineageFilters {
    LineageFilters::from_json_value(value)
}

/// Serialize filters to the legacy config JSON shape.
pub fn filters_to_config(filters: &LineageFilters) -> Value {
    filters.to_json_value()
}

/// Normalize one legacy list filter value (string, array, or anything else).
///
/// Mirrors `configValues` in `lineageTabs.ts`: a non-empty string becomes a
/// one-element list, arrays keep non-empty string entries with exact duplicates
/// removed in first-seen order, and all other values become an empty list.
pub fn normalize_filter_values(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text.clone()]
            }
        }
        Some(Value::Array(items)) => {
            let mut result = Vec::new();
            for item in items {
                if let Value::String(text) = item {
                    if !text.is_empty() && !result.contains(text) {
                        result.push(text.clone());
                    }
                }
            }
            result
        }
        _ => Vec::new(),
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(normalize_filter_values(value.as_ref()))
}

fn deserialize_bool_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(deserialize_bool_value(value.as_ref(), false))
}

fn deserialize_bool_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(deserialize_bool_value(value.as_ref(), true))
}

fn deserialize_bool_value(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(value)) => *value,
        _ => default,
    }
}

/// Precomputed topology sets used by [`filter_matches`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterContext {
    /// Result of [`html_connected_ids`] when `hide_unknown` is active; may be
    /// empty otherwise.
    pub html_connected: BTreeSet<String>,
    /// Result of [`tracked_connected_ids`] when `tracked` is active. `None`
    /// makes [`filter_matches`] fall back to `node.is_tracked`.
    pub tracked_connected: Option<BTreeSet<String>>,
}

impl FilterContext {
    /// Build the context for a response/filter pair, computing only the sets
    /// the active controls need.
    pub fn for_lineage(lineage: &LineageResponse, filters: &LineageFilters) -> Self {
        Self {
            html_connected: if filters.hide_unknown {
                html_connected_ids(lineage)
            } else {
                BTreeSet::new()
            },
            tracked_connected: if filters.tracked {
                Some(tracked_connected_ids(lineage))
            } else {
                None
            },
        }
    }
}

/// One checkbox filter option (`value` + display `label`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterOption {
    pub value: String,
    pub label: String,
}

/// All lineage filter option lists for a graph, mirroring the UI's
/// `filterOptions` memo (draft nodes excluded).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterOptions {
    pub agendas: Vec<FilterOption>,
    pub types: Vec<FilterOption>,
    pub states: Vec<FilterOption>,
    pub sources: Vec<FilterOption>,
}

// ---------------------------------------------------------------------------
// Agenda helpers (agendaFilter.ts)
// ---------------------------------------------------------------------------

/// Natural, case-insensitive agenda sort key (`Intl.Collator` numeric + base
/// behavior: `5.1.2` sorts before `5.1.10`).
#[derive(Debug, Clone)]
pub struct AgendaSortKey(String);

impl AgendaSortKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PartialEq for AgendaSortKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for AgendaSortKey {}

impl PartialOrd for AgendaSortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AgendaSortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_agenda(&self.0, &other.0)
    }
}

/// Build a natural numeric agenda sort key.
pub fn agenda_sort_key(value: &str) -> AgendaSortKey {
    AgendaSortKey(value.to_owned())
}

/// Compare two agenda labels numerically and case-insensitively.
pub fn compare_agenda(left: &str, right: &str) -> Ordering {
    let left_chunks = natural_chunks(left);
    let right_chunks = natural_chunks(right);
    for (left_chunk, right_chunk) in left_chunks.iter().zip(right_chunks.iter()) {
        let ordering = match (left_chunk.1, right_chunk.1) {
            (true, true) => compare_numeric_chunks(left_chunk.0, right_chunk.0),
            (false, false) => compare_text_base(left_chunk.0, right_chunk.0),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left_chunks.len().cmp(&right_chunks.len())
}

fn natural_chunks(value: &str) -> Vec<(&str, bool)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut current_digit: Option<bool> = None;
    for (index, ch) in value.char_indices() {
        let is_digit = ch.is_ascii_digit();
        match current_digit {
            Some(flag) if flag == is_digit => {}
            Some(flag) => {
                chunks.push((&value[start..index], flag));
                start = index;
                current_digit = Some(is_digit);
            }
            None => current_digit = Some(is_digit),
        }
    }
    if let Some(flag) = current_digit {
        chunks.push((&value[start..], flag));
    }
    chunks
}

fn compare_numeric_chunks(left: &str, right: &str) -> Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    let left = if left.is_empty() { "0" } else { left };
    let right = if right.is_empty() { "0" } else { right };
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn compare_text_base(left: &str, right: &str) -> Ordering {
    left.to_lowercase().cmp(&right.to_lowercase())
}

/// Collapse whitespace and trim a topic string; empty topics become `None`.
pub fn normalize_topic(topic: Option<&str>) -> Option<String> {
    let normalized = topic?.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Format an agenda filter label (`5.1.2 — Topic`, or just `5.1.2` when the
/// topic is empty), matching `agendaFilter.ts`.
pub fn agenda_topic_label(agenda: &str, topic: Option<&str>) -> String {
    match normalize_topic(topic) {
        Some(topic) => format!("{agenda} — {topic}"),
        None => agenda.to_owned(),
    }
}

/// Build agenda filter entries from lineage nodes, ordered numerically and
/// labelled with the first available normalized topic.
pub fn agenda_filter_options(nodes: &[LineageNode]) -> Vec<FilterOption> {
    agenda_options_from_pairs(
        nodes
            .iter()
            .map(|node| (node.agenda_item.as_deref(), node.topic.as_deref())),
    )
}

fn agenda_options_from_pairs<'a, I>(nodes: I) -> Vec<FilterOption>
where
    I: IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>,
{
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<(String, String)> = Vec::new();
    for (agenda, topic) in nodes {
        let Some(agenda) = agenda else {
            continue;
        };
        if agenda.trim().is_empty() {
            continue;
        }
        let position = match positions.get(agenda) {
            Some(&position) => position,
            None => {
                let position = entries.len();
                positions.insert(agenda.to_owned(), position);
                entries.push((agenda.to_owned(), String::new()));
                position
            }
        };
        if entries[position].1.is_empty() {
            if let Some(topic) = normalize_topic(topic) {
                entries[position].1 = topic;
            }
        }
    }
    entries.sort_by(|left, right| compare_agenda(&left.0, &right.0));
    entries
        .into_iter()
        .map(|(agenda, topic)| FilterOption {
            label: agenda_topic_label(
                &agenda,
                if topic.is_empty() {
                    None
                } else {
                    Some(topic.as_str())
                },
            ),
            value: agenda,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Source helpers (sourceFilter.ts)
// ---------------------------------------------------------------------------

/// Split a comma-separated source field into normalized company names.
pub fn split_sources(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    if value.is_empty() {
        return Vec::new();
    }
    value
        .split(',')
        .map(|company| company.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|company| !company.is_empty())
        .collect()
}

/// Alias matching legacy `splitSourceCompanies`.
pub fn split_source_companies(value: Option<&str>) -> Vec<String> {
    split_sources(value)
}

/// Build a stable, case-insensitively deduplicated, sorted company list.
pub fn unique_source_companies<'a, I>(values: I) -> Vec<String>
where
    I: IntoIterator<Item = Option<&'a str>>,
{
    let mut companies: HashMap<String, String> = HashMap::new();
    for value in values {
        for company in split_sources(value) {
            let key = company.to_lowercase();
            companies.entry(key).or_insert(company);
        }
    }
    let mut result: Vec<String> = companies.into_values().collect();
    result.sort_by(|left, right| {
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    result
}

/// Match one selected company against a possibly comma-separated source field.
pub fn source_matches(selected: &str, value: Option<&str>) -> bool {
    let wanted = selected.trim().to_lowercase();
    if wanted.is_empty() {
        return false;
    }
    split_sources(value)
        .iter()
        .any(|company| company.to_lowercase() == wanted)
}

fn choice_options<'a, I>(values: I) -> Vec<FilterOption>
where
    I: IntoIterator<Item = Option<&'a str>>,
{
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::new();
    for value in values.into_iter().flatten() {
        if !value.is_empty() && seen.insert(value.to_owned()) {
            result.push(value.to_owned());
        }
    }
    result.sort();
    result
        .into_iter()
        .map(|value| FilterOption {
            label: value.clone(),
            value,
        })
        .collect()
}

/// Build all filter option lists from lineage nodes (draft nodes excluded,
/// matching the legacy UI memo).
pub fn filter_options(nodes: &[LineageNode]) -> FilterOptions {
    let tdocs: Vec<&LineageNode> = nodes
        .iter()
        .filter(|node| node.node_kind != "draft")
        .collect();
    FilterOptions {
        agendas: agenda_options_from_pairs(
            tdocs
                .iter()
                .map(|node| (node.agenda_item.as_deref(), node.topic.as_deref())),
        ),
        types: choice_options(tdocs.iter().map(|node| node.tdoc_type.as_deref())),
        states: choice_options(tdocs.iter().map(|node| node.decision.as_deref())),
        sources: unique_source_companies(tdocs.iter().map(|node| node.source.as_deref()))
            .into_iter()
            .map(|company| FilterOption {
                value: company.clone(),
                label: company,
            })
            .collect(),
    }
}

/// Convenience wrapper around [`filter_options`] for a lineage response.
pub fn filter_options_for_lineage(lineage: &LineageResponse) -> FilterOptions {
    filter_options(&lineage.nodes)
}

// ---------------------------------------------------------------------------
// Filtering and topology (LineageView.tsx)
// ---------------------------------------------------------------------------

fn matches_any_ci(selected: &[String], value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let value = value.to_lowercase();
    selected
        .iter()
        .any(|candidate| candidate.to_lowercase() == value)
}

/// Whether a node matches the category lists, tracked control and hidden-node
/// controls. This combines legacy `filterMatches` with the tracked-connected
/// and `hiddenByControls` checks that `filterLineage` applied separately.
///
/// If `context.tracked_connected` is `None` and `filters.tracked` is set, only
/// `node.is_tracked` is checked; [`filter_lineage`] always supplies the full
/// connected set.
pub fn filter_matches(
    node: &LineageNode,
    filters: &LineageFilters,
    context: &FilterContext,
) -> bool {
    if !filters.agenda.is_empty() && !matches_any_ci(&filters.agenda, node.agenda_item.as_deref()) {
        return false;
    }
    if !filters.r#type.is_empty() && !matches_any_ci(&filters.r#type, node.tdoc_type.as_deref()) {
        return false;
    }
    if !filters.state.is_empty() && !matches_any_ci(&filters.state, node.decision.as_deref()) {
        return false;
    }
    if !filters.source.is_empty()
        && !filters
            .source
            .iter()
            .any(|company| source_matches(company, node.source.as_deref()))
    {
        return false;
    }
    if filters.tracked {
        let tracked = match &context.tracked_connected {
            Some(connected) => connected.contains(&node.tdoc_number),
            None => node.is_tracked,
        };
        if !tracked {
            return false;
        }
    }
    !hidden_by_controls(node, filters, &context.html_connected)
}

/// Whether display controls hide a node (legacy `hiddenByControls`).
///
/// Explicitly hidden nodes stay hidden until `show_hidden`; `hide_unknown`
/// hides nodes outside the HTML-connected set; `hide_withdrawn` hides
/// `withdrawn`/`rejected`; `hide_not_treated` hides
/// `not treated`/`not-treated`/`reserved`.
pub fn hidden_by_controls(
    node: &LineageNode,
    filters: &LineageFilters,
    html_connected: &BTreeSet<String>,
) -> bool {
    if !filters.show_hidden && node.is_hidden {
        return true;
    }
    if filters.hide_unknown && !html_connected.contains(&node.tdoc_number) {
        return true;
    }
    let decision = node.decision.as_deref().unwrap_or("").trim().to_lowercase();
    if filters.hide_withdrawn && WITHDRAWN_STATES.contains(&decision.as_str()) {
        return true;
    }
    if filters.hide_not_treated && NOT_TREATED_STATES.contains(&decision.as_str()) {
        return true;
    }
    false
}

/// Undirected connected component containing every `state_source == "html"`
/// node (legacy `htmlConnectedIds`).
pub fn html_connected_ids(lineage: &LineageResponse) -> BTreeSet<String> {
    let mut neighbours: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for node in &lineage.nodes {
        neighbours.entry(node.tdoc_number.as_str()).or_default();
    }
    for edge in &lineage.edges {
        if let Some(set) = neighbours.get_mut(edge.source.as_str()) {
            set.insert(edge.target.as_str());
        }
        if let Some(set) = neighbours.get_mut(edge.target.as_str()) {
            set.insert(edge.source.as_str());
        }
    }
    let mut connected: BTreeSet<String> = lineage
        .nodes
        .iter()
        .filter(|node| node.state_source.as_deref() == Some("html"))
        .map(|node| node.tdoc_number.clone())
        .collect();
    let mut queue: VecDeque<String> = connected.iter().cloned().collect();
    while let Some(current) = queue.pop_front() {
        let Some(neighbours) = neighbours.get(current.as_str()) else {
            continue;
        };
        for &neighbour in neighbours {
            if connected.insert(neighbour.to_owned()) {
                queue.push_back(neighbour.to_owned());
            }
        }
    }
    connected
}

/// Tracked non-draft nodes plus their direct edge neighbours (legacy
/// `trackedConnectedIds`; intentionally not transitive).
pub fn tracked_connected_ids(lineage: &LineageResponse) -> BTreeSet<String> {
    let tracked: BTreeSet<String> = lineage
        .nodes
        .iter()
        .filter(|node| node.node_kind != "draft" && node.is_tracked)
        .map(|node| node.tdoc_number.clone())
        .collect();
    let mut connected = tracked.clone();
    for edge in &lineage.edges {
        if tracked.contains(&edge.source) {
            connected.insert(edge.target.clone());
        }
        if tracked.contains(&edge.target) {
            connected.insert(edge.source.clone());
        }
    }
    connected
}

/// Node ids hidden by display controls for the supplied filter state.
pub fn hidden_ids(lineage: &LineageResponse, filters: &LineageFilters) -> BTreeSet<String> {
    let html_connected = if filters.hide_unknown {
        html_connected_ids(lineage)
    } else {
        BTreeSet::new()
    };
    lineage
        .nodes
        .iter()
        .filter(|node| hidden_by_controls(node, filters, &html_connected))
        .map(|node| node.tdoc_number.clone())
        .collect()
}

/// Apply legacy `filterLineage` semantics.
///
/// Category filters, tracked connectivity and display controls apply to TDoc
/// nodes. A draft node is kept when it is not hidden by display controls and
/// its `attached_to` TDoc was kept. Edges are kept only when both endpoints
/// remain. `include_ephemeral` is intentionally not applied here; use
/// [`visible_lineage`] for draft inclusion/chaining.
pub fn filter_lineage(lineage: &LineageResponse, filters: &LineageFilters) -> LineageResponse {
    if !filters.is_active_for_lineage() {
        return lineage.clone();
    }
    let context = FilterContext::for_lineage(lineage, filters);
    let mut kept_tdocs: BTreeSet<String> = BTreeSet::new();
    for node in &lineage.nodes {
        if node.node_kind != "draft" && filter_matches(node, filters, &context) {
            kept_tdocs.insert(node.tdoc_number.clone());
        }
    }
    let nodes: Vec<LineageNode> = lineage
        .nodes
        .iter()
        .filter(|node| {
            if node.node_kind == "draft" {
                !hidden_by_controls(node, filters, &context.html_connected)
                    && node
                        .attached_to
                        .as_ref()
                        .is_some_and(|parent| kept_tdocs.contains(parent))
            } else {
                kept_tdocs.contains(&node.tdoc_number)
            }
        })
        .cloned()
        .collect();
    let ids: BTreeSet<String> = nodes.iter().map(|node| node.tdoc_number.clone()).collect();
    let edges: Vec<LineageEdge> = lineage
        .edges
        .iter()
        .filter(|edge| ids.contains(&edge.source) && ids.contains(&edge.target))
        .cloned()
        .collect();
    LineageResponse { nodes, edges }
}

/// Produce the final lineage graph for display, mirroring the legacy UI:
/// filter first, then either chain drafts (`include_ephemeral = true`) or drop
/// draft nodes and `has_draft` edges (`include_ephemeral = false`).
pub fn visible_lineage(lineage: &LineageResponse, filters: &LineageFilters) -> LineageResponse {
    let filtered = filter_lineage(lineage, filters);
    if filters.include_ephemeral {
        chain_drafts(&filtered)
    } else {
        LineageResponse {
            nodes: filtered
                .nodes
                .into_iter()
                .filter(|node| node.node_kind != "draft")
                .collect(),
            edges: filtered
                .edges
                .into_iter()
                .filter(|edge| edge.kind != "has_draft")
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Draft chaining and email distribution (chainDrafts / distributeMails)
// ---------------------------------------------------------------------------

fn draft_sort_key(node: &LineageNode) -> &str {
    node.remote_mtime
        .as_deref()
        .or(node.first_seen_at.as_deref())
        .unwrap_or("")
}

fn compare_draft_nodes(left: &LineageNode, right: &LineageNode) -> Ordering {
    let time = draft_sort_key(left).cmp(draft_sort_key(right));
    if time != Ordering::Equal {
        return time;
    }
    let name = compare_agenda(
        left.title.as_deref().unwrap_or(""),
        right.title.as_deref().unwrap_or(""),
    );
    if name != Ordering::Equal {
        return name;
    }
    left.artifact_id
        .unwrap_or(0)
        .cmp(&right.artifact_id.unwrap_or(0))
}

fn draft_link(source: &str, target: &str) -> LineageEdge {
    LineageEdge {
        source: source.to_owned(),
        target: target.to_owned(),
        kind: "has_draft".to_owned(),
        confidence: 1.0,
        verified: true,
        source_ref: None,
        active: true,
        muted: false,
        emails: Vec::new(),
        assertion_id: None,
        assertion_source: None,
        observed_at: None,
        detail: None,
    }
}

fn node_moment(node: Option<&LineageNode>) -> String {
    let Some(node) = node else {
        return String::new();
    };
    if node.node_kind == "draft" {
        node.remote_mtime
            .clone()
            .or_else(|| node.first_seen_at.clone())
            .unwrap_or_default()
    } else {
        node.first_seen_at
            .clone()
            .or_else(|| node.remote_mtime.clone())
            .unwrap_or_default()
    }
}

fn mail_moment(mail: &MailSummary) -> &str {
    mail.date_utc
        .as_deref()
        .unwrap_or(mail.ingested_at.as_str())
}

/// Distribute emails into the intervals formed by consecutive node moments,
/// matching legacy `distributeMails`.
///
/// Returns one bucket per interval (`moments.len() - 1`). An email belongs to
/// the first interval whose end is non-empty and that contains it
/// (`(start empty or moment >= start) && moment <= end`). Emails outside every
/// interval fall into the last bucket, or into the first interval whose end is
/// at or after the mail moment.
pub fn distribute_mails(mails: &[MailSummary], moments: &[String]) -> Vec<Vec<MailSummary>> {
    let bucket_count = moments.len().saturating_sub(1);
    let mut buckets = vec![Vec::new(); bucket_count];
    if mails.is_empty() || buckets.is_empty() {
        return buckets;
    }
    for mail in mails {
        let moment = mail_moment(mail);
        let mut bucket: Option<usize> = None;
        for (bucket_index, pair) in moments.windows(2).enumerate() {
            let start = pair[0].as_str();
            let end = pair[1].as_str();
            if end.is_empty() {
                continue;
            }
            if (start.is_empty() || moment >= start) && moment <= end {
                bucket = Some(bucket_index);
                break;
            }
        }
        let bucket = match bucket {
            Some(bucket) => bucket,
            None => {
                let mut fallback = buckets.len() - 1;
                for (bucket_index, pair) in moments.windows(2).enumerate() {
                    let end = pair[1].as_str();
                    if !end.is_empty() && moment <= end {
                        fallback = bucket_index;
                        break;
                    }
                }
                fallback
            }
        };
        buckets[bucket].push(mail.clone());
    }
    buckets
}

/// Port of legacy `chainDrafts`.
///
/// Working-draft nodes (`node_kind == "draft"` with `attached_to`) are sorted
/// and spliced into incoming edges of their parent TDoc; when the parent has no
/// incoming edge, outgoing edges are spliced instead. If the parent has neither,
/// only the `has_draft` chain is added. All other edges are preserved in input
/// order, newly added edges follow in deterministic processing order, and edge
/// emails are redistributed across the new segments and sorted by
/// `(date_utc or ingested_at, id)`.
pub fn chain_drafts(lineage: &LineageResponse) -> LineageResponse {
    let by_id: HashMap<&str, usize> = lineage
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.tdoc_number.as_str(), index))
        .collect();
    let mut drafts_by_tdoc: Vec<(String, Vec<usize>)> = Vec::new();
    let mut group_positions: HashMap<String, usize> = HashMap::new();
    let mut draft_ids: HashSet<String> = HashSet::new();
    for (index, node) in lineage.nodes.iter().enumerate() {
        if node.node_kind != "draft" {
            continue;
        }
        let Some(parent) = node.attached_to.as_deref() else {
            continue;
        };
        draft_ids.insert(node.tdoc_number.clone());
        let position = match group_positions.get(parent) {
            Some(&position) => position,
            None => {
                let position = drafts_by_tdoc.len();
                group_positions.insert(parent.to_owned(), position);
                drafts_by_tdoc.push((parent.to_owned(), Vec::new()));
                position
            }
        };
        drafts_by_tdoc[position].1.push(index);
    }
    if drafts_by_tdoc.is_empty() {
        return lineage.clone();
    }

    let base_edges: Vec<LineageEdge> = lineage
        .edges
        .iter()
        .filter(|edge| !draft_ids.contains(&edge.source) && !draft_ids.contains(&edge.target))
        .cloned()
        .collect();
    let mut incoming_by_target: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut outgoing_by_source: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, edge) in base_edges.iter().enumerate() {
        incoming_by_target
            .entry(edge.target.as_str())
            .or_default()
            .push(index);
        outgoing_by_source
            .entry(edge.source.as_str())
            .or_default()
            .push(index);
    }

    let mut suppressed: HashSet<usize> = HashSet::new();
    let mut added: Vec<LineageEdge> = Vec::new();

    for (tdoc, group) in &drafts_by_tdoc {
        let tdoc_node = by_id.get(tdoc.as_str()).map(|&index| &lineage.nodes[index]);
        let mut drafts = group.clone();
        drafts.sort_by(|&left, &right| {
            compare_draft_nodes(&lineage.nodes[left], &lineage.nodes[right])
        });
        let incoming = incoming_by_target
            .get(tdoc.as_str())
            .cloned()
            .unwrap_or_default();
        let outgoing = outgoing_by_source
            .get(tdoc.as_str())
            .cloned()
            .unwrap_or_default();
        let has_incoming = !incoming.is_empty();
        if has_incoming {
            for &edge_index in &incoming {
                suppressed.insert(edge_index);
            }
        } else if !outgoing.is_empty() {
            for &edge_index in &outgoing {
                suppressed.insert(edge_index);
            }
        }

        let first_index = drafts[0];
        let last_index = *drafts.last().expect("drafts group is non-empty");
        let first_id = &lineage.nodes[first_index].tdoc_number;
        let last_id = &lineage.nodes[last_index].tdoc_number;

        let mut first_segments: Vec<usize> = Vec::new();
        if has_incoming {
            for &edge_index in &incoming {
                let mut segment = base_edges[edge_index].clone();
                segment.target = first_id.clone();
                segment.emails.clear();
                let added_index = added.len();
                added.push(segment);
                first_segments.push(added_index);
            }
        } else {
            let segment = draft_link(tdoc, first_id);
            let added_index = added.len();
            added.push(segment);
            first_segments.push(added_index);
        }

        let mut draft_segments: Vec<usize> = Vec::new();
        for index in 1..drafts.len() {
            let source = &lineage.nodes[drafts[index - 1]].tdoc_number;
            let target = &lineage.nodes[drafts[index]].tdoc_number;
            let segment = draft_link(source, target);
            let added_index = added.len();
            added.push(segment);
            draft_segments.push(added_index);
        }

        let draft_moments: Vec<String> = drafts
            .iter()
            .map(|&index| node_moment(Some(&lineage.nodes[index])))
            .collect();

        if has_incoming {
            let mut last_segment = base_edges[incoming[0]].clone();
            last_segment.source = last_id.clone();
            last_segment.target = tdoc.clone();
            last_segment.emails.clear();
            let last_segment_index = added.len();
            added.push(last_segment);

            for (index, &edge_index) in incoming.iter().enumerate() {
                let edge = &base_edges[edge_index];
                let source_node = by_id
                    .get(edge.source.as_str())
                    .map(|&node_index| &lineage.nodes[node_index]);
                let mut moments = Vec::with_capacity(draft_moments.len() + 2);
                moments.push(node_moment(source_node));
                moments.extend(draft_moments.iter().cloned());
                moments.push(node_moment(tdoc_node));
                let buckets = distribute_mails(&edge.emails, &moments);
                let bucket_count = buckets.len();
                for (bucket_index, bucket) in buckets.into_iter().enumerate() {
                    let target_index = if bucket_index == 0 {
                        first_segments[index]
                    } else if bucket_index + 1 == bucket_count {
                        last_segment_index
                    } else {
                        draft_segments[bucket_index - 1]
                    };
                    added[target_index].emails.extend(bucket);
                }
            }
        } else if !outgoing.is_empty() {
            for &edge_index in &outgoing {
                let edge = &base_edges[edge_index];
                let mut last_segment = edge.clone();
                last_segment.source = last_id.clone();
                last_segment.emails.clear();
                let last_segment_index = added.len();
                added.push(last_segment);
                let target_node = by_id
                    .get(edge.target.as_str())
                    .map(|&node_index| &lineage.nodes[node_index]);
                let mut moments = Vec::with_capacity(draft_moments.len() + 2);
                moments.push(node_moment(tdoc_node));
                moments.extend(draft_moments.iter().cloned());
                moments.push(node_moment(target_node));
                let buckets = distribute_mails(&edge.emails, &moments);
                let bucket_count = buckets.len();
                for (bucket_index, bucket) in buckets.into_iter().enumerate() {
                    let target_index = if bucket_index == 0 {
                        first_segments[0]
                    } else if bucket_index + 1 == bucket_count {
                        last_segment_index
                    } else {
                        draft_segments[bucket_index - 1]
                    };
                    added[target_index].emails.extend(bucket);
                }
            }
        }
    }

    let mut edges: Vec<LineageEdge> = base_edges
        .iter()
        .enumerate()
        .filter(|(index, _)| !suppressed.contains(index))
        .map(|(_, edge)| edge.clone())
        .collect();
    edges.extend(added);
    for edge in &mut edges {
        edge.emails.sort_by(|left, right| {
            mail_moment(left)
                .cmp(mail_moment(right))
                .then_with(|| left.id.cmp(&right.id))
        });
    }
    LineageResponse {
        nodes: lineage.nodes.clone(),
        edges,
    }
}
