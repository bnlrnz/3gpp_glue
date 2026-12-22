//! MCP JSON-RPC 2.0 protocol/transport core for SA3.
//!
//! This module is pure synchronous Rust over `serde_json::Value` with no
//! async, HTTP, filesystem or stdout/stderr side effects. Transport adapters
//! (`glue mcp` stdio and optional loopback HTTP) live in `glue-cli` and use
//! [`McpServer::handle_line`] / [`McpServer::handle_message`].
//!
//! Tool implementations live behind the [`McpToolBackend`] trait or the
//! closure-based [`ToolRegistry`]. S5-14 ships [`EmptyToolBackend`] (an empty
//! tool list) so S5-15 can register the real `meetings`, `table`, `search` and
//! `fetch` tools without changing the protocol core.
//!
//! See [`server`] for documented protocol decisions (version negotiation,
//! notifications, batches, unknown tools and error mapping).

pub mod protocol;
pub mod server;

pub use protocol::{
    encode_value, parse_error_response, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
    ToolCallResult, ToolContent, ToolDefinition, INTERNAL_ERROR_CODE, INVALID_PARAMS_CODE,
    INVALID_REQUEST_CODE, JSONRPC_VERSION, MCP_INSTRUCTIONS, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME,
    MCP_SERVER_VERSION, MCP_SUPPORTED_PROTOCOL_VERSIONS, METHOD_NOT_FOUND_CODE, PARSE_ERROR_CODE,
};
pub use server::{EmptyToolBackend, McpServer, McpToolBackend, McpToolError, ToolRegistry};
