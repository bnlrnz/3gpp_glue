//! Real SA3 MCP tools over the [`Sa3Runtime`] typed operations.
//!
//! [`Sa3ToolBackend`] registers four tools in stable order: `meetings`,
//! `table`, `search` and `fetch`. Every tool validates its JSON arguments
//! against the same shape advertised in `tools/list`:
//!
//! * Structural argument errors (non-object arguments, unknown properties,
//!   missing required fields, wrong JSON types or out-of-range limits) return
//!   [`McpToolError::InvalidParams`], which the protocol core maps to JSON-RPC
//!   `-32602`.
//! * Runtime/domain failures return a [`ToolCallResult`] with `isError: true`
//!   and deterministic compact JSON text (also mirrored in
//!   `structuredContent`). No handler panics or contacts the network for
//!   `table`, `search` or `fetch`.
//!
//! Tool input/output decisions:
//!
//! * `meetings` accepts optional `limit` (`>= 0`, default 20, `0` = all) and
//!   `refresh` (default false). Without `refresh` it calls
//!   `Sa3Runtime::list_meetings(true, limit)`; with `refresh` it calls the
//!   persisted `Sa3Runtime::refresh_meetings(limit, now)` operation. Success is
//!   the legacy `{"meetings":["TSGS3_..."]}` shape. Errors use the legacy
//!   `{"meetings":[],"error":"..."}` shape with `isError: true`.
//! * `table` requires `meeting_number` (integer or folder-name string) and
//!   accepts optional `filter` (string, default empty). The meeting identifier
//!   is resolved with the runtime archive selection rules, then rows are
//!   filtered with `Sa3Runtime::filter_rows` over the selected or cached index
//!   only (no network). An empty result returns the legacy error
//!   `{"table":"Error: No documents found matching criteria"}` with
//!   `isError: true`. The table uses title `Filtered Contributions`, selection
//!   `All`, `Filtered` context, and the raw filter as `filter_params` (empty or
//!   whitespace-only renders `Filter: None`). The generation timestamp is the
//!   current UTC time at offset `+00:00`. Success is `{"table":"<markdown>"}`;
//!   all execution errors use `{"table":"Error: <message>"}` with
//!   `isError: true`.
//! * `search` requires `query` and accepts optional `meeting` and `limit`
//!   (`1..=100`, default 20). It calls `Sa3Runtime::search_tdocs` over the
//!   selected or explicitly named cached index (never the network) and returns
//!   `{"results":[SearchResult...]}`; each result carries the legacy `id`,
//!   `title`, `text`, `url` keys plus meeting/TDoc metadata. Empty queries or
//!   no matches return `{"results":[]}`. Runtime errors return
//!   `{"results":[],"error":"..."}` with `isError: true`.
//! * `fetch` requires `id` and accepts optional `meeting`. It calls
//!   `Sa3Runtime::fetch_tdoc` over the selected or explicitly named cached
//!   index (never the network) and returns the `FetchOutcome` JSON object with
//!   the legacy `id`, `title`, `text`, `url` keys plus metadata and artifact
//!   fields (`artifact_available`, `artifact_filename`, `artifact_path`).
//!   Not-found/invalid requests return `{"error":"..."}` with `isError: true`.
//!
//! Text content is compact JSON (deterministic) and successful/error JSON
//! objects are mirrored in `structuredContent`.

use std::time::SystemTime;

use chrono::{DateTime, FixedOffset, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::mcp::protocol::{ToolCallResult, ToolDefinition};
use crate::mcp::server::{McpToolBackend, McpToolError, ToolRegistry};
use crate::operations::{
    FetchRequest, SearchRequest, SearchResult, TableRequest, DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT,
};
use crate::runtime::{bounded_message, Sa3Runtime};
use crate::table::{TableContext, TableSelection};

/// Default `meetings` tool result limit.
pub const DEFAULT_MEETINGS_LIMIT: usize = 20;

/// Stable tool names exposed by `tools/list`, in deterministic order.
pub const SA3_TOOL_NAMES: [&str; 4] = ["meetings", "table", "search", "fetch"];

/// Tool definition for `meetings`.
fn meetings_definition() -> ToolDefinition {
    ToolDefinition::new(
        "meetings",
        "\
List all available 3GPP SA3 meetings.

Returns meeting names and numbers from the SA3 meeting archive cache or remote listing (GET /meetings equivalent).
Use the returned meeting name/number for subsequent filters and table queries.

Example usage:
• \"Show me all SA3 meetings\"
• \"List available meetings\"

Optional arguments: limit (integer >= 0, default 20; 0 returns all) and refresh (boolean, default false) to refresh the archive listing first.",
        json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                    "default": DEFAULT_MEETINGS_LIMIT,
                    "description": "Maximum number of meetings to return (0 returns all; default 20)."
                },
                "refresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Refresh the meeting list from the archive before returning it."
                }
            },
            "additionalProperties": false
        }),
    )
}

/// Tool definition for `table`.
fn table_definition() -> ToolDefinition {
    ToolDefinition::new(
        "table",
        "\
Generate a markdown table of filtered 3GPP SA3 meeting documents.
Usage: Provide a meeting number (e.g., 124) or full meeting folder name and a filter using the advanced SA3 filter syntax.
Enhanced Boolean Filtering Examples:
• Simple: title=SCAS,Nokia agenda_desc=\"Security Assurance\"
• Boolean AND: title=SCAS & source=Nokia
• Complex: title=\"Machine Learning\" | agenda_desc=\"Network Slicing\" & source=Nokia
• agenda=1,2,3
• type=CR,LS,discussion
• release=Rel-18,Rel-19
Boolean Operators:
• & (AND): title=SCAS & source=Nokia
• | (OR): title=SCAS | agenda_desc=\"Security Assurance\"
• ~ (NOT): source=~Femto
Filters cannot use brackets or parentheses. Be redundant, if necessary and write out all the statements.
Filter keywords after the = are case insensitive.
Use quotes for multi-word values (e.g. title=\"Security Assurance\").
e.g. not possible: (title=SCAS | title=FEMTO) & source=bsi
should be: title=SCAS & source=bsi | title=FEMTO & source=bsi
Returns a markdown table as plain text in JSON {\"table\": \"...\"}.",
        json!({
            "type": "object",
            "properties": {
                "meeting_number": {
                    "type": ["integer", "string"],
                    "minimum": 0,
                    "description": "SA3 meeting number (e.g. 124) or full meeting folder name (e.g. TSGS3_124_...)."
                },
                "filter": {
                    "type": "string",
                    "default": "",
                    "description": "Legacy SA3 filter expression; an empty filter matches all documents."
                }
            },
            "required": ["meeting_number"],
            "additionalProperties": false
        }),
    )
}

/// Tool definition for `search`.
fn search_definition() -> ToolDefinition {
    ToolDefinition::new(
        "search",
        "\
Search SA3 meeting TDoc metadata in the selected meeting or an explicitly named cached meeting index (no network access).
Matches case-insensitively across TDoc, title, source, spec, agenda, related WIs, type, release and status fields.
Returns {\"results\": [...]} with the legacy id, title, text and url keys plus TDoc metadata, ordered deterministically and limited to 1..100 results (default 20).",
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Case-insensitive text to search for."
                },
                "meeting": {
                    "type": "string",
                    "description": "Optional meeting identifier (number or folder name); searches only the selected or cached index and never contacts the network."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SEARCH_LIMIT,
                    "default": DEFAULT_SEARCH_LIMIT,
                    "description": "Maximum number of results to return (1-100, default 20)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    )
}

/// Tool definition for `fetch`.
fn fetch_definition() -> ToolDefinition {
    ToolDefinition::new(
        "fetch",
        "\
Fetch one SA3 TDoc metadata record by id from the selected meeting or an explicitly named cached meeting index (no network access).
Returns the TDoc id, title, metadata text, public HTTPS URL, TDoc metadata and local artifact availability.",
        json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "TDoc id to fetch (matched case-insensitively after trimming)."
                },
                "meeting": {
                    "type": "string",
                    "description": "Optional meeting identifier (number or folder name); uses only the selected or cached index and never contacts the network."
                }
            },
            "required": ["id"],
            "additionalProperties": false
        }),
    )
}

/// Returns the SA3 MCP tool definitions in stable `tools/list` order.
pub fn sa3_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        meetings_definition(),
        table_definition(),
        search_definition(),
        fetch_definition(),
    ]
}

/// Builds a [`ToolRegistry`] with the real SA3 tools bound to `runtime`.
pub fn build_tool_registry(runtime: Sa3Runtime) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    let meetings_runtime = runtime.clone();
    registry.register(meetings_definition(), move |arguments| {
        handle_meetings(&meetings_runtime, arguments)
    });
    let table_runtime = runtime.clone();
    registry.register(table_definition(), move |arguments| {
        handle_table(&table_runtime, arguments)
    });
    let search_runtime = runtime.clone();
    registry.register(search_definition(), move |arguments| {
        handle_search(&search_runtime, arguments)
    });
    registry.register(fetch_definition(), move |arguments| {
        handle_fetch(&runtime, arguments)
    });
    registry
}

/// [`McpToolBackend`] exposing the real SA3 `meetings`, `table`, `search` and
/// `fetch` tools over a [`Sa3Runtime`].
pub struct Sa3ToolBackend {
    tools: ToolRegistry,
}

impl Sa3ToolBackend {
    /// Creates the backend from a runtime; construction does not contact the
    /// network or mutate state.
    pub fn new(runtime: Sa3Runtime) -> Self {
        Self {
            tools: build_tool_registry(runtime),
        }
    }
}

impl McpToolBackend for Sa3ToolBackend {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        self.tools.list_tools()
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
        self.tools.call_tool(name, arguments)
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn handle_meetings(
    runtime: &Sa3Runtime,
    arguments: &Value,
) -> Result<ToolCallResult, McpToolError> {
    let args = arguments_object(arguments)?;
    reject_unknown(args, &["limit", "refresh"])?;
    let limit = parse_meetings_limit(args)?;
    let refresh = parse_optional_bool(args, "refresh")?.unwrap_or(false);
    let result = if refresh {
        runtime
            .refresh_meetings(limit, utc_now())
            .map(|outcome| outcome.outcome.meetings)
    } else {
        runtime.list_meetings(true, limit)
    };
    match result {
        Ok(meetings) => {
            let meetings = meetings.into_iter().map(|meeting| meeting.name).collect();
            Ok(success_result(&MeetingsResponse { meetings }))
        }
        Err(error) => Ok(error_result(&MeetingsErrorResponse {
            meetings: Vec::new(),
            error: bounded_message(&error.to_string()),
        })),
    }
}

fn handle_table(runtime: &Sa3Runtime, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
    let args = arguments_object(arguments)?;
    reject_unknown(args, &["meeting_number", "filter"])?;
    let meeting_number = parse_meeting_number(args)?;
    let filter = parse_optional_string(args, "filter")?;
    let filter_text = filter.clone().unwrap_or_default();

    // Runtime archive selection resolves full folder names directly and bare
    // meeting numbers against the cached meeting list; it never contacts the
    // remote archive.
    let meeting = match runtime.archive().select_meeting(&meeting_number) {
        Ok(selected) => selected.meeting.name,
        Err(error) => return Ok(table_error_result(&bounded_message(&error.to_string()))),
    };
    let rows = match runtime.filter_rows(Some(&meeting), &filter_text) {
        Ok(outcome) => outcome.rows,
        Err(error) => return Ok(table_error_result(&bounded_message(&error.to_string()))),
    };
    if rows.is_empty() {
        return Ok(table_error_result("No documents found matching criteria"));
    }

    let mut request = TableRequest::for_meeting(&meeting);
    request.filter = filter.filter(|value| !value.trim().is_empty());
    request.selection = TableSelection::All;
    request.title = Some("Filtered Contributions".to_owned());
    request.context = Some(TableContext::Filtered);
    match runtime.render_table_markdown(&request, utc_now_fixed_offset()) {
        Ok(markdown) => Ok(success_result(&TableResponse { table: markdown })),
        Err(error) => Ok(table_error_result(&bounded_message(&error.to_string()))),
    }
}

fn handle_search(runtime: &Sa3Runtime, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
    let args = arguments_object(arguments)?;
    reject_unknown(args, &["query", "meeting", "limit"])?;
    let query = required_string(args, "query")?;
    let meeting = parse_optional_string(args, "meeting")?;
    let limit = parse_search_limit(args)?;
    let request = SearchRequest {
        query,
        meeting,
        limit,
    };
    match runtime.search_tdocs(&request) {
        Ok(outcome) => Ok(success_result(&SearchResponse {
            results: outcome.results,
        })),
        Err(error) => Ok(error_result(&SearchErrorResponse {
            results: Vec::new(),
            error: bounded_message(&error.to_string()),
        })),
    }
}

fn handle_fetch(runtime: &Sa3Runtime, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
    let args = arguments_object(arguments)?;
    reject_unknown(args, &["id", "meeting"])?;
    let id = required_string(args, "id")?;
    let meeting = parse_optional_string(args, "meeting")?;
    let request = FetchRequest { id, meeting };
    match runtime.fetch_tdoc(&request) {
        Ok(outcome) => Ok(success_result(&outcome)),
        Err(error) => Ok(error_result(&ErrorResponse {
            error: bounded_message(&error.to_string()),
        })),
    }
}

// ---------------------------------------------------------------------------
// Response shapes
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct MeetingsResponse {
    meetings: Vec<String>,
}

#[derive(Serialize)]
struct MeetingsErrorResponse {
    meetings: Vec<String>,
    error: String,
}

#[derive(Serialize)]
struct TableResponse {
    table: String,
}

#[derive(Serialize)]
struct SearchResponse {
    results: Vec<SearchResult>,
}

#[derive(Serialize)]
struct SearchErrorResponse {
    results: Vec<SearchResult>,
    error: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn table_error_result(message: &str) -> ToolCallResult {
    error_result(&TableResponse {
        table: format!("Error: {message}"),
    })
}

fn success_result<T: Serialize>(value: &T) -> ToolCallResult {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    let structured = serde_json::to_value(value).unwrap_or(Value::Null);
    ToolCallResult::structured(text, structured)
}

fn error_result<T: Serialize>(value: &T) -> ToolCallResult {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    let structured = serde_json::to_value(value).unwrap_or(Value::Null);
    ToolCallResult::error(text).with_structured_content(structured)
}

// ---------------------------------------------------------------------------
// Argument validation
// ---------------------------------------------------------------------------

fn invalid(message: impl Into<String>) -> McpToolError {
    McpToolError::InvalidParams(message.into())
}

fn arguments_object(arguments: &Value) -> Result<&Map<String, Value>, McpToolError> {
    arguments
        .as_object()
        .ok_or_else(|| invalid("tool arguments must be a JSON object"))
}

fn reject_unknown(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), McpToolError> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(format!("unknown argument `{key}`")));
        }
    }
    Ok(())
}

fn required_string(args: &Map<String, Value>, name: &str) -> Result<String, McpToolError> {
    match args.get(name) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid(format!("`{name}` must be a string"))),
        None => Err(invalid(format!("missing required argument `{name}`"))),
    }
}

fn parse_optional_string(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<String>, McpToolError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid(format!("`{name}` must be a string"))),
    }
}

fn parse_optional_bool(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<bool>, McpToolError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("`{name}` must be a boolean"))),
    }
}

fn parse_meeting_number(args: &Map<String, Value>) -> Result<String, McpToolError> {
    match args.get("meeting_number") {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                if value < 0 {
                    return Err(invalid(
                        "`meeting_number` must be a non-negative integer or a meeting folder name",
                    ));
                }
                Ok(value.to_string())
            } else if let Some(value) = number.as_u64() {
                Ok(value.to_string())
            } else {
                Err(invalid(
                    "`meeting_number` must be an integer or a meeting folder name",
                ))
            }
        }
        Some(_) => Err(invalid(
            "`meeting_number` must be an integer or a meeting folder name",
        )),
        None => Err(invalid("missing required argument `meeting_number`")),
    }
}

fn parse_meetings_limit(args: &Map<String, Value>) -> Result<usize, McpToolError> {
    match args.get("limit") {
        None => Ok(DEFAULT_MEETINGS_LIMIT),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) => usize::try_from(value).map_err(|_| invalid("`limit` is too large")),
            None => Err(invalid("`limit` must be a non-negative integer")),
        },
        Some(_) => Err(invalid("`limit` must be a non-negative integer")),
    }
}

fn parse_search_limit(args: &Map<String, Value>) -> Result<Option<usize>, McpToolError> {
    match args.get("limit") {
        None => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value)
                if (1..=u64::try_from(MAX_SEARCH_LIMIT).unwrap_or(u64::MAX)).contains(&value) =>
            {
                usize::try_from(value)
                    .map(Some)
                    .map_err(|_| invalid("`limit` is too large"))
            }
            _ => Err(invalid(format!(
                "`limit` must be an integer between 1 and {MAX_SEARCH_LIMIT}"
            ))),
        },
        Some(_) => Err(invalid(format!(
            "`limit` must be an integer between 1 and {MAX_SEARCH_LIMIT}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Time helpers
// ---------------------------------------------------------------------------

fn utc_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(SystemTime::now())
}

fn utc_now_fixed_offset() -> DateTime<FixedOffset> {
    let offset = FixedOffset::east_opt(0).expect("UTC offset is valid");
    utc_now().with_timezone(&offset)
}
