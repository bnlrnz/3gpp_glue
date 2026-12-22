//! `glue mcp` argument parsing and stdio/loopback HTTP transports.
//!
//! `glue mcp` defaults to newline-delimited JSON-RPC over stdio. The optional
//! `--http <addr>` transport binds only an explicit loopback address
//! (`127.0.0.1:<port>` or `[::1]:<port>`) and serves `POST /mcp` (with `POST /`
//! as an alias) and `GET /health`. No default TCP listener is bound.
//!
//! Tool implementations live behind `glue_sa3::mcp::McpToolBackend`; S5-14
//! wires an empty registry so `tools/list` returns `[]` and `tools/call`
//! returns `-32602` until S5-15 registers `meetings`, `table`, `search` and
//! `fetch`.

use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use glue_core::config::{Config, Role};
use glue_core::GlueError;
use glue_sa3::mcp::{
    parse_error_response, McpServer, McpToolBackend, McpToolError, ToolCallResult, ToolDefinition,
    ToolRegistry,
};
use glue_sa3::runtime::Sa3Runtime;
use serde_json::Value;

use crate::CliError;

// --------------------------------------------------------------------------
// argument parsing
// --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpArgs {
    pub(crate) config: PathBuf,
    pub(crate) http: Option<SocketAddr>,
}

struct ArgCursor {
    items: Vec<String>,
    index: usize,
}

impl ArgCursor {
    fn new(items: Vec<String>) -> Self {
        Self { items, index: 0 }
    }

    fn next(&mut self) -> Option<String> {
        if self.index < self.items.len() {
            let value = self.items[self.index].clone();
            self.index += 1;
            Some(value)
        } else {
            None
        }
    }
}

fn match_option<'a>(raw: &'a str, names: &[&str]) -> Option<Option<&'a str>> {
    for name in names {
        if raw == *name {
            return Some(None);
        }
        if let Some(rest) = raw.strip_prefix(name) {
            if let Some(value) = rest.strip_prefix('=') {
                return Some(Some(value));
            }
        }
    }
    None
}

fn required_value(
    cursor: &mut ArgCursor,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, CliError> {
    let value = match inline {
        Some("") => return Err(CliError::Usage(format!("missing value for `{flag}`"))),
        Some(value) => value.to_owned(),
        None => cursor
            .next()
            .ok_or_else(|| CliError::Usage(format!("missing value for `{flag}`")))?,
    };
    if value.trim().is_empty() {
        return Err(CliError::Usage(format!("missing value for `{flag}`")));
    }
    Ok(value)
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        Err(CliError::Usage(format!(
            "`{flag}` specified more than once"
        )))
    } else {
        Ok(())
    }
}

fn parse_http_addr(value: &str) -> Result<SocketAddr, CliError> {
    let addr: SocketAddr = value.trim().parse().map_err(|_| {
        CliError::Usage(format!(
            "invalid `--http` address `{value}`: expected loopback `127.0.0.1:<port>` or `[::1]:<port>`"
        ))
    })?;
    let loopback = match addr.ip() {
        IpAddr::V4(ip) => ip == Ipv4Addr::LOCALHOST,
        IpAddr::V6(ip) => ip == Ipv6Addr::LOCALHOST,
    };
    if !loopback {
        return Err(CliError::Usage(format!(
            "MCP HTTP transport only binds loopback (`127.0.0.1:<port>` or `[::1]:<port>`), got `{value}`"
        )));
    }
    Ok(addr)
}

pub(crate) fn parse_mcp_args(args: impl IntoIterator<Item = String>) -> Result<McpArgs, CliError> {
    let mut cursor = ArgCursor::new(args.into_iter().collect());
    let mut config: Option<PathBuf> = None;
    let mut http: Option<SocketAddr> = None;
    while let Some(raw) = cursor.next() {
        if raw == "-h" || raw == "--help" {
            return Err(CliError::Help);
        }
        if let Some(inline) = match_option(&raw, &["-c", "--config"]) {
            let value = required_value(&mut cursor, inline, &raw)?;
            set_once(&mut config, PathBuf::from(value), &raw)?;
        } else if let Some(inline) = match_option(&raw, &["--http"]) {
            let value = required_value(&mut cursor, inline, &raw)?;
            set_once(&mut http, parse_http_addr(&value)?, &raw)?;
        } else if raw.starts_with('-') {
            return Err(CliError::Usage(format!("unknown option `{raw}`")));
        } else {
            return Err(CliError::Usage(format!("unexpected argument `{raw}`")));
        }
    }
    let config =
        config.ok_or_else(|| CliError::Usage("missing `-c <config>` for `glue mcp`".to_owned()))?;
    Ok(McpArgs { config, http })
}

// --------------------------------------------------------------------------
// tool backend seam
// --------------------------------------------------------------------------

/// S5-14 placeholder backend wired to the SA3 runtime.
///
/// The registry is intentionally empty until S5-15 registers the real
/// `meetings`, `table`, `search` and `fetch` tools against `runtime` typed
/// operations. The protocol core and transports do not change when those
/// tools are added.
struct Sa3McpBackend {
    #[allow(dead_code)] // S5-15 tool handlers call the SA3 runtime typed operations.
    runtime: Sa3Runtime,
    tools: ToolRegistry,
}

impl Sa3McpBackend {
    fn new(runtime: Sa3Runtime) -> Self {
        Self {
            runtime,
            tools: ToolRegistry::new(),
        }
    }
}

impl McpToolBackend for Sa3McpBackend {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        self.tools.list_tools()
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolCallResult, McpToolError> {
        self.tools.call_tool(name, arguments)
    }
}

// --------------------------------------------------------------------------
// execution
// --------------------------------------------------------------------------

pub(crate) fn run_mcp(args: &[String]) -> Result<(), CliError> {
    let parsed = parse_mcp_args(args.iter().cloned())?;
    let config = Config::load(&parsed.config).map_err(GlueError::from)?;
    if config.role != Role::Sa3 {
        return Err(CliError::Runtime(format!(
            "config `{}` is for role `{}`, expected `sa3`",
            parsed.config.display(),
            config.role
        )));
    }
    let runtime =
        Sa3Runtime::from_config(&config).map_err(|error| CliError::Runtime(error.to_string()))?;
    let server = McpServer::new(Sa3McpBackend::new(runtime));
    match parsed.http {
        None => run_stdio(&server),
        Some(addr) => {
            let async_runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|error| {
                    CliError::Runtime(format!("failed to start async runtime: {error}"))
                })?;
            async_runtime.block_on(run_http(server, addr))
        }
    }
}

/// Reads newline-delimited JSON-RPC messages from stdin and writes one compact
/// JSON response line per request to stdout. Notifications produce no output;
/// all diagnostics go to stderr (through `CliError`), never stdout.
fn run_stdio(server: &McpServer) -> Result<(), CliError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = io::BufWriter::new(stdout.lock());
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let count = input
            .read_until(b'\n', &mut buffer)
            .map_err(|error| CliError::Runtime(format!("failed to read stdin: {error}")))?;
        if count == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&buffer);
        if text.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&text) {
            writeln!(output, "{response}")
                .map_err(|error| CliError::Runtime(format!("failed to write stdout: {error}")))?;
            output
                .flush()
                .map_err(|error| CliError::Runtime(format!("failed to flush stdout: {error}")))?;
        }
    }
    Ok(())
}

async fn run_http(server: McpServer, addr: SocketAddr) -> Result<(), CliError> {
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|error| {
        CliError::Runtime(format!(
            "failed to bind MCP HTTP listener on {addr}: {error}"
        ))
    })?;
    let bound = listener.local_addr().map_err(|error| {
        CliError::Runtime(format!("failed to read MCP listener address: {error}"))
    })?;
    eprintln!("glue mcp listening http={bound}");
    axum::serve(listener, http_router(server))
        .with_graceful_shutdown(crate::shutdown_signal())
        .await
        .map_err(|error| CliError::Runtime(format!("MCP HTTP server failed: {error}")))?;
    Ok(())
}

fn http_router(server: McpServer) -> Router {
    Router::new()
        .route("/", post(mcp_post))
        .route("/mcp", post(mcp_post))
        .route("/health", get(health))
        .with_state(server)
}

async fn mcp_post(State(server): State<McpServer>, body: Bytes) -> Response {
    let text = match std::str::from_utf8(&body) {
        Ok(text) => text,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, parse_error_response()),
    };
    let message: Value = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, parse_error_response()),
    };
    match server.handle_message(&message) {
        Some(response) => json_response(StatusCode::OK, response),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn health() -> Response {
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "status": "ok",
            "role": "sa3",
            "service": "mcp",
            "server": glue_sa3::mcp::MCP_SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        }),
    )
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let body = serde_json::to_string(&value).unwrap_or_else(|_| {
        "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"Internal error\"}}"
            .to_owned()
    });
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn parses_stdio_default_and_config_forms() {
        let parsed = parse_mcp_args(args(&["-c", "/etc/glue/sa3.toml"])).unwrap();
        assert_eq!(
            parsed,
            McpArgs {
                config: PathBuf::from("/etc/glue/sa3.toml"),
                http: None,
            }
        );
        for raw in [
            args(&["--config", "/etc/glue/sa3.toml"]),
            args(&["--config=/etc/glue/sa3.toml"]),
            args(&["-c=/etc/glue/sa3.toml"]),
        ] {
            assert_eq!(
                parse_mcp_args(raw).unwrap(),
                McpArgs {
                    config: PathBuf::from("/etc/glue/sa3.toml"),
                    http: None,
                }
            );
        }
    }

    #[test]
    fn accepts_loopback_http_addresses_only() {
        let parsed = parse_mcp_args(args(&["--http", "127.0.0.1:5555", "-c", "sa3.toml"])).unwrap();
        assert_eq!(
            parsed.http,
            Some("127.0.0.1:5555".parse::<SocketAddr>().unwrap())
        );
        let zero = parse_mcp_args(args(&["--config=sa3.toml", "--http=[::1]:0"])).unwrap();
        assert_eq!(zero.http, Some("[::1]:0".parse::<SocketAddr>().unwrap()));

        for invalid in [
            "0.0.0.0:5555",
            "[::]:5555",
            "192.168.1.10:5555",
            "127.0.0.2:5555",
            "localhost:5555",
            "127.0.0.1",
            "127.0.0.1:notaport",
            "::1:5555",
            "",
        ] {
            let result = parse_mcp_args(args(&["-c", "sa3.toml", "--http", invalid]));
            assert!(
                matches!(result, Err(CliError::Usage(_))),
                "expected usage error for --http {invalid:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_mcp_arguments() {
        assert!(matches!(parse_mcp_args(args(&[])), Err(CliError::Usage(_))));
        assert!(matches!(
            parse_mcp_args(args(&["--help"])),
            Err(CliError::Help)
        ));
        assert!(matches!(parse_mcp_args(args(&["-h"])), Err(CliError::Help)));
        assert!(matches!(
            parse_mcp_args(args(&["-c"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&["-c", "a.toml", "-c", "b.toml"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&[
                "-c",
                "a.toml",
                "--http",
                "127.0.0.1:1",
                "--http",
                "127.0.0.1:2"
            ])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&["-c", "a.toml", "--unknown"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&["-c", "a.toml", "extra"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&["--http"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_mcp_args(args(&["-c", "a.toml", "--http="])),
            Err(CliError::Usage(_))
        ));
    }
}
