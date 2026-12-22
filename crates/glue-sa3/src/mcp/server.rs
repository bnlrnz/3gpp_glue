//! Transport-agnostic MCP JSON-RPC 2.0 server and tool backend seam.
//!
//! # Protocol behavior
//!
//! * `initialize` echoes a client `protocolVersion` when it is one of
//!   [`MCP_SUPPORTED_PROTOCOL_VERSIONS`]; missing, null or unknown versions
//!   fall back to [`MCP_PROTOCOL_VERSION`] instead of failing. A non-string
//!   `protocolVersion` is invalid params (`-32602`).
//! * Requests with no `id` member are notifications: they never produce a
//!   response (including `notifications/initialized`, `notifications/cancelled`
//!   and unknown methods). An explicit `"id": null` is a request and is echoed
//!   as `null`.
//! * Batch arrays are supported per JSON-RPC 2.0: each element is handled as
//!   one message, notifications are omitted from the response array, an empty
//!   batch yields one `-32600` error, and an all-notification batch yields no
//!   response. A nested array element is an invalid request.
//! * Unknown tools (and tool backends reporting [`McpToolError::InvalidParams`])
//!   return JSON-RPC `-32602`; tool execution failures
//!   ([`McpToolError::Tool`]) return a successful JSON-RPC result whose
//!   `isError` flag is true; [`McpToolError::Internal`] maps to `-32603`.
//! * No stdout, stderr or logging is performed by this module.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::mcp::protocol::{
    encode_value, parse_error_response, JsonRpcError, JsonRpcResponse, ToolCallResult,
    ToolDefinition, JSONRPC_VERSION, MCP_INSTRUCTIONS, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME,
    MCP_SERVER_VERSION, MCP_SUPPORTED_PROTOCOL_VERSIONS,
};

/// Errors a tool backend can report to the protocol layer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpToolError {
    /// Invalid arguments or unknown tool: maps to JSON-RPC `-32602`.
    #[error("{0}")]
    InvalidParams(String),
    /// Tool execution failure: maps to a tool result with `isError: true`.
    #[error("{0}")]
    Tool(String),
    /// Internal backend failure: maps to JSON-RPC `-32603`.
    #[error("{0}")]
    Internal(String),
}

/// Tool backend seam consumed by [`McpServer`].
///
/// Implementations list their tool definitions and execute calls. `arguments`
/// is always a JSON object (defaulting to `{}` when the request omits
/// `arguments`).
pub trait McpToolBackend: Send + Sync {
    /// Returns the tools exposed by `tools/list`.
    fn list_tools(&self) -> Vec<ToolDefinition>;

    /// Executes one `tools/call` invocation.
    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolCallResult, McpToolError>;
}

/// Backend with no tools (`tools/list` returns `[]`, every call is unknown).
///
/// Kept as a neutral empty backend for tests and callers that do not need the
/// SA3 tools; `glue mcp` uses [`crate::mcp::Sa3ToolBackend`].
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyToolBackend;

impl McpToolBackend for EmptyToolBackend {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    fn call_tool(&self, name: &str, _arguments: &Value) -> Result<ToolCallResult, McpToolError> {
        Err(McpToolError::InvalidParams(format!(
            "unknown tool `{name}`"
        )))
    }
}

type ToolHandler = dyn Fn(&Value) -> Result<ToolCallResult, McpToolError> + Send + Sync;

/// In-memory registry of tools for building an [`McpToolBackend`].
///
/// Register tool definitions with closures calling typed operations; unknown
/// tool names return [`McpToolError::InvalidParams`] (JSON-RPC `-32602`).
#[derive(Default)]
pub struct ToolRegistry {
    entries: Vec<(ToolDefinition, Box<ToolHandler>)>,
}

impl ToolRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool definition and its synchronous handler.
    pub fn register<F>(&mut self, definition: ToolDefinition, handler: F) -> &mut Self
    where
        F: Fn(&Value) -> Result<ToolCallResult, McpToolError> + Send + Sync + 'static,
    {
        self.entries.push((definition, Box::new(handler)));
        self
    }

    /// Number of registered tools.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no tools are registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl McpToolBackend for ToolRegistry {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        self.entries
            .iter()
            .map(|(definition, _)| definition.clone())
            .collect()
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
        match self
            .entries
            .iter()
            .find(|(definition, _)| definition.name == name)
        {
            Some((_, handler)) => handler(arguments),
            None => Err(McpToolError::InvalidParams(format!(
                "unknown tool `{name}`"
            ))),
        }
    }
}

/// Synchronous, transport-agnostic MCP JSON-RPC 2.0 server.
///
/// Cloneable and `Send + Sync` so HTTP adapters can share it as axum state.
#[derive(Clone)]
pub struct McpServer {
    backend: Arc<dyn McpToolBackend>,
    server_name: String,
    server_version: String,
    instructions: String,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServer")
            .field("server_name", &self.server_name)
            .field("server_version", &self.server_version)
            .finish_non_exhaustive()
    }
}

impl McpServer {
    /// Creates a server backed by `backend`.
    pub fn new(backend: impl McpToolBackend + 'static) -> Self {
        Self::from_backend(Arc::new(backend))
    }

    /// Creates a server from a shared backend.
    pub fn from_backend(backend: Arc<dyn McpToolBackend>) -> Self {
        Self {
            backend,
            server_name: MCP_SERVER_NAME.to_owned(),
            server_version: MCP_SERVER_VERSION.to_owned(),
            instructions: MCP_INSTRUCTIONS.to_owned(),
        }
    }

    /// Parses one JSON text message and returns a compact JSON response line.
    ///
    /// Parse failures return a `-32700` response with `id: null`; notifications
    /// return `None`. The returned string has no trailing newline.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(_) => return Some(encode_value(&parse_error_response())),
        };
        self.handle_message(&message)
            .map(|response| encode_value(&response))
    }

    /// Handles one parsed JSON value (single request or batch array).
    ///
    /// Returns `None` when the input only contained notifications.
    pub fn handle_message(&self, message: &Value) -> Option<Value> {
        match message {
            Value::Array(items) => self.handle_batch(items),
            other => self.handle_single(other),
        }
    }

    fn handle_batch(&self, items: &[Value]) -> Option<Value> {
        if items.is_empty() {
            return Some(
                JsonRpcResponse::error(
                    Value::Null,
                    JsonRpcError::invalid_request().with_data(json!("empty batch")),
                )
                .into_value(),
            );
        }
        let responses: Vec<Value> = items
            .iter()
            .filter_map(|item| self.handle_single(item))
            .collect();
        if responses.is_empty() {
            None
        } else {
            Some(Value::Array(responses))
        }
    }

    fn handle_single(&self, message: &Value) -> Option<Value> {
        let Some(object) = message.as_object() else {
            return Some(error_response(
                Value::Null,
                JsonRpcError::invalid_request().with_data(json!("expected a JSON object")),
            ));
        };

        let raw_id = object.get("id");
        let id = match raw_id {
            Some(value) if is_valid_id(value) => Some(value.clone()),
            Some(_) => {
                return Some(error_response(
                    Value::Null,
                    JsonRpcError::invalid_request().with_data(json!("invalid request id")),
                ));
            }
            None => None,
        };
        let error_id = id.clone().unwrap_or(Value::Null);

        if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Some(error_response(
                error_id,
                JsonRpcError::invalid_request().with_data(json!("jsonrpc must be \"2.0\"")),
            ));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(error_response(
                error_id,
                JsonRpcError::invalid_request().with_data(json!("method must be a string")),
            ));
        };
        let params = object.get("params");
        if let Some(params) = params {
            if !params.is_object() && !params.is_array() {
                return Some(error_response(
                    error_id,
                    JsonRpcError::invalid_request()
                        .with_data(json!("params must be an object or array")),
                ));
            }
        }

        // A structurally valid message without an `id` member is a
        // notification: process nothing and never reply.
        let id = id?;
        Some(self.dispatch(id, method, params))
    }

    fn dispatch(&self, id: Value, method: &str, params: Option<&Value>) -> Value {
        match method {
            "initialize" => match self.initialize(params) {
                Ok(result) => JsonRpcResponse::result(id, result).into_value(),
                Err(error) => JsonRpcResponse::error(id, error).into_value(),
            },
            "notifications/initialized" | "notifications/cancelled" => {
                if let Some(error) = reject_array_params(params) {
                    return JsonRpcResponse::error(id, error).into_value();
                }
                JsonRpcResponse::result(id, json!({})).into_value()
            }
            "ping" => {
                if let Some(error) = reject_array_params(params) {
                    return JsonRpcResponse::error(id, error).into_value();
                }
                JsonRpcResponse::result(id, json!({})).into_value()
            }
            "tools/list" => {
                if let Some(error) = reject_array_params(params) {
                    return JsonRpcResponse::error(id, error).into_value();
                }
                let tools = self.backend.list_tools();
                JsonRpcResponse::result(id, json!({ "tools": tools })).into_value()
            }
            "tools/call" => self.tools_call(id, params),
            other => JsonRpcResponse::error(id, JsonRpcError::method_not_found(other)).into_value(),
        }
    }

    fn initialize(&self, params: Option<&Value>) -> Result<Value, JsonRpcError> {
        let requested = match params {
            None => None,
            Some(Value::Object(object)) => match object.get("protocolVersion") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.as_str()),
                Some(_) => {
                    return Err(JsonRpcError::invalid_params(
                        "`protocolVersion` must be a string",
                    ));
                }
            },
            Some(_) => {
                return Err(JsonRpcError::invalid_params(
                    "initialize params must be an object",
                ));
            }
        };
        let protocol_version = match requested {
            Some(version) if MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => {
                version.to_owned()
            }
            _ => MCP_PROTOCOL_VERSION.to_owned(),
        };
        Ok(json!({
            "protocolVersion": protocol_version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": self.server_name,
                "version": self.server_version,
            },
            "instructions": self.instructions,
        }))
    }

    fn tools_call(&self, id: Value, params: Option<&Value>) -> Value {
        let Some(Value::Object(object)) = params else {
            return error_response(
                id,
                JsonRpcError::invalid_params("tools/call requires an object params with `name`"),
            );
        };
        let Some(name) = object.get("name").and_then(Value::as_str) else {
            return error_response(
                id,
                JsonRpcError::invalid_params("tools/call requires a string `name`"),
            );
        };
        if name.trim().is_empty() {
            return error_response(
                id,
                JsonRpcError::invalid_params("tool `name` must not be empty"),
            );
        }
        let arguments = match object.get("arguments") {
            None => json!({}),
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => {
                return error_response(
                    id,
                    JsonRpcError::invalid_params("`arguments` must be an object"),
                );
            }
        };
        match self.backend.call_tool(name, &arguments) {
            Ok(result) => match serde_json::to_value(result) {
                Ok(value) => JsonRpcResponse::result(id, value).into_value(),
                Err(error) => error_response(id, JsonRpcError::internal(error.to_string())),
            },
            Err(McpToolError::InvalidParams(message)) => {
                error_response(id, JsonRpcError::invalid_params(message))
            }
            Err(McpToolError::Tool(message)) => {
                match serde_json::to_value(ToolCallResult::error(message)) {
                    Ok(value) => JsonRpcResponse::result(id, value).into_value(),
                    Err(error) => error_response(id, JsonRpcError::internal(error.to_string())),
                }
            }
            Err(McpToolError::Internal(message)) => {
                error_response(id, JsonRpcError::internal(message))
            }
        }
    }
}

fn error_response(id: Value, error: JsonRpcError) -> Value {
    JsonRpcResponse::error(id, error).into_value()
}

fn is_valid_id(value: &Value) -> bool {
    matches!(value, Value::Null | Value::String(_) | Value::Number(_))
}

fn reject_array_params(params: Option<&Value>) -> Option<JsonRpcError> {
    match params {
        Some(Value::Array(_)) => Some(JsonRpcError::invalid_params("params must be an object")),
        _ => None,
    }
}
