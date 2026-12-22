//! JSON-RPC 2.0 and MCP wire types, constants and helpers.
//!
//! The server is transport-agnostic: every message is a `serde_json::Value`
//! and every response is serialized compactly as one JSON value. No logging or
//! I/O happens here.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// MCP server name reported in `initialize`.
pub const MCP_SERVER_NAME: &str = "SA3 MCP";

/// MCP server version reported in `initialize`.
pub const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Latest MCP protocol revision supported by this server.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// MCP protocol revisions this server accepts. A client requesting one of
/// these gets its requested version echoed back; any other/missing version
/// falls back to [`MCP_PROTOCOL_VERSION`] rather than failing.
pub const MCP_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Default server instructions returned from `initialize`.
pub const MCP_INSTRUCTIONS: &str = "This MCP server exposes document, meeting, and table tools. Use 'meetings' to get all SA3 meetings, 'table' for table generation, and 'search'/'fetch' as required by standards.";

/// JSON-RPC parse error code (`-32700`).
pub const PARSE_ERROR_CODE: i32 = -32700;
/// JSON-RPC invalid request error code (`-32600`).
pub const INVALID_REQUEST_CODE: i32 = -32600;
/// JSON-RPC method not found error code (`-32601`).
pub const METHOD_NOT_FOUND_CODE: i32 = -32601;
/// JSON-RPC invalid params error code (`-32602`).
pub const INVALID_PARAMS_CODE: i32 = -32602;
/// JSON-RPC internal error code (`-32603`).
pub const INTERNAL_ERROR_CODE: i32 = -32603;

/// JSON-RPC 2.0 request object.
///
/// `id: None` denotes a notification. Note that the server itself inspects the
/// raw JSON object so an explicit `"id": null` request is answered with
/// `"id": null` rather than being mistaken for a notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// Must be `"2.0"`.
    pub jsonrpc: String,
    /// Request id (string, number or null); absent for notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Method name.
    pub method: String,
    /// Optional structured parameters (object or array).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    /// JSON-RPC error code (for example [`INVALID_PARAMS_CODE`]).
    pub code: i32,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    /// Creates an error with the given code and message.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Attaches optional error data.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// Standard parse error (`-32700`).
    pub fn parse_error() -> Self {
        Self::new(PARSE_ERROR_CODE, "Parse error")
    }

    /// Standard invalid request error (`-32600`).
    pub fn invalid_request() -> Self {
        Self::new(INVALID_REQUEST_CODE, "Invalid Request")
    }

    /// Standard unknown method error (`-32601`).
    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND_CODE, "Method not found").with_data(json!(method))
    }

    /// Standard invalid params error (`-32602`).
    pub fn invalid_params(detail: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS_CODE, "Invalid params").with_data(json!(detail.into()))
    }

    /// Standard internal error (`-32603`).
    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR_CODE, "Internal error").with_data(json!(detail.into()))
    }
}

/// JSON-RPC 2.0 response object (exactly one of `result`/`error` is set).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Echoed request id, or `null` when it could not be determined.
    pub id: Value,
    /// Successful result payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error payload for failed requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Builds a successful response echoing `id`.
    pub fn result(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error response echoing `id`.
    pub fn error(id: Value, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(error),
        }
    }

    /// Converts the response into a JSON value.
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "jsonrpc": JSONRPC_VERSION,
                "id": Value::Null,
                "error": {
                    "code": INTERNAL_ERROR_CODE,
                    "message": "Internal error",
                }
            })
        })
    }
}

/// JSON-RPC parse error response value with `id: null`.
pub fn parse_error_response() -> Value {
    JsonRpcResponse::error(Value::Null, JsonRpcError::parse_error()).into_value()
}

/// Serializes a JSON-RPC value as compact single-line JSON.
pub fn encode_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal error"}}"#
            .to_owned()
    })
}

/// MCP tool definition returned by `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Tool name used in `tools/call`.
    pub name: String,
    /// Human-readable tool description.
    pub description: String,
    /// JSON Schema describing the tool arguments (`inputSchema` on the wire).
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

impl ToolDefinition {
    /// Creates a tool definition.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
        }
    }
}

/// MCP tool result content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ToolContent {
    /// Plain text content block.
    Text {
        /// Text payload.
        text: String,
    },
    /// Base64-encoded image content block.
    Image {
        /// Base64 image data.
        data: String,
        /// Image MIME type.
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// Embedded resource content block.
    Resource {
        /// Resource descriptor (`uri`, `mimeType`, `text`/`blob`).
        resource: Value,
    },
}

impl ToolContent {
    /// Creates a text content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// MCP `tools/call` result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallResult {
    /// Content blocks returned to the client.
    pub content: Vec<ToolContent>,
    /// Whether the tool execution reported an error (`isError` on the wire).
    #[serde(rename = "isError")]
    pub is_error: bool,
    /// Optional structured machine-readable result (`structuredContent`).
    #[serde(
        rename = "structuredContent",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub structured_content: Option<Value>,
}

impl ToolCallResult {
    /// Successful result with one text content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::text(text)],
            is_error: false,
            structured_content: None,
        }
    }

    /// Successful result with pretty-printed JSON text and
    /// `structuredContent` carrying the same JSON value.
    pub fn json(value: Value) -> Self {
        let text = serde_json::to_string_pretty(&value).unwrap_or_default();
        Self {
            content: vec![ToolContent::text(text)],
            is_error: false,
            structured_content: Some(value),
        }
    }

    /// Successful result with a text block and explicit structured content.
    pub fn structured(text: impl Into<String>, structured_content: Value) -> Self {
        Self {
            content: vec![ToolContent::text(text)],
            is_error: false,
            structured_content: Some(structured_content),
        }
    }

    /// Tool-level error result (`isError: true`) with one text content block.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::text(message)],
            is_error: true,
            structured_content: None,
        }
    }

    /// Attaches `structuredContent` to this result.
    pub fn with_structured_content(mut self, structured_content: Value) -> Self {
        self.structured_content = Some(structured_content);
        self
    }
}
