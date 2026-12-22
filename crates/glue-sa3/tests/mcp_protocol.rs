//! S5-14 MCP JSON-RPC 2.0 protocol core tests.
//!
//! These tests exercise the pure synchronous `glue_sa3::mcp` server over
//! `serde_json::Value` and `handle_line`; no transport, stdout or network is
//! involved.

use std::sync::{Arc, Mutex};

use glue_sa3::mcp::{
    EmptyToolBackend, JsonRpcRequest, McpServer, McpToolBackend, McpToolError, ToolCallResult,
    ToolContent, ToolDefinition, ToolRegistry, INTERNAL_ERROR_CODE, INVALID_PARAMS_CODE,
    INVALID_REQUEST_CODE, JSONRPC_VERSION, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME,
    METHOD_NOT_FOUND_CODE, PARSE_ERROR_CODE,
};
use serde_json::{json, Value};

type RecordedCalls = Arc<Mutex<Vec<(String, Value)>>>;

struct TestBackend {
    calls: RecordedCalls,
}

impl TestBackend {
    fn new() -> (Self, RecordedCalls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl McpToolBackend for TestBackend {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(
                "echo",
                "Echo text",
                json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"]
                }),
            ),
            ToolDefinition::new("fail", "Tool failure", json!({ "type": "object" })),
            ToolDefinition::new("bad", "Invalid params", json!({ "type": "object" })),
            ToolDefinition::new("boom", "Internal error", json!({ "type": "object" })),
        ]
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
        self.calls
            .lock()
            .expect("calls mutex")
            .push((name.to_owned(), arguments.clone()));
        match name {
            "echo" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(ToolCallResult::structured(
                    format!("echo:{text}"),
                    json!({ "echo": text }),
                ))
            }
            "fail" => Ok(ToolCallResult::error("tool failed")),
            "bad" => Err(McpToolError::InvalidParams("missing `text`".to_owned())),
            "boom" => Err(McpToolError::Internal("backend exploded".to_owned())),
            other => Err(McpToolError::InvalidParams(format!(
                "unknown tool `{other}`"
            ))),
        }
    }
}

fn test_server() -> (McpServer, RecordedCalls) {
    let (backend, calls) = TestBackend::new();
    (McpServer::new(backend), calls)
}

fn request(id: Value, method: &str, params: Option<Value>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("jsonrpc".to_owned(), json!(JSONRPC_VERSION));
    object.insert("id".to_owned(), id);
    object.insert("method".to_owned(), json!(method));
    if let Some(params) = params {
        object.insert("params".to_owned(), params);
    }
    Value::Object(object)
}

fn notification(method: &str, params: Option<Value>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("jsonrpc".to_owned(), json!(JSONRPC_VERSION));
    object.insert("method".to_owned(), json!(method));
    if let Some(params) = params {
        object.insert("params".to_owned(), params);
    }
    Value::Object(object)
}

fn error_code(response: &Value) -> i64 {
    response["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("response has no numeric error code: {response}"))
}

#[test]
fn initialize_negotiates_protocol_and_reports_server_info() {
    let (server, _calls) = test_server();

    for version in ["2025-06-18", "2025-03-26", "2024-11-05"] {
        let response = server
            .handle_message(&request(
                json!(1),
                "initialize",
                Some(json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } })),
            ))
            .expect("initialize response");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], version);
        assert_eq!(
            response["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        assert_eq!(response["result"]["serverInfo"]["name"], MCP_SERVER_NAME);
        assert_eq!(response["result"]["serverInfo"]["name"], "SA3 MCP");
        assert_eq!(
            response["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(response["result"]["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("meetings")));
    }

    // Unknown or missing client versions fall back to the latest supported
    // version instead of failing.
    for params in [
        Some(json!({ "protocolVersion": "1999-01-01" })),
        Some(json!({})),
        None,
        Some(json!({ "protocolVersion": null })),
    ] {
        let response = server
            .handle_message(&request(json!("init"), "initialize", params))
            .expect("initialize response");
        assert_eq!(response["id"], "init");
        assert_eq!(response["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(MCP_PROTOCOL_VERSION, "2025-06-18");
    }

    // Clearly invalid protocolVersion/params shapes are invalid params.
    let invalid_version = server
        .handle_message(&request(
            json!(2),
            "initialize",
            Some(json!({ "protocolVersion": 123 })),
        ))
        .expect("error response");
    assert_eq!(invalid_version["id"], 2);
    assert_eq!(error_code(&invalid_version), i64::from(INVALID_PARAMS_CODE));

    let array_params = server
        .handle_message(&request(
            json!(3),
            "initialize",
            Some(json!(["2025-06-18"])),
        ))
        .expect("error response");
    assert_eq!(array_params["id"], 3);
    assert_eq!(error_code(&array_params), i64::from(INVALID_PARAMS_CODE));
}

#[test]
fn notifications_produce_no_response_and_ids_echo_exactly() {
    let (server, _calls) = test_server();

    assert!(server
        .handle_message(&notification("notifications/initialized", None))
        .is_none());
    assert!(server
        .handle_message(&notification(
            "notifications/cancelled",
            Some(json!({ "requestId": 1 }))
        ))
        .is_none());
    assert!(server.handle_message(&notification("ping", None)).is_none());
    assert!(server
        .handle_message(&notification("no/such/method", None))
        .is_none());
    assert!(server
        .handle_message(&notification(
            "tools/call",
            Some(json!({ "name": "echo", "arguments": { "text": "x" } }))
        ))
        .is_none());

    // Request ids echo numbers, strings and explicit null exactly.
    for id in [json!(7), json!("request-42"), json!(null)] {
        let response = server
            .handle_message(&request(id.clone(), "ping", None))
            .expect("ping response");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        assert_eq!(response["result"], json!({}));
        assert!(response.get("error").is_none());
    }

    // Methods with an id still answer even though they are usually
    // notifications.
    for method in ["notifications/initialized", "notifications/cancelled"] {
        let response = server
            .handle_message(&request(json!(9), method, None))
            .expect("empty result");
        assert_eq!(response["id"], 9);
        assert_eq!(response["result"], json!({}));
    }
}

#[test]
fn handle_line_returns_compact_json_without_trailing_newline() {
    let (server, _calls) = test_server();
    let line = server
        .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        .expect("ping response");
    assert!(!line.contains('\n'));
    assert!(!line.contains('\r'));
    assert!(!line.contains(": "));
    let parsed: Value = serde_json::from_str(&line).expect("valid JSON");
    assert_eq!(serde_json::to_string(&parsed).expect("compact"), line);
    assert_eq!(parsed["result"], json!({}));

    assert!(server
        .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .is_none());
    assert!(server
        .handle_line(r#"{"jsonrpc":"2.0","method":"ping"}"#)
        .is_none());
}

#[test]
fn tools_list_exposes_definitions_and_empty_backend_has_no_tools() {
    let (server, _calls) = test_server();
    let response = server
        .handle_message(&request(json!(1), "tools/list", None))
        .expect("tools/list response");
    let tools = response["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["echo", "fail", "bad", "boom"]);
    assert_eq!(tools[0]["description"], "Echo text");
    assert_eq!(tools[0]["inputSchema"]["type"], "object");
    assert!(tools[0].get("input_schema").is_none());
    assert!(tools[0].get("inputSchema").is_some());

    let empty = McpServer::new(EmptyToolBackend);
    let response = empty
        .handle_message(&request(json!("e"), "tools/list", Some(json!({}))))
        .expect("empty tools/list response");
    assert_eq!(response["result"], json!({ "tools": [] }));

    let unknown = empty
        .handle_message(&request(
            json!(2),
            "tools/call",
            Some(json!({ "name": "meetings", "arguments": {} })),
        ))
        .expect("unknown tool response");
    assert_eq!(unknown["id"], 2);
    assert_eq!(error_code(&unknown), i64::from(INVALID_PARAMS_CODE));
}

#[test]
fn tool_registry_registers_tools_and_handles_unknown_names() {
    let mut registry = ToolRegistry::new();
    assert!(registry.is_empty());
    registry.register(
        ToolDefinition::new(
            "echo",
            "Echo text",
            json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
        ),
        |arguments| {
            let text = arguments
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(ToolCallResult::text(format!("echo:{text}")))
        },
    );
    assert_eq!(registry.len(), 1);
    let server = McpServer::new(registry);
    let listed = server
        .handle_message(&request(json!(1), "tools/list", None))
        .expect("list");
    assert_eq!(listed["result"]["tools"][0]["name"], "echo");

    let called = server
        .handle_message(&request(
            json!(2),
            "tools/call",
            Some(json!({ "name": "echo", "arguments": { "text": "hi" } })),
        ))
        .expect("call");
    assert_eq!(called["result"]["content"][0]["type"], "text");
    assert_eq!(called["result"]["content"][0]["text"], "echo:hi");
    assert_eq!(called["result"]["isError"], false);
    assert!(called["result"].get("structuredContent").is_none());

    let unknown = server
        .handle_message(&request(
            json!(3),
            "tools/call",
            Some(json!({ "name": "missing", "arguments": {} })),
        ))
        .expect("unknown tool error");
    assert_eq!(error_code(&unknown), i64::from(INVALID_PARAMS_CODE));
}

#[test]
fn tools_call_maps_results_and_backend_errors() {
    let (server, calls) = test_server();

    let response = server
        .handle_message(&request(
            json!(1),
            "tools/call",
            Some(json!({ "name": "echo", "arguments": { "text": "hello" } })),
        ))
        .expect("echo response");
    assert_eq!(response["result"]["content"][0]["type"], "text");
    assert_eq!(response["result"]["content"][0]["text"], "echo:hello");
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(
        response["result"]["structuredContent"],
        json!({ "echo": "hello" })
    );
    assert!(response.get("error").is_none());
    assert_eq!(
        calls.lock().expect("calls mutex").as_slice(),
        &[("echo".to_owned(), json!({ "text": "hello" }))]
    );

    // Omitted arguments default to `{}`.
    let defaults = server
        .handle_message(&request(
            json!(2),
            "tools/call",
            Some(json!({ "name": "echo" })),
        ))
        .expect("echo default response");
    assert_eq!(defaults["result"]["content"][0]["text"], "echo:");
    assert_eq!(
        defaults["result"]["structuredContent"],
        json!({ "echo": "" })
    );

    // Tool-level errors are successful JSON-RPC results with isError true.
    let failed = server
        .handle_message(&request(
            json!(3),
            "tools/call",
            Some(json!({ "name": "fail", "arguments": {} })),
        ))
        .expect("tool failure result");
    assert!(failed.get("error").is_none());
    assert_eq!(failed["result"]["isError"], true);
    assert_eq!(failed["result"]["content"][0]["type"], "text");
    assert_eq!(failed["result"]["content"][0]["text"], "tool failed");
    assert!(failed["result"].get("structuredContent").is_none());

    // Invalid params map to JSON-RPC -32602.
    let bad = server
        .handle_message(&request(
            json!(4),
            "tools/call",
            Some(json!({ "name": "bad", "arguments": {} })),
        ))
        .expect("invalid params response");
    assert_eq!(error_code(&bad), i64::from(INVALID_PARAMS_CODE));
    assert_eq!(bad["error"]["message"], "Invalid params");
    assert_eq!(bad["error"]["data"], "missing `text`");

    // Internal backend failures map to JSON-RPC -32603.
    let boom = server
        .handle_message(&request(
            json!(5),
            "tools/call",
            Some(json!({ "name": "boom", "arguments": {} })),
        ))
        .expect("internal error response");
    assert_eq!(error_code(&boom), i64::from(INTERNAL_ERROR_CODE));
    assert_eq!(boom["error"]["data"], "backend exploded");

    // Unknown tool returns JSON-RPC -32602 (documented choice).
    let unknown = server
        .handle_message(&request(
            json!(6),
            "tools/call",
            Some(json!({ "name": "nope", "arguments": {} })),
        ))
        .expect("unknown tool response");
    assert_eq!(error_code(&unknown), i64::from(INVALID_PARAMS_CODE));

    // Malformed tools/call params are invalid params.
    for params in [
        None,
        Some(json!([])),
        Some(json!({})),
        Some(json!({ "name": 7 })),
        Some(json!({ "name": "" })),
        Some(json!({ "name": "echo", "arguments": "not-an-object" })),
        Some(json!({ "name": "echo", "arguments": [] })),
        Some(json!({ "name": "echo", "arguments": null })),
    ] {
        let response = server
            .handle_message(&request(json!(7), "tools/call", params))
            .expect("invalid params response");
        assert_eq!(response["id"], 7);
        assert_eq!(
            error_code(&response),
            i64::from(INVALID_PARAMS_CODE),
            "params should be invalid: {response}"
        );
    }

    // Notifications never execute tools.
    let before = calls.lock().expect("calls mutex").len();
    assert!(server
        .handle_message(&notification(
            "tools/call",
            Some(json!({ "name": "echo", "arguments": { "text": "silent" } })),
        ))
        .is_none());
    assert_eq!(calls.lock().expect("calls mutex").len(), before);
}

#[test]
fn parse_invalid_request_and_unknown_method_errors() {
    let (server, _calls) = test_server();

    let parse_error = server
        .handle_line("{not json")
        .expect("parse error response");
    let parsed: Value = serde_json::from_str(&parse_error).expect("parse error JSON");
    assert_eq!(parsed["jsonrpc"], "2.0");
    assert_eq!(parsed["id"], Value::Null);
    assert_eq!(error_code(&parsed), i64::from(PARSE_ERROR_CODE));
    assert_eq!(parsed["error"]["message"], "Parse error");
    assert_eq!(
        parse_error,
        serde_json::to_string(&parsed).expect("compact")
    );
    assert!(server.handle_line("").is_some());
    assert!(server
        .handle_line("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"} trailing")
        .is_some());

    // Non-object messages are invalid requests with id null.
    for message in [json!(42), json!("ping"), json!(true), json!(null)] {
        let response = server.handle_message(&message).expect("invalid request");
        assert_eq!(response["id"], Value::Null);
        assert_eq!(error_code(&response), i64::from(INVALID_REQUEST_CODE));
        assert_eq!(response["error"]["message"], "Invalid Request");
    }

    // Missing/wrong jsonrpc, missing/non-string method and non-structured
    // params are invalid requests; a valid id is echoed.
    let cases = [
        json!({ "id": 1, "method": "ping" }),
        json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": "a", "method": 12 }),
        json!({ "jsonrpc": "2.0", "id": "b" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping", "params": "nope" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping", "params": 5 }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "ping", "params": true }),
    ];
    for case in cases {
        let response = server.handle_message(&case).expect("invalid request");
        assert_eq!(error_code(&response), i64::from(INVALID_REQUEST_CODE));
        if case.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && case.get("method").and_then(Value::as_str).is_some()
        {
            assert_eq!(response["id"], case["id"]);
        } else if let Some(id) = case.get("id") {
            assert_eq!(response["id"], *id);
        }
    }

    // Invalid id types are invalid requests with id null.
    for bad_id in [json!({ "a": 1 }), json!([1]), json!(true)] {
        let response = server
            .handle_message(&json!({ "jsonrpc": "2.0", "id": bad_id, "method": "ping" }))
            .expect("invalid id response");
        assert_eq!(response["id"], Value::Null);
        assert_eq!(error_code(&response), i64::from(INVALID_REQUEST_CODE));
    }

    // Unknown methods return -32601 and echo the id.
    let unknown = server
        .handle_message(&request(json!("m"), "does/not/exist", None))
        .expect("method not found");
    assert_eq!(unknown["id"], "m");
    assert_eq!(error_code(&unknown), i64::from(METHOD_NOT_FOUND_CODE));
    assert_eq!(unknown["error"]["message"], "Method not found");
    assert_eq!(unknown["error"]["data"], "does/not/exist");

    // Array params are valid JSON-RPC params but invalid for these methods.
    for method in ["ping", "tools/list", "notifications/initialized"] {
        let response = server
            .handle_message(&request(json!(8), method, Some(json!(["x"]))))
            .expect("invalid params");
        assert_eq!(error_code(&response), i64::from(INVALID_PARAMS_CODE));
    }
}

#[test]
fn batch_arrays_are_handled_per_json_rpc() {
    let (server, _calls) = test_server();

    let batch = json!([
        request(json!(1), "ping", None),
        notification("notifications/initialized", None),
        request(json!("two"), "tools/list", None),
    ]);
    let response = server.handle_message(&batch).expect("batch response");
    let responses = response.as_array().expect("batch response array");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"], json!({}));
    assert_eq!(responses[1]["id"], "two");
    assert_eq!(
        responses[1]["result"]["tools"].as_array().map(Vec::len),
        Some(4)
    );

    // All-notification batches produce no response.
    assert!(server
        .handle_message(&json!([
            notification("notifications/initialized", None),
            notification("notifications/cancelled", Some(json!({ "requestId": 1 }))),
        ]))
        .is_none());

    // An empty batch is one invalid-request error object, not an array.
    let empty = server
        .handle_message(&json!([]))
        .expect("empty batch error");
    assert!(empty.is_object());
    assert_eq!(empty["id"], Value::Null);
    assert_eq!(error_code(&empty), i64::from(INVALID_REQUEST_CODE));

    // Nested arrays and non-object elements are invalid requests.
    let mixed = server
        .handle_message(&json!([
            request(json!(1), "ping", None),
            [request(json!(2), "ping", None)],
            42,
        ]))
        .expect("mixed batch");
    let responses = mixed.as_array().expect("array");
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[1]["id"], Value::Null);
    assert_eq!(error_code(&responses[1]), i64::from(INVALID_REQUEST_CODE));
    assert_eq!(responses[2]["id"], Value::Null);
    assert_eq!(error_code(&responses[2]), i64::from(INVALID_REQUEST_CODE));

    // handle_line supports batches and stays compact.
    let line = server
        .handle_line(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#)
        .expect("batch line response");
    assert!(!line.contains('\n'));
    let parsed: Value = serde_json::from_str(&line).expect("batch JSON");
    assert_eq!(parsed.as_array().map(Vec::len), Some(1));
    assert_eq!(parsed[0]["id"], 1);
}

#[test]
fn wire_types_serialize_with_mcp_field_names() {
    let definition = ToolDefinition::new(
        "table",
        "Generate a table",
        json!({ "type": "object", "properties": { "meeting_number": { "type": "integer" } } }),
    );
    let definition_json = serde_json::to_value(&definition).expect("definition JSON");
    assert_eq!(definition_json["name"], "table");
    assert_eq!(definition_json["description"], "Generate a table");
    assert_eq!(definition_json["inputSchema"]["type"], "object");
    assert!(definition_json.get("input_schema").is_none());

    let result = ToolCallResult::structured("text body", json!({ "ok": true }));
    let result_json = serde_json::to_value(&result).expect("result JSON");
    assert_eq!(
        result_json["content"],
        json!([{ "type": "text", "text": "text body" }])
    );
    assert_eq!(result_json["isError"], false);
    assert_eq!(result_json["structuredContent"], json!({ "ok": true }));

    let plain = ToolCallResult::text("plain");
    let plain_json = serde_json::to_value(&plain).expect("plain result JSON");
    assert!(plain_json.get("structuredContent").is_none());

    let error_result = ToolCallResult::error("nope");
    let error_json = serde_json::to_value(&error_result).expect("error result JSON");
    assert_eq!(error_json["isError"], true);
    assert_eq!(
        error_json["content"],
        json!([{ "type": "text", "text": "nope" }])
    );

    let json_result = ToolCallResult::json(json!({ "a": 1 }));
    assert_eq!(json_result.structured_content, Some(json!({ "a": 1 })));
    assert!(
        matches!(&json_result.content[0], ToolContent::Text { text } if text.contains("\"a\": 1"))
    );

    let request = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(json!(1)),
        method: "ping".to_owned(),
        params: None,
    };
    let request_json = serde_json::to_value(&request).expect("request JSON");
    assert_eq!(
        request_json,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })
    );
}
